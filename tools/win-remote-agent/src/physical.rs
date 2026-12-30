//! Resolution and scale of the physical screens, for a computer without the virtual monitor.
//! Nothing changes until the controller picks something. What a screen had before is written to
//! `remote-mode-restore.json` first, so that it can be put back when the session ends, by the
//! watchdog when this process was killed, or else by the next session. Modes are never written to
//! the registry, so a restart of Windows undoes them too. The scale is kept by Windows per user:
//! it is only known to be back once that user's desktop shows, not behind the lock screen.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Devices::Display::*;
use windows::Win32::Graphics::Gdi::{
    ChangeDisplaySettingsExW, EnumDisplaySettingsW, CDS_TYPE, DEVMODEW, DISP_CHANGE_SUCCESSFUL,
    ENUM_DISPLAY_SETTINGS_MODE,
};

use crate::capture::FrameSource;
use crate::vdd::{
    attach_input_desktop, current_refresh, display_id, query_scale, resize_active_gdi, scale_steps,
    set_scale, set_scale_step, source_gdi_name, wait_for, SavedTopology,
};

const MIN_WIDTH: u32 = 800;
const MIN_HEIGHT: u32 = 600;
const SCALE_TRIES: u32 = 4;
const SCALE_RETRY: Duration = Duration::from_millis(750);

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
struct SavedMode {
    id: u32,
    w: u32,
    h: u32,
    hz: u32,
}

/// `step` is Windows' own value, relative to the scale it recommends, so it stays right at any
/// resolution.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
struct SavedScale {
    user: String,
    monitor: String,
    step: i32,
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
struct Journal {
    layout: Option<SavedTopology>,
    modes: Vec<SavedMode>,
    scales: Vec<SavedScale>,
}

impl Journal {
    fn load(path: &Path) -> Self {
        let Ok(bytes) = std::fs::read(path) else {
            return Self::default();
        };
        let mut j: Self = serde_json::from_slice(&bytes).unwrap_or_else(|e| {
            crate::log_agent_line(&format!("unreadable screen record: {e}"));
            Self::default()
        });
        if j.layout.as_ref().is_some_and(|l| !l.valid()) {
            j.layout = None;
        }
        j
    }

    fn save(&self, path: &Path) -> Result<(), String> {
        if self.layout.is_none() && self.scales.is_empty() {
            return match std::fs::remove_file(path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
                _ => Ok(()),
            };
        }
        let write = || -> std::io::Result<()> {
            std::fs::create_dir_all(path.parent().unwrap())?;
            let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
            let mut file = std::fs::File::create(&tmp)?;
            file.write_all(&serde_json::to_vec(self)?)?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp, path)
        };
        write().map_err(|e| format!("save screen settings: {e}"))
    }

    /// The first value seen is the original; later ones are our own changes.
    fn keep_scale(&mut self, new: SavedScale) {
        if !self.scales.iter().any(|s| s.user == new.user && s.monitor == new.monitor) {
            self.scales.push(new);
        }
    }
}

fn journal_path() -> PathBuf {
    let base = std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    base.join("Calabi").join("remote-mode-restore.json")
}

pub fn pending() -> bool {
    journal_path().exists()
}

fn active() -> Result<SavedTopology, String> {
    SavedTopology::query(QDC_ONLY_ACTIVE_PATHS)
}

fn path_of(topology: &SavedTopology, id: u32) -> Option<DISPLAYCONFIG_PATH_INFO> {
    topology.paths().iter().find(|p| display_id(p) == Some(id)).copied()
}

fn monitor_name(p: &DISPLAYCONFIG_PATH_INFO) -> Option<String> {
    let mut req = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
    req.header = DISPLAYCONFIG_DEVICE_INFO_HEADER {
        r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
        size: size_of_val(&req) as u32,
        adapterId: p.targetInfo.adapterId,
        id: p.targetInfo.id,
    };
    if unsafe { DisplayConfigGetDeviceInfo(&mut req.header) } != 0 {
        return None;
    }
    let n = req.monitorDevicePath.iter().position(|&c| c == 0)?;
    (n > 0).then(|| String::from_utf16_lossy(&req.monitorDevicePath[..n]).to_ascii_lowercase())
}

fn listed_modes(gdi: &[u16]) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    for index in 0..8192u32 {
        let mut dm = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        if !unsafe {
            EnumDisplaySettingsW(PCWSTR(gdi.as_ptr()), ENUM_DISPLAY_SETTINGS_MODE(index), &mut dm)
        }
        .as_bool()
        {
            break;
        }
        let size = (dm.dmPelsWidth, dm.dmPelsHeight);
        if dm.dmBitsPerPel == 32 && !out.contains(&size) {
            out.push(size);
        }
    }
    out
}

/// The sizes worth offering: the screen's own shape, so nothing is stretched or barred there.
fn offered_sizes(mut listed: Vec<(u32, u32)>, own: (u32, u32)) -> Vec<(u32, u32)> {
    let shape = own.0 as f64 / own.1.max(1) as f64;
    listed.retain(|&(w, h)| {
        (w, h) == own
            || (w.max(h) >= MIN_WIDTH
                && w.min(h) >= MIN_HEIGHT
                && ((w as f64 / h as f64) / shape - 1.0).abs() < 0.01)
    });
    listed.sort_by_key(|&(w, h)| (w as u64 * h as u64, w));
    listed
}

/// Puts the resolutions back. False when it has to be tried again.
fn restore_layout(journal: &mut Journal) -> bool {
    let Some(saved) = journal.layout.as_ref() else {
        return true;
    };
    attach_input_desktop();
    // Adapter ids are new after a restart of Windows, which has undone the change itself.
    let gone = SavedTopology::query(QDC_ALL_PATHS).is_ok_and(|now| saved.names_missing_adapter(&now));
    if !gone {
        let same = active().is_ok_and(|now| saved.matches(&now) && saved.same_refresh(&now));
        if let Err(e) = if same { Ok(()) } else { saved.apply() } {
            // The screens may have changed since: go back to what Windows has stored for them.
            let rc = unsafe {
                ChangeDisplaySettingsExW(PCWSTR::null(), None, None, CDS_TYPE(0), None)
            };
            crate::log_agent_line(&format!("resolution not restored exactly: {e}; stored one: {rc:?}"));
            if rc != DISP_CHANGE_SUCCESSFUL {
                return false;
            }
        }
    }
    journal.layout = None;
    journal.modes.clear();
    true
}

/// Puts the scales of the user signed in here back. False when one has to be tried again:
/// behind the lock screen the change is made, but not trusted.
fn restore_scales(journal: &mut Journal) -> bool {
    let Some(user) = crate::privacy::session_user() else {
        return journal.scales.is_empty();
    };
    if !journal.scales.iter().any(|s| s.user == user) {
        return true;
    }
    attach_input_desktop();
    let at_desktop = crate::gamma::at_desktop();
    let Ok(now) = active() else {
        return false;
    };
    let mut done = true;
    for p in now.paths() {
        let Some(name) = monitor_name(p) else { continue };
        journal.scales.retain(|s| {
            if s.user != user || s.monitor != name {
                return true;
            }
            let set = set_scale_step(p, s.step);
            let back = set.is_ok() && query_scale(p).is_ok_and(|(_, current, _)| current == s.step);
            if back && at_desktop {
                return false;
            }
            done = false;
            true
        });
    }
    done
}

/// Undoes what an earlier process left behind. False when something has to be tried again:
/// the screen is off, or the scale needs its user's desktop.
pub fn recover() -> bool {
    let path = journal_path();
    if !path.exists() {
        return true;
    }
    let mut journal = Journal::load(&path);
    let layout = restore_layout(&mut journal);
    let done = restore_scales(&mut journal) && layout;
    if let Err(e) = journal.save(&path) {
        crate::log_agent_line(&e);
    }
    done
}

#[derive(Default)]
pub struct PhysicalScreens {
    enabled: bool,
    /// An earlier session's scale is still to be put back.
    leftover: bool,
    size: Option<(u32, u32, u32)>,
    /// Display and percent still to be set; 0 puts the original back.
    scale_due: Option<(u32, u32)>,
    /// What the scale was last asked to be.
    scale_asked: Option<(u32, u32)>,
    tries: u32,
    next: Option<Instant>,
    touched_scale: bool,
    touched: bool,
    /// Display, percent it has and percent it was asked to have, once given up on.
    scale_missed: Option<(u32, u32, u32)>,
    /// `scale_missed` is new.
    news: bool,
}

/// The frame rate every screen is expected to manage; only more than that is worth a word.
const USUAL_HZ: u32 = 60;

/// (has, asked for) where a screen cannot show the frame rate chosen, else zeros.
fn refresh_shortfall(has: u32, asked: u32) -> (u32, u32) {
    if asked > USUAL_HZ && has > 0 && has + 1 < asked { (has, asked) } else { (0, 0) }
}

impl PhysicalScreens {
    pub fn new(enabled: bool, leftover: bool) -> Self {
        Self { enabled, leftover, ..Self::default() }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn scale_touched(&self) -> bool {
        self.touched_scale
    }

    /// What did not turn out as chosen on a screen, as (has, asked for): refresh rate and scale.
    pub fn shortfall(&self, id: u32, fps: u32) -> ((u32, u32), (u32, u32)) {
        if !self.enabled {
            return Default::default();
        }
        attach_input_desktop();
        let has = active()
            .ok()
            .and_then(|t| source_gdi_name(&path_of(&t, id)?))
            .map_or(0, |gdi| current_refresh(&gdi));
        let scale = self.scale_missed.filter(|m| m.0 == id).map_or((0, 0), |m| (m.1, m.2));
        (refresh_shortfall(has, fps), scale)
    }

    /// Whether a failure has come up since the last call.
    pub fn take_news(&mut self) -> bool {
        std::mem::take(&mut self.news)
    }

    /// The sizes and scales a screen can be set to; empty where that is not possible.
    pub fn choices(&self, id: u32) -> (Vec<(u32, u32)>, Vec<u32>) {
        if !self.enabled {
            return Default::default();
        }
        attach_input_desktop();
        let Some((path, now)) = active().ok().and_then(|t| {
            let p = path_of(&t, id)?;
            let m = t.source(&p)?;
            Some((p, (m.width, m.height)))
        }) else {
            return Default::default();
        };
        let own = self
            .touched
            .then(|| Journal::load(&journal_path()))
            .and_then(|j| j.modes.iter().find(|m| m.id == id).map(|m| (m.w, m.h)))
            .unwrap_or(now);
        let sizes = source_gdi_name(&path).map(|gdi| offered_sizes(listed_modes(&gdi), own));
        let scales = query_scale(&path).map(scale_steps).unwrap_or_default();
        (sizes.unwrap_or_default(), scales)
    }

    /// Sets one screen; 0 puts back what it had. The scale can still be due when this returns.
    pub fn request(
        &mut self,
        source: &mut dyn FrameSource,
        id: u32,
        (w, h): (u32, u32),
        scale: u32,
    ) -> Result<(), String> {
        self.scale_due = Some((id, scale));
        self.scale_missed = None;
        self.tries = 0;
        self.next = None;
        self.scale_asked = (scale != 0).then_some((id, scale));
        self.size = (w != 0 && h != 0).then_some((id, w, h));
        let resized = self.resize(source, id, w, h);
        self.poll(source);
        resized
    }

    fn resize(&mut self, source: &mut dyn FrameSource, id: u32, w: u32, h: u32) -> Result<(), String> {
        attach_input_desktop();
        let now = active()?;
        let path = path_of(&now, id).ok_or("unknown display")?;
        let gdi = source_gdi_name(&path).ok_or("display has no name")?;
        let size = now.source(&path).map(|m| (m.width, m.height)).ok_or("display has no mode")?;
        let file = journal_path();
        let mut journal = Journal::load(&file);
        let original = journal.modes.iter().find(|m| m.id == id).cloned();
        let (target, hz) = match (&original, (w, h)) {
            (None, (0, _) | (_, 0)) => return Ok(()),
            (Some(m), (0, _) | (_, 0)) => ((m.w, m.h), m.hz),
            (Some(m), wanted) => (wanted, m.hz),
            (None, wanted) => (wanted, current_refresh(&gdi)),
        };
        if target == size {
            return Ok(());
        }
        if original.is_none() && !listed_modes(&gdi).contains(&target) {
            return Err(format!("{}x{} is not a mode of this screen", target.0, target.1));
        }
        if journal.layout.is_none() {
            journal.modes = now
                .paths()
                .iter()
                .filter_map(|p| {
                    let m = now.source(p)?;
                    let hz = current_refresh(&source_gdi_name(p)?);
                    Some(SavedMode { id: display_id(p)?, w: m.width, h: m.height, hz })
                })
                .collect();
            journal.layout = Some(now);
            journal.save(&file)?;
        }
        self.touched = true;
        let shown = source.active_display_id();
        let applied = resize_active_gdi(&gdi, target.0, target.1, hz).and_then(|()| {
            wait_for("physical_mode", || {
                let t = active().ok()?;
                let m = t.source(&path_of(&t, id)?)?;
                ((m.width, m.height) == target).then_some(())
            })
        });
        Self::recapture(source, shown);
        applied
    }

    fn recapture(source: &mut dyn FrameSource, shown: u32) {
        if let Err(e) = source.refresh_displays(None).and_then(|()| source.select_display(shown)) {
            // The capture loop keeps trying on its own.
            crate::log_agent_line(&format!("capture after a display change: {e}"));
        }
    }

    /// Signing in loads the user's own display settings over ours.
    pub fn on_unlock(&mut self, source: &mut dyn FrameSource) {
        if !self.enabled {
            return;
        }
        if let Some((id, w, h)) = self.size {
            if let Err(e) = self.resize(source, id, w, h) {
                crate::log_agent_line(&format!("resolution after sign-in: {e}"));
            }
        }
        if self.scale_due.is_none() {
            self.scale_due = self.scale_asked;
        }
        self.tries = 0;
        self.next = None;
    }

    /// Sets the scale once the desktop shows. True when it was changed.
    pub fn poll(&mut self, source: &mut dyn FrameSource) -> bool {
        if !self.enabled
            || (self.scale_due.is_none() && !self.leftover)
            || self.next.is_some_and(|at| Instant::now() < at)
        {
            return false;
        }
        self.next = Some(Instant::now() + SCALE_RETRY);
        if !crate::gamma::at_desktop() {
            return false;
        }
        let file = journal_path();
        if std::mem::take(&mut self.leftover) {
            let mut journal = Journal::load(&file);
            self.leftover = !restore_scales(&mut journal) && self.tries < SCALE_TRIES;
            self.tries += 1;
            let _ = journal.save(&file);
            if self.leftover || self.scale_due.is_none() {
                return !self.leftover;
            }
            self.tries = 0;
        }
        let Some((id, percent)) = self.scale_due else {
            return false;
        };
        match self.apply_scale(&file, id, percent) {
            Ok(changed) => {
                self.scale_due = None;
                self.news |= self.scale_missed.take().is_some();
                if changed {
                    let shown = source.active_display_id();
                    Self::recapture(source, shown);
                }
                changed
            }
            Err(e) => {
                self.tries += 1;
                if self.tries >= SCALE_TRIES {
                    crate::log_agent_line(&format!("scale {percent}% not set: {e}"));
                    self.scale_due = None;
                    if percent != 0 {
                        let has = active()
                            .ok()
                            .and_then(|t| query_scale(&path_of(&t, id)?).ok())
                            .and_then(crate::vdd::scale_percent);
                        self.scale_missed = Some((id, has.unwrap_or(0), percent));
                        self.news = true;
                    }
                }
                false
            }
        }
    }

    fn apply_scale(&mut self, file: &Path, id: u32, percent: u32) -> Result<bool, String> {
        attach_input_desktop();
        let path = path_of(&active()?, id).ok_or("unknown display")?;
        let user = crate::privacy::session_user().ok_or("nobody is signed in")?;
        let monitor = monitor_name(&path).ok_or("screen has no name")?;
        let (_, before, _) = query_scale(&path)?;
        let mut journal = Journal::load(file);
        if percent == 0 {
            let Some(saved) = journal
                .scales
                .iter()
                .find(|s| s.user == user && s.monitor == monitor)
                .map(|s| s.step)
            else {
                return Ok(false);
            };
            set_scale_step(&path, saved)?;
            if query_scale(&path)?.1 != saved {
                return Err("not applied".into());
            }
            journal.scales.retain(|s| s.user != user || s.monitor != monitor);
            journal.save(file)?;
            return Ok(before != saved);
        }
        journal.keep_scale(SavedScale { user, monitor, step: before });
        journal.save(file)?;
        self.touched_scale = true;
        set_scale(&path, percent)?;
        let after = query_scale(&path)?;
        if crate::vdd::scale_percent(after) != Some(percent) {
            return Err("not applied".into());
        }
        Ok(after.1 != before)
    }

    /// At the end of a session. What cannot be finished behind the lock screen stays recorded and
    /// is finished by the watchdog.
    pub fn restore(&mut self) {
        if self.touched || self.touched_scale {
            recover();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_sizes_of_the_screens_own_shape_are_offered() {
        let listed = vec![
            (1920, 1080), (640, 480), (1024, 768), (1366, 768), (1280, 720), (720, 400), (2560, 1440),
        ];
        assert_eq!(
            offered_sizes(listed, (1920, 1080)),
            [(1280, 720), (1366, 768), (1920, 1080), (2560, 1440)]
        );
        // Turned on its side.
        assert_eq!(offered_sizes(vec![(1080, 1920), (720, 1280), (1920, 1080)], (1080, 1920)),
            [(720, 1280), (1080, 1920)]);
    }

    #[test]
    fn the_original_scale_survives_later_changes_and_other_users() {
        let one = |user: &str, step| SavedScale { user: user.into(), monitor: "m".into(), step };
        let mut j = Journal::default();
        j.keep_scale(one("a", 0));
        j.keep_scale(one("a", 2));
        j.keep_scale(one("b", 1));
        assert_eq!(j.scales, [one("a", 0), one("b", 1)]);
    }

    #[test]
    fn the_record_is_rewritten_and_goes_away_once_empty() {
        let dir = std::env::temp_dir().join(format!("calabi-mode-journal-{}", std::process::id()));
        let file = dir.join("restore.json");
        let mut j = Journal::default();
        j.keep_scale(SavedScale { user: "u".into(), monitor: "m".into(), step: 1 });
        j.save(&file).unwrap();
        j.save(&file).unwrap();
        let mut back = Journal::load(&file);
        assert_eq!(back.scales, j.scales);
        back.scales.clear();
        back.save(&file).unwrap();
        assert!(!file.exists());
        back.save(&file).unwrap();
        std::fs::write(&file, b"{broken").unwrap();
        assert!(Journal::load(&file).layout.is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_session_with_the_virtual_monitor_offers_and_touches_nothing() {
        let mut p = PhysicalScreens::new(false, true);
        let mut source = crate::capture::SyntheticCapturer::new(640, 480, 0, 0);
        assert_eq!(p.choices(1), (vec![], vec![]));
        assert!(!p.poll(&mut source));
        p.on_unlock(&mut source);
        p.restore();
        assert!(!p.touched && !p.touched_scale);
        p.scale_missed = Some((1, 100, 150));
        assert_eq!(p.shortfall(1, 120), ((0, 0), (0, 0)));
    }

    #[test]
    fn only_a_frame_rate_beyond_the_usual_is_checked_against_the_screen() {
        assert_eq!(refresh_shortfall(60, 120), (60, 120));
        assert_eq!(refresh_shortfall(119, 120), (0, 0));
        assert_eq!(refresh_shortfall(144, 120), (0, 0));
        assert_eq!(refresh_shortfall(30, 60), (0, 0));
        assert_eq!(refresh_shortfall(0, 120), (0, 0));
    }

    #[test]
    fn a_scale_given_up_on_is_reported_for_its_screen_until_asked_again() {
        let mut p = PhysicalScreens::new(true, false);
        p.scale_missed = Some((7, 100, 150));
        p.news = true;
        assert_eq!(p.shortfall(7, 60).1, (100, 150));
        assert_eq!(p.shortfall(8, 60).1, (0, 0));
        assert!(p.take_news() && !p.take_news());
    }

    #[test]
    #[ignore = "reads the real screens"]
    fn real_screens_list_their_choices() {
        let p = PhysicalScreens::new(true, false);
        let now = active().unwrap();
        for path in now.paths() {
            let id = display_id(path).unwrap();
            let size = now.source(path).map(|m| (m.width, m.height)).unwrap();
            let (sizes, scales) = p.choices(id);
            println!("{id} {size:?} {:?} {sizes:?} {scales:?}", query_scale(path));
            assert!(sizes.contains(&size) && scales.contains(&100));
            assert!(monitor_name(path).is_some());
        }
        println!("user known: {}", crate::privacy::session_user().is_some());
    }
}
