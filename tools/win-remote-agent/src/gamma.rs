//! Black-out of the physical screens through the video card's gamma ramp, so they
//! can stay connected during a privacy session. The ramp applies at scan-out on
//! every desktop (Default, Winlogon, UAC) and does not affect DXGI capture.
//! `badge.rs` paints the icon underneath; the ramp is released briefly to show it.

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Gdi::{
    CreateDCW, DeleteDC, EnumDisplayDevicesW, EnumDisplaySettingsW, DEVMODEW, DISPLAY_DEVICEW,
    ENUM_CURRENT_SETTINGS,
};
use windows::Win32::UI::ColorSystem::{GetDeviceGammaRamp, SetDeviceGammaRamp};

pub type Ramp = [u16; 768];
const BLACK: Ramp = [0; 768];
const DISPLAY_ACTIVE: u32 = 1;

const INITIAL_SHOW: Duration = Duration::from_secs(10);
const BLACK_FOR: Duration = Duration::from_secs(60);
const REVEAL_FOR: Duration = Duration::from_secs(5);
/// No reveal this long after a desktop switch or layout change: the cover window
/// may not be in place yet.
const SETTLE: Duration = Duration::from_secs(2);
/// The first reveal waits this long: a session starts by signing in, which switches desktops,
/// changes the display size and can replace this agent.
const FIRST_SETTLE: Duration = Duration::from_secs(10);
/// Where the controlled desktop is on the physical screen itself, the icon waits for this long
/// without remote input: the pointer is drawn over it, and any click can open a menu over it.
const INPUT_PAUSE: Duration = Duration::from_secs(3);
/// Writes fail for a moment during mode changes; longer than this is a loss.
const FAILURE_GRACE: Duration = Duration::from_millis(1500);
/// The same while Windows rearranges the screens, as when a lid opens: any of them, external ones
/// too, can refuse for a while. The badge window still covers them, and black is still tried.
const REARRANGING: Duration = Duration::from_secs(10);
/// How long to keep trying to light the screens before leaving it to `--finish-restore`.
const PATIENCE: Duration = Duration::from_secs(5);

#[derive(Clone, PartialEq, Eq)]
pub struct Screen {
    pub name: Vec<u16>,
    pub rect: (i32, i32, i32, i32),
}

impl Screen {
    pub fn bounds(&self) -> RECT {
        let (x, y, w, h) = self.rect;
        RECT { left: x, top: y, right: x + w, bottom: y + h }
    }
}

/// Active screens that are not our virtual monitor.
pub fn physical_screens() -> Vec<Screen> {
    let mut out = Vec::new();
    for index in 0.. {
        let mut device = DISPLAY_DEVICEW {
            cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        if !unsafe { EnumDisplayDevicesW(None, index, &mut device, 0) }.as_bool() {
            break;
        }
        if device.StateFlags.0 & DISPLAY_ACTIVE == 0
            || String::from_utf16_lossy(&device.DeviceString).contains("Calabi")
        {
            continue;
        }
        let end = device.DeviceName.iter().position(|&c| c == 0).unwrap_or(31);
        let mut name = device.DeviceName[..end].to_vec();
        name.push(0);
        let mut mode = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        if !unsafe {
            EnumDisplaySettingsW(PCWSTR(name.as_ptr()), ENUM_CURRENT_SETTINGS, &mut mode)
        }
        .as_bool()
        {
            continue;
        }
        let position = unsafe { mode.Anonymous1.Anonymous2.dmPosition };
        out.push(Screen {
            name,
            rect: (
                position.x,
                position.y,
                mode.dmPelsWidth as i32,
                mode.dmPelsHeight as i32,
            ),
        });
    }
    out
}

fn read_ramp(name: &[u16]) -> Option<Ramp> {
    unsafe {
        let dc = CreateDCW(None, PCWSTR(name.as_ptr()), None, None);
        if dc.is_invalid() {
            return None;
        }
        let mut ramp = BLACK;
        let ok = GetDeviceGammaRamp(dc, ramp.as_mut_ptr().cast()).as_bool();
        let _ = DeleteDC(dc);
        ok.then_some(ramp)
    }
}

/// While set, every ramp this process writes is black, restores included.
static HELD: AtomicBool = AtomicBool::new(false);

fn write_ramp(name: &[u16], ramp: &Ramp) -> bool {
    let ramp = if HELD.load(Ordering::Acquire) { &BLACK } else { ramp };
    unsafe {
        let dc = CreateDCW(None, PCWSTR(name.as_ptr()), None, None);
        if dc.is_invalid() {
            return false;
        }
        let ok = SetDeviceGammaRamp(dc, ramp.as_ptr().cast()).as_bool();
        let _ = DeleteDC(dc);
        ok
    }
}

fn linear() -> Ramp {
    std::array::from_fn(|i| ((i % 256) * 257) as u16)
}

/// A ramp worth restoring. One left black by an earlier crash is not.
fn usable(ramp: Option<Ramp>) -> Ramp {
    match ramp {
        Some(r) if r[255] > 0x4000 && r[511] > 0x4000 && r[767] > 0x4000 => r,
        _ => linear(),
    }
}

/// Whether every physical screen takes an all-black ramp. Windows refuses it
/// unless `GdiIcmGammaRange` is 256, and HDR output ignores the ramp.
pub fn supported() -> Result<(), String> {
    crate::vdd::attach_input_desktop();
    let screens = physical_screens();
    if screens.is_empty() {
        return Err("no physical screen".into());
    }
    if crate::vdd::hdr_active()? {
        return Err("HDR output ignores gamma ramps".into());
    }
    let hidden = crate::lid::hidden_screens();
    for screen in screens.iter().filter(|s| !hidden.contains(&s.name)) {
        let original = read_ramp(&screen.name).ok_or("gamma ramp unreadable")?;
        let accepted = write_ramp(&screen.name, &BLACK);
        write_ramp(&screen.name, &usable(Some(original)));
        if !accepted {
            return Err("black gamma ramp rejected (GdiIcmGammaRange)".into());
        }
    }
    Ok(())
}

fn saved_path() -> PathBuf {
    let base = std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    base.join("Calabi").join("remote-gamma-restore.bin")
}

fn encode(ramps: &HashMap<Vec<u16>, Ramp>) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, ramp) in ramps {
        let _ = out.write_all(&(name.len() as u16).to_le_bytes());
        for v in name.iter().chain(ramp.iter()) {
            let _ = out.write_all(&v.to_le_bytes());
        }
    }
    out
}

fn decode(data: &[u8]) -> HashMap<Vec<u16>, Ramp> {
    let words: Vec<u16> = data
        .chunks_exact(2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .collect();
    let mut out = HashMap::new();
    let mut rest = words.as_slice();
    while let Some((&len, tail)) = rest.split_first() {
        let len = len as usize;
        if tail.len() < len + 768 {
            break;
        }
        let mut ramp = BLACK;
        ramp.copy_from_slice(&tail[len..len + 768]);
        out.insert(tail[..len].to_vec(), ramp);
        rest = &tail[len + 768..];
    }
    out
}

/// `None` for a card that cannot say.
fn lit(ramp: Option<Ramp>) -> bool {
    ramp.is_none_or(|r| r[255] > 0x2000 && r[511] > 0x2000 && r[767] > 0x2000)
}

type Ramps = HashMap<Vec<u16>, Ramp>;

/// Puts the ramps of the screens present back and returns the records still owed. A screen that
/// is off, or gone with a laptop's closed lid, comes back as black as it left.
fn owed(ramps: &Ramps, screens: &[Screen], mut restore_one: impl FnMut(&Screen) -> bool) -> Ramps {
    let mut left = ramps.clone();
    for s in screens {
        if restore_one(s) {
            left.remove(&s.name);
        } else {
            left.entry(s.name.clone()).or_insert_with(linear);
        }
    }
    left
}

fn restore(ramps: &Ramps, patience: Duration) -> Ramps {
    let deadline = Instant::now() + patience;
    loop {
        crate::vdd::attach_input_desktop();
        let screens = physical_screens();
        let left = owed(ramps, &screens, |s| match ramps.get(&s.name) {
            Some(ramp) => {
                write_ramp(&s.name, ramp)
                    && (HELD.load(Ordering::Acquire) || lit(read_ramp(&s.name)))
            }
            // Never blacked out as far as is known: its own settings stay.
            None => lit(read_ramp(&s.name)) || write_ramp(&s.name, &linear()),
        });
        // Only a screen that is there, in sight, is worth waiting for here.
        if !still_dark(&left, &screens, &crate::lid::hidden_screens()) || Instant::now() >= deadline {
            return left;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// Restores and keeps the record of what is still owed. True when nothing is.
fn settle(ramps: &Ramps, patience: Duration) -> bool {
    let left = restore(ramps, patience);
    if left.is_empty() {
        let _ = std::fs::remove_file(saved_path());
    } else {
        let _ = std::fs::write(saved_path(), encode(&left));
    }
    left.is_empty()
}

/// Starting Windows lights every screen, so a record from before that is worth nothing.
fn outdated(saved: std::time::SystemTime, now: std::time::SystemTime, up: Duration) -> bool {
    now.checked_sub(up).is_some_and(|boot| saved < boot)
}

fn record() -> Option<Ramps> {
    let path = saved_path();
    let saved = std::fs::metadata(&path).ok()?.modified().ok()?;
    let up = unsafe { windows::Win32::System::SystemInformation::GetTickCount64() };
    if outdated(saved, std::time::SystemTime::now(), Duration::from_millis(up)) {
        let _ = std::fs::remove_file(path);
        return None;
    }
    std::fs::read(path).ok().map(|data| decode(&data))
}

/// Whether a black-out was not undone on every screen yet.
pub fn pending() -> bool {
    record().is_some()
}

fn still_dark(ramps: &Ramps, screens: &[Screen], hidden: &[Vec<u16>]) -> bool {
    screens.iter().any(|s| ramps.contains_key(&s.name) && !hidden.contains(&s.name))
}

/// Whether a screen that is there now is still black.
pub fn dark() -> bool {
    crate::vdd::attach_input_desktop();
    record().is_some_and(|r| still_dark(&r, &physical_screens(), &crate::lid::hidden_screens()))
}

/// Whether the black-out is over but for screens that are gone: nothing is hidden any more.
pub fn only_absent_left() -> bool {
    crate::vdd::attach_input_desktop();
    let screens = physical_screens();
    !screens.is_empty() && record().is_some_and(|r| !still_dark(&r, &screens, &crate::lid::hidden_screens()))
}

/// Undoes a black-out whose process was killed before it could.
pub fn recover() {
    recover_within(PATIENCE);
}

/// The record stays, and `pending` with it, while a screen is off or gone.
pub fn recover_within(patience: Duration) {
    if let Some(ramps) = record() {
        settle(&ramps, patience);
    }
}

/// Never on the lock or sign-in screen: that is drawn over the cover window, so lighting the
/// physical screen there shows the sign-in being typed.
fn may_reveal(at_desktop: bool, stable_for: Duration, shown_before: bool) -> bool {
    at_desktop && stable_for >= if shown_before { SETTLE } else { FIRST_SETTLE }
}

pub fn at_desktop() -> bool {
    crate::capture::input_desktop().eq_ignore_ascii_case("default") && !crate::privacy::session_locked()
}

fn clock_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

static LAST_INPUT: AtomicU64 = AtomicU64::new(0);

/// Call before injecting remote input.
pub fn note_input() {
    LAST_INPUT.store(clock_ms(), Ordering::Release);
}

fn input_paused(now_ms: u64, last_ms: u64) -> bool {
    now_ms.saturating_sub(last_ms) >= INPUT_PAUSE.as_millis() as u64
}

/// Keeps the physical screens black while a sign-in hands the console an unlocked desktop,
/// before anything else is ready to cover it. Also overrides the restore that the previous
/// session's agent runs as it goes away.
pub struct Hold {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    originals: HashMap<Vec<u16>, Ramp>,
    keep_black: bool,
}

impl Hold {
    pub fn start() -> Self {
        crate::vdd::attach_input_desktop();
        let path = saved_path();
        let saved = record().unwrap_or_default();
        let originals = originals_of(&physical_screens(), saved.clone());
        if saved.len() != originals.len() {
            // Something to restore from should this process be killed.
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(path, encode(&originals));
        }
        HELD.store(true, Ordering::Release);
        blacken();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let handle = thread::spawn(move || {
            while !stop2.load(Ordering::Acquire) {
                crate::vdd::attach_input_desktop();
                blacken();
                thread::sleep(Duration::from_millis(5));
            }
        });
        Self { stop, handle: Some(handle), originals, keep_black: false }
    }

    /// Something else now keeps the screens black: let go without restoring them.
    pub fn hand_over(mut self) {
        self.keep_black = true;
    }
}

fn originals_of(screens: &[Screen], mut saved: Ramps) -> Ramps {
    for s in screens {
        saved.entry(s.name.clone()).or_insert_with(|| usable(read_ramp(&s.name)));
    }
    saved
}

fn blacken() {
    for s in physical_screens() {
        write_ramp(&s.name, &BLACK);
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        HELD.store(false, Ordering::Release);
        if !self.keep_black && !settle(&self.originals, PATIENCE) {
            crate::vdd::spawn_finish_restore();
        }
    }
}

/// When the badge may show: once at the start, then briefly after each black period.
#[derive(Default)]
pub struct RevealSchedule {
    since: Option<Instant>,
    showing: bool,
    initial_done: bool,
}

impl RevealSchedule {
    pub fn shows(&mut self, now: Instant, suppressed: bool) -> bool {
        if suppressed {
            if self.since.is_some() && self.showing {
                self.showing = false;
                self.initial_done = true;
                self.since = Some(now);
            }
            return false;
        }
        let Some(since) = self.since else {
            self.since = Some(now);
            self.showing = true;
            return true;
        };
        let length = match (self.showing, self.initial_done) {
            (true, false) => INITIAL_SHOW,
            (true, true) => REVEAL_FOR,
            (false, _) => BLACK_FOR,
        };
        if now.saturating_duration_since(since) >= length {
            self.initial_done = true;
            self.showing = !self.showing;
            self.since = Some(now);
        }
        self.showing
    }
}

pub struct Blackout {
    stop: Arc<AtomicBool>,
    healthy: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Blackout {
    /// Blacks the physical screens now and keeps them black. `window` holds
    /// `window_ready` while the cover window is in place; no reveal without it.
    /// `shared` says the physical screens are the ones being controlled.
    pub fn engage(window: Arc<AtomicU8>, window_ready: u8, shared: bool) -> Result<Self, String> {
        crate::vdd::attach_input_desktop();
        let screens = physical_screens();
        // A screen still owed from before keeps its record.
        let originals = originals_of(&screens, record().unwrap_or_default());
        let path = saved_path();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        std::fs::write(&path, encode(&originals)).map_err(|e| format!("save gamma ramps: {e}"))?;
        let hidden = crate::lid::hidden_screens();
        let refused = screens
            .iter()
            .filter(|s| !write_ramp(&s.name, &BLACK) && !hidden.contains(&s.name))
            .count();
        if screens.is_empty() || refused != 0 {
            settle(&originals, PATIENCE);
            return Err("black-out rejected".into());
        }
        let stop = Arc::new(AtomicBool::new(false));
        let healthy = Arc::new(AtomicBool::new(true));
        let (stop2, healthy2) = (stop.clone(), healthy.clone());
        let handle = thread::spawn(move || {
            run(originals, screens, window, window_ready, shared, &stop2, &healthy2)
        });
        Ok(Self { stop, healthy, handle: Some(handle) })
    }

    pub fn healthy(&self) -> bool {
        self.healthy.load(Ordering::Acquire)
    }
}

impl Drop for Blackout {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Whether a screen that has refused to go black for `refusing` may be given more time.
fn may_recover(refusing: Duration, since_rearranged: Option<Duration>) -> bool {
    refusing < FAILURE_GRACE
        || refusing < REARRANGING && since_rearranged.is_some_and(|t| t < REARRANGING)
}

fn run(
    mut originals: HashMap<Vec<u16>, Ramp>,
    mut screens: Vec<Screen>,
    window: Arc<AtomicU8>,
    window_ready: u8,
    shared: bool,
    stop: &AtomicBool,
    healthy: &AtomicBool,
) {
    crate::vdd::attach_input_desktop();
    let mut schedule = RevealSchedule::default();
    let mut desktop = crate::capture::input_desktop();
    let mut changed = Instant::now();
    let mut desktop_checked = Instant::now();
    let mut screens_checked = Instant::now();
    let mut failing_since: Option<Instant> = None;
    let mut hidden = crate::lid::hidden_screens();
    let mut lid_closed = crate::lid::closed();
    let mut rearranged: Option<Instant> = None;
    let mut revealed = false;
    let mut shown_before = false;
    let mut usable_desktop = at_desktop();
    let mut lock_checked = Instant::now();
    let mut front = false;
    let mut front_checked: Option<Instant> = None;
    while !stop.load(Ordering::Acquire) {
        let now = Instant::now();
        if desktop_checked.elapsed() >= Duration::from_millis(30) {
            desktop_checked = now;
            let current = crate::capture::input_desktop();
            if current != desktop {
                desktop = current;
                changed = now;
                crate::vdd::attach_input_desktop();
            }
        }
        if lock_checked.elapsed() >= Duration::from_millis(100) {
            lock_checked = now;
            let current = at_desktop();
            if current != usable_desktop {
                usable_desktop = current;
                changed = now;
            }
        }
        if screens_checked.elapsed() >= Duration::from_millis(100) {
            screens_checked = now;
            hidden = crate::lid::hidden_screens();
            if lid_closed != crate::lid::closed() {
                lid_closed = !lid_closed;
                rearranged = Some(now);
            }
            let current = physical_screens();
            if current != screens {
                for s in &current {
                    originals
                        .entry(s.name.clone())
                        .or_insert_with(|| usable(read_ramp(&s.name)));
                }
                screens = current;
                changed = now;
                rearranged = Some(now);
                let _ = std::fs::write(saved_path(), encode(&originals));
            }
        }
        let suppressed = !may_reveal(usable_desktop, now.duration_since(changed), shown_before)
            || window.load(Ordering::Acquire) != window_ready
            || (shared && {
                let paused = input_paused(clock_ms(), LAST_INPUT.load(Ordering::Acquire));
                // Listing windows is not free, so only when a reveal hangs on it.
                if paused && front_checked.is_none_or(|at| at.elapsed() >= Duration::from_millis(30)) {
                    front_checked = Some(now);
                    front = crate::badge::uncovered(&screens);
                }
                !(paused && front)
            });
        let show = schedule.shows(now, suppressed);
        if show {
            shown_before = true;
            if !revealed {
                for s in &screens {
                    write_ramp(&s.name, originals.get(&s.name).unwrap_or(&linear()));
                }
                revealed = true;
            }
        } else {
            revealed = false;
            let mut refused = None;
            for s in &screens {
                if !write_ramp(&s.name, &BLACK) && !hidden.contains(&s.name) {
                    refused = Some(&s.name);
                }
            }
            if let Some(name) = refused {
                let refusing = failing_since.get_or_insert(now).elapsed();
                if !may_recover(refusing, rearranged.map(|at| at.elapsed()))
                    && healthy.swap(false, Ordering::AcqRel)
                {
                    let name = String::from_utf16_lossy(&name[..name.len().saturating_sub(1)]);
                    crate::log_agent_line(&format!(
                        "{name} no longer goes black for {} ms; {} screens, {} behind the lid (closed: {lid_closed}), rearranged {:?} ago",
                        refusing.as_millis(), screens.len(), hidden.len(), rearranged.map(|at| at.elapsed())
                    ));
                }
            } else {
                failing_since = None;
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
    if !settle(&originals, PATIENCE) {
        // The lid is closed or the screen is off: light it when it is back.
        crate::log_agent_line("physical screens could not be lit yet, waiting for them");
        crate::vdd::spawn_finish_restore();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screens_get_longer_to_go_black_only_while_rearranged() {
        let ms = Duration::from_millis;
        assert!(may_recover(ms(1400), None));
        assert!(!may_recover(ms(1500), None));
        // Opening the lid: the external screen refused for 1.5 s, 0.9 s after a change.
        assert!(may_recover(ms(1500), Some(ms(880))));
        assert!(may_recover(ms(9000), Some(ms(9500))));
        // Changes that keep coming do not stretch it.
        assert!(!may_recover(ms(10_000), Some(ms(50))));
        assert!(!may_recover(ms(1500), Some(ms(10_000))));
    }

    #[test]
    fn badge_shows_at_start_then_briefly_every_minute() {
        let t0 = Instant::now();
        let at = |s: f64| t0 + Duration::from_secs_f64(s);
        let mut s = RevealSchedule::default();
        assert!(!s.shows(at(0.0), true));
        assert!(s.shows(at(5.0), false));
        assert!(s.shows(at(14.9), false));
        assert!(!s.shows(at(15.0), false));
        assert!(!s.shows(at(74.9), false));
        assert!(s.shows(at(75.0), false));
        assert!(s.shows(at(79.9), false));
        assert!(!s.shows(at(80.0), false));
        assert!(s.shows(at(140.0), false));
        assert!(!s.shows(at(141.0), true));
        assert!(!s.shows(at(142.0), false));
    }

    #[test]
    fn a_screen_gone_with_the_closed_lid_stays_owed() {
        let s = |n: u16| Screen { name: vec![n, 0], rect: (0, 0, 1, 1) };
        let both: Ramps = [(vec![1, 0], linear()), (vec![2, 0], linear())].into();
        // Only the external screen is there: the laptop's own is still to be lit.
        let left = owed(&both, &[s(2)], |_| true);
        assert_eq!(left.keys().collect::<Vec<_>>(), [&vec![1, 0]]);
        assert!(!still_dark(&left, &[s(2)], &[]) && still_dark(&left, &[s(1), s(2)], &[]));
        // Still listed behind the closed lid: not to be waited for.
        assert!(!still_dark(&left, &[s(1), s(2)], &[vec![1, 0]]));
        assert!(owed(&left, &[s(1), s(2)], |_| true).is_empty());
        assert_eq!(owed(&both, &[], |_| true).len(), 2);
        // One that refuses must not keep the others dark.
        assert_eq!(owed(&both, &[s(1), s(2)], |s| s.name[0] == 2).keys().next(), Some(&vec![1, 0]));
        assert!(lit(None) && lit(Some(linear())) && !lit(Some(BLACK)));
    }

    #[test]
    fn a_record_from_before_a_restart_is_dropped() {
        let now = std::time::SystemTime::now();
        let ago = |s| now - Duration::from_secs(s);
        assert!(outdated(ago(100), now, Duration::from_secs(50)));
        assert!(!outdated(ago(20), now, Duration::from_secs(50)));
    }

    #[test]
    fn nothing_is_revealed_while_signing_in() {
        let long = Duration::from_secs(600);
        assert!(!may_reveal(false, long, false));
        assert!(!may_reveal(false, long, true));
        assert!(!may_reveal(true, Duration::from_secs(9), false));
        assert!(may_reveal(true, Duration::from_secs(10), false));
        assert!(may_reveal(true, Duration::from_secs(2), true));
    }

    #[test]
    fn a_controlled_screen_stays_black_while_it_is_being_used() {
        assert!(!input_paused(5000, 5000));
        assert!(!input_paused(7999, 5000));
        assert!(input_paused(8000, 5000));
        // Input noted after the clock was read.
        assert!(!input_paused(5000, 5001));
        // The minute of black runs on during input; the next pause shows the icon.
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut s = RevealSchedule::default();
        assert!(s.shows(at(0), false));
        assert!(!s.shows(at(4), true));
        assert!(!s.shows(at(63), false));
        assert!(!s.shows(at(70), true));
        assert!(s.shows(at(90), false));
    }

    #[test]
    fn saved_ramps_round_trip_and_black_ones_are_not_restored() {
        let mut ramps = HashMap::new();
        ramps.insert(vec![b'A' as u16, 0], linear());
        assert!(decode(&encode(&ramps)) == ramps);
        assert_eq!(usable(Some(BLACK))[255], 0xffff);
        assert_eq!(usable(None)[767], 0xffff);
    }
}
