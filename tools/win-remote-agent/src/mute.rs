//! Keeps this computer silent during a remote session. Process loopback taps the
//! applications' streams before the output device, so muting the devices does not
//! mute what the controller hears.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    eRender, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED,
};

fn saved_path() -> PathBuf {
    let base = std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    base.join("Calabi").join("remote-mute-restore.txt")
}

fn enumerator() -> Option<IMMDeviceEnumerator> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()
    }
}

fn volume(device: &IMMDevice) -> Option<IAudioEndpointVolume> {
    unsafe { device.Activate(CLSCTX_ALL, None).ok() }
}

/// Mutes every active output that is not muted and adds it to `ours`. A device
/// the user had muted stays out of it, so it is still muted afterwards.
fn mute_all(all: &IMMDeviceEnumerator, ours: &mut BTreeSet<String>) {
    let Ok(devices) = (unsafe { all.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) }) else {
        return;
    };
    for index in 0..unsafe { devices.GetCount() }.unwrap_or(0) {
        let Ok(device) = (unsafe { devices.Item(index) }) else {
            continue;
        };
        let Some(control) = volume(&device) else {
            continue;
        };
        if unsafe { control.GetMute() }.is_ok_and(|m| m.as_bool()) {
            continue;
        }
        let Ok(raw) = (unsafe { device.GetId() }) else {
            continue;
        };
        let id = unsafe { raw.to_string() }.unwrap_or_default();
        unsafe { CoTaskMemFree(Some(raw.0.cast())) };
        // Record before muting, so a kill in between cannot leave it muted for good.
        if ours.insert(id) {
            save(ours);
        }
        let _ = unsafe { control.SetMute(true, std::ptr::null()) };
    }
}

fn save(ids: &BTreeSet<String>) {
    let path = saved_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(path, ids.iter().cloned().collect::<Vec<_>>().join("\n"));
}

fn unmute(all: &IMMDeviceEnumerator, ids: &BTreeSet<String>) {
    for id in ids {
        let id = HSTRING::from(id.as_str());
        let device = unsafe { all.GetDevice(PCWSTR(id.as_ptr())) };
        if let Some(control) = device.ok().as_ref().and_then(volume) {
            let _ = unsafe { control.SetMute(false, std::ptr::null()) };
        }
    }
    let _ = std::fs::remove_file(saved_path());
}

/// Unmutes what a killed session left muted.
pub fn recover() {
    let Ok(text) = std::fs::read_to_string(saved_path()) else {
        return;
    };
    if let Some(all) = enumerator() {
        unmute(&all, &text.lines().map(str::to_owned).collect());
    }
}

/// `--watch-mute`: restores once the agent's end of stdin closes, killed or not.
pub fn watch_parent() {
    use std::io::Read;
    let _ = std::io::stdin().read(&mut [0]);
    recover();
}

fn spawn_watchdog() -> Option<std::process::ChildStdin> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    Command::new(std::env::current_exe().ok()?)
        .arg("--watch-mute")
        .creation_flags(0x0800_0000)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?
        .stdin
        .take()
}

pub struct LocalMute {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    _watchdog: Option<std::process::ChildStdin>,
}

impl LocalMute {
    /// Mutes now and keeps outputs that appear or get unmuted later muted too.
    pub fn engage() -> Self {
        recover();
        let watchdog = spawn_watchdog();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let (first, muted) = std::sync::mpsc::channel();
        let handle = thread::spawn(move || {
            let Some(all) = enumerator() else {
                return;
            };
            let mut ours = BTreeSet::new();
            mute_all(&all, &mut ours);
            let _ = first.send(());
            while !stop_bg.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(250));
                mute_all(&all, &mut ours);
            }
            unmute(&all, &ours);
        });
        let _ = muted.recv_timeout(Duration::from_secs(2));
        Self {
            stop,
            handle: Some(handle),
            _watchdog: watchdog,
        }
    }
}

impl Drop for LocalMute {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Media::Audio::eConsole;

    #[test]
    #[ignore] // lab: needs an audio output device, and mutes it for a moment
    fn mutes_for_the_session_and_restores() {
        let all = enumerator().expect("enumerator");
        let device = unsafe { all.GetDefaultAudioEndpoint(eRender, eConsole) }.expect("device");
        let control = volume(&device).expect("volume");
        let muted = || unsafe { control.GetMute() }.unwrap().as_bool();
        let before = muted();
        let session = LocalMute::engage();
        assert!(muted());
        unsafe { control.SetMute(false, std::ptr::null()) }.unwrap();
        thread::sleep(Duration::from_millis(700));
        assert!(muted(), "unmuting at the computer is undone");
        drop(session);
        assert_eq!(muted(), before);
    }
}
