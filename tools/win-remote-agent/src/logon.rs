//! The lock screen can show its password box without giving it the keyboard: typing then goes
//! nowhere until someone clicks the box. Before an automatic unlock the box is found through UI
//! Automation, so it can be clicked the way a person would.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, TreeScope_Descendants, UIA_IsPasswordPropertyId,
};

/// A hung accessibility provider must not stall the session.
const FIND_TIMEOUT: Duration = Duration::from_millis(1500);

/// How long the box may take to settle after a click before typing anyway.
const SETTLE_TIMEOUT: Duration = Duration::from_millis(1500);

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct PasswordBox {
    /// In screen pixels.
    pub center: (i32, i32),
    focused: bool,
}

/// Waits until the box has stopped moving and has the keyboard: while the lock screen is still
/// sliding away, what is typed is lost. `click` is called whenever it is somewhere new.
pub fn click_until_ready(first: PasswordBox, click: impl FnMut((i32, i32))) -> bool {
    settle(first, click, password_box, SETTLE_TIMEOUT, Duration::from_millis(100))
}

fn settle(
    first: PasswordBox,
    mut click: impl FnMut((i32, i32)),
    mut look: impl FnMut() -> Option<PasswordBox>,
    limit: Duration,
    pause: Duration,
) -> bool {
    let started = Instant::now();
    let mut at = first.center;
    click(at);
    let mut steady = 0;
    while started.elapsed() < limit {
        std::thread::sleep(pause);
        match look() {
            Some(b) if b.center != at => {
                at = b.center;
                click(at);
                steady = 0;
            }
            Some(b) if b.focused => steady += 1,
            _ => steady = 0,
        }
        if steady == 2 {
            return true;
        }
    }
    false
}

/// The password box on the active input desktop.
pub fn password_box() -> Option<PasswordBox> {
    let (tx, rx) = mpsc::channel();
    // A thread of its own: moving to another desktop fails on a thread that owns windows or hooks.
    std::thread::spawn(move || {
        crate::vdd::attach_input_desktop();
        if unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_err() {
            return;
        }
        let found = find().unwrap_or_else(|e| {
            eprintln!("unlock: password box not found: {e}");
            None
        });
        unsafe { CoUninitialize() };
        let _ = tx.send(found);
    });
    rx.recv_timeout(FIND_TIMEOUT).ok().flatten()
}

fn find() -> windows::core::Result<Option<PasswordBox>> {
    unsafe {
        let uia: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
        let is_password =
            uia.CreatePropertyCondition(UIA_IsPasswordPropertyId, &VARIANT::from(true))?;
        let field = uia
            .GetRootElement()?
            .FindFirst(TreeScope_Descendants, &is_password)?;
        // Focus alone is not always honoured there; the caller clicks as well.
        let _ = field.SetFocus();
        let r = field.CurrentBoundingRectangle()?;
        if r.right <= r.left || r.bottom <= r.top {
            return Ok(None);
        }
        Ok(Some(PasswordBox {
            center: ((r.left + r.right) / 2, (r.top + r.bottom) / 2),
            focused: field.CurrentHasKeyboardFocus().is_ok_and(|f| f.as_bool()),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(seen: &[Option<(i32, bool)>]) -> (bool, Vec<i32>) {
        let boxed = |(y, focused)| PasswordBox { center: (0, y), focused };
        let mut clicks = Vec::new();
        let mut looks = seen.iter().copied().chain(std::iter::repeat(*seen.last().unwrap()));
        let ready = settle(
            boxed((900, false)),
            |(_, y)| clicks.push(y),
            || looks.next().unwrap().map(boxed),
            Duration::from_millis(300),
            Duration::from_millis(5),
        );
        (ready, clicks)
    }

    #[test]
    fn typing_waits_for_the_box_to_stop_and_take_the_keyboard() {
        assert_eq!(run(&[Some((900, true))]), (true, vec![900]));
        // Sliding up with the lock screen: clicked again where it ends.
        let sliding = [Some((700, true)), None, Some((500, true)), Some((500, false)), Some((500, true))];
        assert_eq!(run(&sliding), (true, vec![900, 700, 500]));
        assert_eq!(run(&[Some((900, false))]), (false, vec![900]));
    }
}
