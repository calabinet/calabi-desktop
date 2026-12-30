//! The black window with the Calabi icon on each physical screen. It is always
//! painted; `gamma.rs` decides when the screen is lit enough to see it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Globalization::GetUserDefaultUILanguage;
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::gamma::{physical_screens, Screen};

/// Where the badge rests, in percent of the icon side; it moves to spare OLED panels.
const OFFSETS: [(i32, i32); 5] = [(0, 0), (40, 20), (-33, 30), (-40, -20), (30, -33)];
const SLOT_SECONDS: u64 = 150;
const ICON_PNG: &[u8] = include_bytes!("../assets/overlay-icon.png");

const CLASS: PCWSTR = w!("CalabiPrivacyBadgeWnd");

struct Icon {
    width: i32,
    height: i32,
    bgra: Vec<u8>,
}

/// Decoded and blended onto black once.
fn icon() -> Option<&'static Icon> {
    static ICON: OnceLock<Option<Icon>> = OnceLock::new();
    ICON.get_or_init(|| decode_icon(ICON_PNG)).as_ref()
}

fn decode_icon(data: &[u8]) -> Option<Icon> {
    let mut reader = png::Decoder::new(std::io::Cursor::new(data)).read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    if info.color_type != png::ColorType::Rgba || info.bit_depth != png::BitDepth::Eight {
        return None;
    }
    let bgra = buf[..info.buffer_size()]
        .chunks_exact(4)
        .flat_map(|p| {
            // 55% opacity over black, as on macOS.
            let dim = |c: u8| (c as u32 * p[3] as u32 * 55 / (255 * 100)) as u8;
            [dim(p[2]), dim(p[1]), dim(p[0]), 255]
        })
        .collect();
    Some(Icon {
        width: info.width as i32,
        height: info.height as i32,
        bgra,
    })
}

fn slot() -> usize {
    static START: OnceLock<Instant> = OnceLock::new();
    (START.get_or_init(Instant::now).elapsed().as_secs() / SLOT_SECONDS) as usize % OFFSETS.len()
}

unsafe fn paint(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let dc = BeginPaint(hwnd, &mut ps);
    let mut area = RECT::default();
    let _ = GetClientRect(hwnd, &mut area);
    FillRect(dc, &area, HBRUSH(GetStockObject(BLACK_BRUSH).0));

    let side = (area.right.min(area.bottom) * 14 / 100).clamp(96, 400);
    let (dx, dy) = OFFSETS[slot()];
    let cx = area.right / 2 + side * dx / 100;
    let top = area.bottom / 2 + side * dy / 100 - side * 2 / 3;
    if let Some(icon) = icon() {
        let header = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: icon.width,
                biHeight: -icon.height,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        SetStretchBltMode(dc, HALFTONE);
        StretchDIBits(
            dc,
            cx - side / 2,
            top,
            side,
            side,
            0,
            0,
            icon.width,
            icon.height,
            Some(icon.bgra.as_ptr().cast()),
            &header,
            DIB_RGB_COLORS,
            SRCCOPY,
        );
    }

    let chinese = GetUserDefaultUILanguage() & 0x3ff == 0x04;
    let mut text: Vec<u16> = if chinese {
        "此电脑正在被远程使用"
    } else {
        "This computer is being used remotely"
    }
    .encode_utf16()
    .collect();
    let height = (side / 7).clamp(18, 48);
    let font = CreateFontW(
        height, 0, 0, 0, 400, 0, 0, 0,
        DEFAULT_CHARSET,
        OUT_DEFAULT_PRECIS,
        CLIP_DEFAULT_PRECIS,
        CLEARTYPE_QUALITY,
        0,
        w!("Microsoft YaHei UI"),
    );
    let old = SelectObject(dc, HGDIOBJ(font.0));
    SetBkMode(dc, TRANSPARENT);
    SetTextColor(dc, windows::Win32::Foundation::COLORREF(0x008c_8c8c));
    let mut line = RECT {
        left: cx - area.right / 2,
        top: top + side + height,
        right: cx + area.right / 2,
        bottom: top + side + height * 3,
    };
    DrawTextW(dc, &mut text, &mut line, DT_CENTER | DT_SINGLELINE);
    SelectObject(dc, old);
    let _ = DeleteObject(HGDIOBJ(font.0));
    let _ = EndPaint(hwnd, &ps);
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            paint(hwnd);
            LRESULT(0)
        }
        WM_SETCURSOR => {
            SetCursor(None);
            LRESULT(1)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn create(screen: &Screen, instance: HINSTANCE, shared: bool) -> Option<HWND> {
    let r = screen.bounds();
    let mut style = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
    if shared {
        // The controller works on this very screen: its clicks have to reach what is
        // underneath, which takes both styles.
        style |= WS_EX_LAYERED | WS_EX_TRANSPARENT;
    }
    unsafe {
        let hwnd = CreateWindowExW(
            style,
            CLASS,
            PCWSTR::null(),
            WS_POPUP | WS_VISIBLE,
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            None,
            None,
            Some(instance),
            None,
        )
        .ok()?;
        if shared {
            let opaque = windows::Win32::Foundation::COLORREF(0);
            let _ = SetLayeredWindowAttributes(hwnd, opaque, 255, LWA_ALPHA);
        }
        if SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE).is_err() {
            let _ = DestroyWindow(hwnd);
            return None;
        }
        let _ = UpdateWindow(hwnd);
        Some(hwnd)
    }
}

struct Badge {
    hwnd: HWND,
    screen: Screen,
    /// Windows still in front of it right after it was last brought there: Windows itself keeps
    /// them there, so trying again on their account is no use.
    kept_above: Vec<isize>,
    raised: Instant,
}

/// How long to leave windows alone that stayed in front.
const RAISE_AGAIN: Duration = Duration::from_secs(5);

/// Whether a badge has to be placed again. Doing so redraws the whole screen even when nothing
/// moves, which on a screen that is being captured counts as a new picture (10 a second instead of
/// about 1, measured 2026-12-28).
fn must_raise(at: Option<RECT>, want: RECT, above: &[isize], kept: &[isize], since: Duration) -> bool {
    at != Some(want)
        || above.iter().any(|w| !kept.contains(w))
        || (!above.is_empty() && since >= RAISE_AGAIN)
}

/// The windows seen in front of `badge` on its screen.
fn above(badge: HWND, screen: &RECT) -> Vec<isize> {
    visible_stack()
        .take_while(|(hwnd, _, _)| *hwnd != badge)
        .filter(|(_, _, at)| overlaps(screen, at))
        .map(|(hwnd, _, _)| hwnd.0 as isize)
        .collect()
}

/// Makes the windows match the physical screens and keeps them in front.
/// Returns false when a screen is left without one. With no physical screen at all
/// (monitor powered off or unplugged) nothing is exposed, so that is covered.
fn sync(
    windows: &mut HashMap<Vec<u16>, Badge>,
    instance: HINSTANCE,
    moved: bool,
    shared: bool,
) -> bool {
    let screens = physical_screens();
    windows.retain(|name, badge| {
        let keep = screens.iter().any(|s| &s.name == name);
        if !keep {
            unsafe {
                let _ = DestroyWindow(badge.hwnd);
            }
        }
        keep
    });
    let mut covered = true;
    for screen in screens {
        match windows.get_mut(&screen.name) {
            Some(badge) => unsafe {
                let r = screen.bounds();
                let mut at = RECT::default();
                let at = GetWindowRect(badge.hwnd, &mut at).is_ok().then_some(at);
                // Only the captured screen has to be spared.
                if !shared
                    || must_raise(at, r, &above(badge.hwnd, &r), &badge.kept_above, badge.raised.elapsed())
                {
                    let _ = SetWindowPos(
                        badge.hwnd,
                        Some(HWND_TOPMOST),
                        r.left,
                        r.top,
                        r.right - r.left,
                        r.bottom - r.top,
                        SWP_NOACTIVATE,
                    );
                    if shared {
                        badge.kept_above = above(badge.hwnd, &r);
                        badge.raised = Instant::now();
                    }
                }
                if moved || badge.screen != screen {
                    let _ = InvalidateRect(Some(badge.hwnd), None, true);
                }
                badge.screen = screen;
            },
            None => match create(&screen, instance, shared) {
                Some(hwnd) => {
                    let kept_above = Vec::new();
                    let badge = Badge { hwnd, kept_above, raised: Instant::now(), screen };
                    windows.insert(badge.screen.name.clone(), badge);
                }
                None => covered = false,
            },
        }
    }
    covered
}

fn overlaps(a: &RECT, b: &RECT) -> bool {
    a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom
}

/// Whether each screen's badge comes before anything else shown on that screen. `stack` lists
/// the windows that can be seen, front to back, as (is a badge, where).
fn on_top(stack: impl Iterator<Item = (bool, RECT)>, screens: &[Screen]) -> bool {
    let mut left: Vec<RECT> = screens.iter().map(Screen::bounds).collect();
    for (badge, at) in stack {
        if left.is_empty() {
            break;
        }
        if badge {
            left.retain(|screen| *screen != at);
        } else if left.iter().any(|screen| overlaps(screen, &at)) {
            return false;
        }
    }
    left.is_empty()
}

/// Windows that can be seen on this thread's desktop, front to back. Unlike `EnumWindows`,
/// `FindWindowExW` also lists the Start menu, notifications and the like, which Windows keeps
/// in front of every topmost window.
fn visible_stack() -> impl Iterator<Item = (HWND, bool, RECT)> {
    let mut last: Option<HWND> = None;
    // Bounded: the list can change under us and start over.
    (0..10_000)
        .map_while(move |_| {
            last = unsafe { FindWindowExW(None, last, PCWSTR::null(), PCWSTR::null()) }.ok();
            last
        })
        .filter_map(|hwnd| unsafe {
            if !IsWindowVisible(hwnd).as_bool() {
                return None;
            }
            let mut cloaked = 0u32;
            let _ = DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&mut cloaked as *mut u32).cast(), 4);
            let mut at = RECT::default();
            if cloaked != 0
                || GetWindowRect(hwnd, &mut at).is_err()
                || at.right <= at.left
                || at.bottom <= at.top
            {
                return None;
            }
            let mut class = [0u16; 64];
            let length = GetClassNameW(hwnd, &mut class).max(0) as usize;
            Some((hwnd, class[..length] == *CLASS.as_wide(), at))
        })
}

/// Whether lighting `screens` now would show the badge alone. Call on a thread attached to
/// the input desktop.
pub fn uncovered(screens: &[Screen]) -> bool {
    on_top(visible_stack().map(|(_, badge, at)| (badge, at)), screens)
}

/// Creating a window can fail for a moment while desktops switch.
const FAILURE_GRACE: Duration = Duration::from_millis(1500);

/// Runs on a thread already attached to the input desktop, until WM_QUIT. It
/// follows desktop switches itself: the session may not be capturing yet.
/// `shared` says the physical screens are the ones being controlled.
pub fn run(state: &AtomicU8, pending: u8, active: u8, failed: u8, shared: bool) {
    let instance: HINSTANCE = unsafe { GetModuleHandleW(None) }.unwrap_or_default().into();
    let class = WNDCLASSW {
        lpfnWndProc: Some(wnd_proc),
        hInstance: instance,
        lpszClassName: CLASS,
        ..Default::default()
    };
    unsafe {
        let _ = RegisterClassW(&class);
    }
    let mut windows = HashMap::new();
    let mut shown_slot = slot();
    let mut desktop = crate::capture::input_desktop();
    let mut failing_since: Option<Instant> = None;
    let mut report = |ok: bool| {
        if ok {
            failing_since = None;
            state.store(active, Ordering::Release);
        } else if failing_since.get_or_insert_with(Instant::now).elapsed() >= FAILURE_GRACE {
            state.store(failed, Ordering::Release);
        } else {
            state.store(pending, Ordering::Release);
        }
    };
    report(sync(&mut windows, instance, false, shared));
    let timer = unsafe { SetTimer(None, 0, 100, None) };
    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            if msg.message == WM_TIMER && msg.hwnd.is_invalid() {
                let moved = slot() != shown_slot;
                shown_slot = slot();
                let current = crate::capture::input_desktop();
                if current != desktop {
                    desktop = current;
                    state.store(pending, Ordering::Release);
                    for (_, badge) in windows.drain() {
                        let _ = DestroyWindow(badge.hwnd);
                    }
                    crate::vdd::attach_input_desktop();
                }
                report(sync(&mut windows, instance, moved, shared));
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let _ = KillTimer(None, timer);
        state.store(failed, Ordering::Release);
        for badge in windows.values() {
            let _ = DestroyWindow(badge.hwnd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reveal_needs_the_badge_in_front_on_every_screen() {
        let screen = |x: i32| Screen { name: vec![x as u16, 0], rect: (x, 0, 1920, 1080) };
        let (one, two) = (screen(0), screen(1920));
        let badge = |s: &Screen| (true, s.bounds());
        let window = |x: i32| (false, RECT { left: x, top: 100, right: x + 400, bottom: 900 });
        let check = |stack: Vec<(bool, RECT)>, screens: &[Screen]| on_top(stack.into_iter(), screens);
        let single = [one.clone()];
        assert!(check(vec![badge(&one), window(0)], &single));
        // The Start menu, a notification: in front of the badge.
        assert!(!check(vec![window(0), badge(&one)], &single));
        assert!(!check(vec![window(0)], &single));
        assert!(!check(vec![], &single));
        let both = [one.clone(), two.clone()];
        assert!(check(vec![badge(&one), window(100), badge(&two)], &both));
        assert!(!check(vec![badge(&one), window(2000), badge(&two)], &both));
        // Still at the previous resolution.
        assert!(!check(vec![(true, RECT { left: 0, top: 0, right: 1280, bottom: 720 })], &single));
    }

    #[test]
    fn the_badge_is_left_alone_while_nothing_new_is_in_front() {
        let want = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        let (at, soon) = (Some(want), Duration::from_millis(100));
        assert!(!must_raise(at, want, &[], &[], Duration::from_secs(60)));
        assert!(must_raise(at, want, &[7], &[], soon));
        // The Start menu stays in front whatever is done.
        assert!(!must_raise(at, want, &[7], &[7], soon));
        assert!(must_raise(at, want, &[7, 8], &[7], soon));
        assert!(must_raise(at, want, &[7], &[7], RAISE_AGAIN));
        // Another resolution, or the window is gone.
        assert!(must_raise(Some(RECT { right: 1280, ..want }), want, &[], &[], soon));
        assert!(must_raise(None, want, &[], &[], soon));
    }

    #[test]
    fn bundled_icon_decodes() {
        let icon = super::decode_icon(super::ICON_PNG).expect("icon");
        assert_eq!(icon.bgra.len(), (icon.width * icon.height * 4) as usize);
    }
}
