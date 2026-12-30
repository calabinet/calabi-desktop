//! Physical privacy shield using SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE).
//! Proven-5b to cover the physical display with pure black while remaining 100% transparent
//! to DXGI Desktop Duplication on BOTH `Default` and `Winlogon` desktops.
//! That window is below the Start menu, consent prompts and the pointer, so it is only the
//! fallback: with `engage_cover` it instead puts a badge window on each physical screen and
//! keeps those screens black through their gamma ramps.

use std::sync::atomic::{AtomicU32, AtomicU8, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::gamma::Blackout;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{GetStockObject, BLACK_BRUSH, HBRUSH};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, OpenInputDesktop, SetThreadDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS,
    HDESK,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetSystemMetrics, IsWindowVisible, PeekMessageW, PostThreadMessageW, RegisterClassW,
    SetLayeredWindowAttributes, SetWindowDisplayAffinity, ShowWindow, TranslateMessage, CS_HREDRAW,
    CS_VREDRAW, LWA_ALPHA, MSG, PM_NOREMOVE, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_SHOWNA, WDA_EXCLUDEFROMCAPTURE, WM_QUIT, WNDCLASSW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    WS_VISIBLE,
};

unsafe extern "system" fn shield_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

const SHIELD_PENDING: u8 = 0;
const SHIELD_ACTIVE: u8 = 1;
const SHIELD_FAILED: u8 = 2;
/// Right after a sign-in the new session can refuse the badge window for a few seconds. Giving up
/// then would disconnect the physical screens instead of blacking them out.
const COVER_WAIT: Duration = Duration::from_secs(5);

/// Polls `state` until it is active, calling `restart` each time it has failed.
fn wait_active(state: &AtomicU8, limit: Duration, mut restart: impl FnMut()) -> bool {
    let started = Instant::now();
    loop {
        match state.load(Ordering::Acquire) {
            SHIELD_ACTIVE => return true,
            _ if started.elapsed() >= limit => return false,
            SHIELD_FAILED => restart(),
            _ => {}
        }
        thread::sleep(Duration::from_millis(50));
    }
}

pub struct PrivacyShield {
    active: bool,
    tid: Arc<AtomicU32>,
    state: Arc<AtomicU8>,
    handle: Option<JoinHandle<()>>,
    badge: bool,
    shared: bool,
    cover: Option<Blackout>,
}

impl PrivacyShield {
    pub fn new() -> Self {
        Self {
            active: false,
            tid: Arc::new(AtomicU32::new(0)),
            state: Arc::new(AtomicU8::new(SHIELD_PENDING)),
            handle: None,
            badge: false,
            shared: false,
            cover: None,
        }
    }

    /// Keeps the physical screens connected: black, with the icon shown now and then.
    /// `shared` says they are the ones being controlled, there being no virtual monitor.
    pub fn engage_cover(&mut self, shared: bool) -> Result<(), String> {
        self.set_enabled(false);
        self.badge = true;
        self.shared = shared;
        self.set_enabled(true);
        let started = Instant::now();
        let state = Arc::clone(&self.state);
        let active = wait_active(&state, COVER_WAIT, || self.reattach_desktop());
        if started.elapsed() >= Duration::from_millis(100) {
            crate::log_agent_line(&format!(
                "cover window: ready={active} after another {} ms",
                started.elapsed().as_millis()
            ));
        }
        let engaged = if active {
            Blackout::engage(Arc::clone(&self.state), SHIELD_ACTIVE, shared)
        } else {
            Err("cover window unavailable".into())
        };
        match engaged {
            Ok(cover) => {
                self.cover = Some(cover);
                Ok(())
            }
            Err(e) => {
                self.set_enabled(false);
                Err(e)
            }
        }
    }

    pub fn active(&self) -> bool {
        self.active
    }

    pub fn covering(&self) -> bool {
        self.cover.is_some()
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.active = enabled;
        if enabled && self.handle.is_none() {
            self.start_window();
        } else if !enabled {
            self.stop_window();
            self.cover = None;
            self.badge = false;
        }
    }

    pub fn reattach_desktop(&mut self) {
        if self.active {
            self.stop_window();
            self.start_window();
        }
    }

    pub fn mode_label(&self) -> &'static str {
        if !self.active {
            return "none";
        }
        if let Some(cover) = &self.cover {
            // The ramp holds while the window is rebuilt on another desktop.
            let lost = !cover.healthy() || self.state.load(Ordering::Acquire) == SHIELD_FAILED;
            return if lost { "failed" } else { "overlay" };
        }
        match self.state.load(Ordering::Acquire) {
            SHIELD_ACTIVE => "overlay",
            SHIELD_PENDING => "initializing",
            _ => "failed",
        }
    }

    fn start_window(&mut self) {
        let tid_slot = Arc::clone(&self.tid);
        let state = Arc::clone(&self.state);
        let badge = self.badge;
        let shared = self.shared;
        tid_slot.store(0, Ordering::SeqCst);
        state.store(SHIELD_PENDING, Ordering::SeqCst);

        let h = thread::spawn(move || {
            let mut hdesk: Option<HDESK> = None;
            if let Ok(hd) = unsafe {
                OpenInputDesktop(
                    DESKTOP_CONTROL_FLAGS(0),
                    false,
                    DESKTOP_ACCESS_FLAGS(0x0200_0000),
                )
            } {
                if unsafe { SetThreadDesktop(hd) }.is_err() {
                    unsafe {
                        let _ = CloseDesktop(hd);
                    }
                    state.store(SHIELD_FAILED, Ordering::Release);
                    return;
                }
                hdesk = Some(hd);
            }
            if hdesk.is_none() {
                state.store(SHIELD_FAILED, Ordering::Release);
                return;
            }
            let mut msg = MSG::default();
            unsafe {
                let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
            }
            let tid = unsafe { GetCurrentThreadId() };
            if tid_slot
                .compare_exchange(0, tid, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                if let Some(hd) = hdesk {
                    unsafe {
                        let _ = CloseDesktop(hd);
                    }
                }
                return;
            }

            if badge {
                crate::badge::run(&state, SHIELD_PENDING, SHIELD_ACTIVE, SHIELD_FAILED, shared);
                if let Some(hd) = hdesk {
                    unsafe {
                        let _ = CloseDesktop(hd);
                    }
                }
                return;
            }

            let cls: Vec<u16> = "CalabiPrivacyShieldWnd\0".encode_utf16().collect();
            let title: Vec<u16> = "Calabi Privacy Shield\0".encode_utf16().collect();
            let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
            let wc = WNDCLASSW {
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(shield_wnd_proc),
                hInstance: hinst.into(),
                hbrBackground: HBRUSH(unsafe { GetStockObject(BLACK_BRUSH).0 }),
                lpszClassName: PCWSTR(cls.as_ptr()),
                ..Default::default()
            };
            unsafe {
                let _ = RegisterClassW(&wc);
            }

            let vx = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
            let vy = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
            let vw = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) }.max(640);
            let vh = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) }.max(480);

            let hwnd_res = unsafe {
                CreateWindowExW(
                    WS_EX_TOPMOST
                        | WS_EX_TOOLWINDOW
                        | WS_EX_NOACTIVATE
                        | WS_EX_LAYERED
                        | WS_EX_TRANSPARENT,
                    PCWSTR(cls.as_ptr()),
                    PCWSTR(title.as_ptr()),
                    WS_POPUP | WS_VISIBLE,
                    vx,
                    vy,
                    vw,
                    vh,
                    None,
                    None,
                    Some(hinst.into()),
                    None,
                )
            };
            if let Ok(hwnd) = hwnd_res {
                // Clicks, the controller's included, only pass through to other programs'
                // windows when the window is layered as well as transparent.
                let _ = unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA) };
                if unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) }.is_ok() {
                    unsafe {
                        let _ = ShowWindow(hwnd, SW_SHOWNA);
                    }
                    if unsafe { IsWindowVisible(hwnd) }.as_bool() {
                        state.store(SHIELD_ACTIVE, Ordering::Release);
                    } else {
                        state.store(SHIELD_FAILED, Ordering::Release);
                    }
                    let mut msg = MSG::default();
                    unsafe {
                        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                    }
                } else {
                    state.store(SHIELD_FAILED, Ordering::Release);
                }
                unsafe {
                    state.store(SHIELD_FAILED, Ordering::Release);
                    let _ = DestroyWindow(hwnd);
                }
            } else {
                state.store(SHIELD_FAILED, Ordering::Release);
            }
            if let Some(hd) = hdesk {
                unsafe {
                    let _ = CloseDesktop(hd);
                }
            }
        });

        // Wait up to 200ms for CreateWindowExW + SetWindowDisplayAffinity to report ACTIVE or FAILED
        // so CaptureHello reports the true shield state rather than an optimistic assumption.
        for _ in 0..100 {
            if self.state.load(Ordering::Acquire) != SHIELD_PENDING {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(2));
        }
        self.handle = Some(h);
    }

    fn stop_window(&mut self) {
        let tid = self.tid.swap(u32::MAX, Ordering::SeqCst);
        if tid != 0 && tid != u32::MAX {
            unsafe {
                let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        self.state.store(SHIELD_PENDING, Ordering::SeqCst);
    }
}

impl Drop for PrivacyShield {
    fn drop(&mut self) {
        self.active = false;
        self.stop_window();
    }
}

// Query this agent's own session, never the currently active user on another console.
fn safe_session(
    state: windows::Win32::System::RemoteDesktop::WTS_CONNECTSTATE_CLASS,
    flags: i32,
    has_user: bool,
) -> bool {
    use windows::Win32::System::RemoteDesktop::*;
    let locked = flags == WTS_SESSIONSTATE_LOCK as i32;
    (state == WTSActive && locked) || (state == WTSConnected && (!has_user || locked))
}

/// Whether this session is locked. The lock screen's first page is still on the
/// Default desktop, so the input desktop alone does not tell.
pub fn session_locked() -> bool {
    use windows::Win32::System::RemoteDesktop::WTS_SESSIONSTATE_LOCK;
    session_info()
        .is_some_and(|(_, flags, has_user)| has_user && flags == WTS_SESSIONSTATE_LOCK as i32)
}

/// Whether someone is connected to this session right now, not merely disconnected from it.
pub fn session_active() -> bool {
    use windows::Win32::System::RemoteDesktop::WTSActive;
    session_info().is_some_and(|(state, _, _)| state == WTSActive)
}

/// Who is signed in to this session.
pub fn session_user() -> Option<String> {
    use windows::Win32::System::RemoteDesktop::*;
    let read = |class| unsafe {
        let mut buffer = windows::core::PWSTR::null();
        let mut size = 0;
        WTSQuerySessionInformationW(None, WTS_CURRENT_SESSION, class, &mut buffer, &mut size).ok()?;
        if buffer.is_null() {
            return None;
        }
        let text = buffer.to_string().ok();
        WTSFreeMemory(buffer.0.cast());
        text
    };
    let name = read(WTSUserName).filter(|n| !n.is_empty())?;
    Some(format!("{}\\{name}", read(WTSDomainName).unwrap_or_default()))
}

/// This session's connect state, lock flags and whether anyone is signed in to it.
fn session_info() -> Option<(
    windows::Win32::System::RemoteDesktop::WTS_CONNECTSTATE_CLASS,
    i32,
    bool,
)> {
    use windows::Win32::System::RemoteDesktop::*;
    let mut buffer = windows::core::PWSTR::null();
    let mut size = 0;
    unsafe {
        if WTSQuerySessionInformationW(
            None,
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut buffer,
            &mut size,
        )
        .is_err()
            || buffer.is_null()
        {
            return None;
        }
        let mut found = None;
        if size as usize >= std::mem::size_of::<WTSINFOEXW>() {
            let info = &*buffer.0.cast::<WTSINFOEXW>();
            if info.Level == 1 {
                let data = info.Data.WTSInfoExLevel1;
                found = Some((data.SessionState, data.SessionFlags, data.UserName[0] != 0));
            }
        }
        WTSFreeMemory(buffer.0.cast());
        found
    }
}

fn local_release_safe() -> bool {
    session_info().is_some_and(|(state, flags, has_user)| safe_session(state, flags, has_user))
}

pub fn recover_locally() {
    while !local_release_safe() {
        crate::input::lock_workstation_now();
        for _ in 0..8 {
            thread::sleep(std::time::Duration::from_millis(250));
            if local_release_safe() {
                return;
            }
        }
    }
}

/// Locks this session if it is the unlocked one on show. Unlike `recover_locally` it gives up
/// once the session is no longer connected: another one is on the screens by then.
pub fn lock_if_exposed() {
    while session_active() && !session_locked() {
        crate::input::lock_workstation_now();
        for _ in 0..8 {
            thread::sleep(std::time::Duration::from_millis(250));
            if !session_active() || session_locked() {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::RemoteDesktop::*;
    #[test]
    fn a_refused_cover_window_is_tried_again() {
        let state = AtomicU8::new(SHIELD_FAILED);
        let mut restarts = 0;
        assert!(wait_active(&state, COVER_WAIT, || {
            restarts += 1;
            let next = if restarts == 3 { SHIELD_ACTIVE } else { SHIELD_FAILED };
            state.store(next, Ordering::Release);
        }));
        assert_eq!(restarts, 3);
        // Ready at once: nothing is restarted.
        assert!(wait_active(&state, COVER_WAIT, || panic!("already active")));
        state.store(SHIELD_PENDING, Ordering::Release);
        assert!(!wait_active(&state, Duration::from_millis(120), || panic!("only pending")));
    }

    #[test]
    fn local_guard_requires_positive_evidence() {
        assert!(safe_session(WTSConnected, 1, false));
        assert!(safe_session(WTSActive, 0, true));
        assert!(!safe_session(WTSActive, 1, true));
        assert!(!safe_session(WTSDisconnected, 0, false));
        assert!(!safe_session(WTSConnectQuery, 0, false));
    }
}
