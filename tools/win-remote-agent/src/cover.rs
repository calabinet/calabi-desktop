//! `--cover-session`: a black window waiting inside a disconnected user session.
//!
//! Signing in at the logon screen makes Windows hand the console to the user's
//! existing session, unlocked desktop and all, seconds before a new agent can
//! engage privacy there. A window already in that session covers the physical
//! screens from its first frame.
//!
//! The daemon owns it through named events `<name>-ready` (set here),
//! `<name>-release` and `<name>-lock`.

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, LRESULT, WAIT_OBJECT_0, WPARAM};
use windows::Win32::Graphics::Gdi::{GetStockObject, BLACK_BRUSH, HBRUSH};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::RemoteDesktop::{ProcessIdToSessionId, WTSGetActiveConsoleSessionId};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, OpenEventW, OpenProcess, SetEvent, EVENT_MODIFY_STATE,
    PROCESS_SYNCHRONIZE, SYNCHRONIZATION_SYNCHRONIZE,
};
use windows::Win32::UI::WindowsAndMessaging::*;

// Far larger than any one screen and centred past the origin: the resolution
// the console will have is unknown while the session is disconnected.
const LEFT: i32 = -2048;
const TOP: i32 = -1080;
const WIDTH: i32 = 8192;
const HEIGHT: i32 = 4320;

#[derive(Debug, PartialEq)]
enum Next {
    Stay,
    Leave,
    Lock,
}

/// `on_console` is whether this session is the one the physical screens show.
fn next(release: bool, lock: bool, daemon_gone: bool, remoted: bool, on_console: bool) -> Next {
    if release {
        Next::Leave
    } else if (lock || daemon_gone) && on_console {
        // Nobody is left to protect the desktop: lock it before uncovering.
        Next::Lock
    } else if lock || daemon_gone || remoted {
        // Not on the physical screens: a password is needed to get there.
        Next::Leave
    } else {
        Next::Stay
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

fn open(name: &str, suffix: &str) -> Result<HANDLE, String> {
    let full: Vec<u16> = format!("{name}-{suffix}\0").encode_utf16().collect();
    unsafe {
        OpenEventW(
            SYNCHRONIZATION_SYNCHRONIZE | EVENT_MODIFY_STATE,
            false,
            PCWSTR(full.as_ptr()),
        )
    }
    .map_err(|e| format!("open {name}-{suffix}: {e}"))
}

fn signalled(handle: HANDLE) -> bool {
    unsafe { windows::Win32::System::Threading::WaitForSingleObject(handle, 0) == WAIT_OBJECT_0 }
}

fn on_console() -> bool {
    let mut own = 0;
    unsafe {
        ProcessIdToSessionId(GetCurrentProcessId(), &mut own).is_ok()
            && own == WTSGetActiveConsoleSessionId()
    }
}

pub fn run(name: &str, daemon: u32) -> Result<(), String> {
    let ready = open(name, "ready")?;
    let release = open(name, "release")?;
    let lock = open(name, "lock")?;
    let parent = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, daemon) }
        .map_err(|e| format!("open daemon process: {e}"))?;

    // No OpenInputDesktop: a disconnected session has none. The process was
    // started on winsta0\default, which is the desktop to cover.
    let hinst = unsafe { GetModuleHandleW(None) }.map_err(|e| e.to_string())?;
    let class = w!("CalabiSessionCoverWnd");
    unsafe {
        let _ = RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinst.into(),
            hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
            lpszClassName: class,
            ..Default::default()
        });
    }
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class,
            w!("Calabi Privacy Shield"),
            WS_POPUP | WS_VISIBLE,
            LEFT,
            TOP,
            WIDTH,
            HEIGHT,
            None,
            None,
            Some(hinst.into()),
            None,
        )
    }
    .map_err(|e| format!("cover window: {e}"))?;
    unsafe {
        let _ = SetEvent(ready);
    }

    let mut capture_excluded = false;
    // The window alone was never proven to beat the desktop to the screen, so the screens
    // are blacked too from the moment this session takes the console.
    let mut hold = None;
    crate::log_agent_line("session cover: ready");
    loop {
        if hold.is_none() && on_console() {
            hold = Some(crate::gamma::Hold::start());
            crate::log_agent_line("session cover: on the console, screens held black");
        }
        unsafe {
            // Kept out of the controller's picture; may only work once connected.
            if !capture_excluded {
                capture_excluded =
                    SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE).is_ok();
            }
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                LEFT,
                TOP,
                WIDTH,
                HEIGHT,
                SWP_NOACTIVATE,
            );
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).into() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        // A session disconnected from RDP still calls itself remote, and that is exactly the
        // one a sign-in switches to: only a connection that is live now counts.
        let remoted = unsafe { GetSystemMetrics(SM_REMOTESESSION) != 0 }
            && !on_console()
            && crate::privacy::session_active();
        match next(
            signalled(release),
            signalled(lock),
            signalled(parent),
            remoted,
            on_console(),
        ) {
            Next::Stay => {}
            Next::Leave => {
                crate::log_agent_line(&format!(
                    "session cover: leaving (release={} lock={} remoted={remoted} console={})",
                    signalled(release),
                    signalled(lock),
                    on_console()
                ));
                // Released with the desktop still unlocked means the agent's own black-out is in
                // place; a session that ends locks first and wants its screens back.
                if signalled(release) && on_console() && !crate::privacy::session_locked() {
                    if let Some(hold) = hold.take() {
                        hold.hand_over();
                    }
                }
                break;
            }
            Next::Lock => {
                crate::privacy::recover_locally();
                break;
            }
        }
        unsafe {
            MsgWaitForMultipleObjects(Some(&[release, lock, parent]), false, 10, QS_ALLINPUT);
        }
    }
    unsafe {
        let _ = DestroyWindow(hwnd);
        for handle in [ready, release, lock, parent] {
            let _ = CloseHandle(handle);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uncovers_an_exposed_desktop_only_on_release_or_after_locking() {
        assert_eq!(next(false, false, false, false, true), Next::Stay);
        assert_eq!(next(false, false, false, false, false), Next::Stay);
        assert_eq!(next(true, false, false, false, true), Next::Leave);
        assert_eq!(next(false, true, false, false, true), Next::Lock);
        assert_eq!(next(false, false, true, false, true), Next::Lock);
        // Locking a session nobody can see would only retry for ever.
        assert_eq!(next(false, true, false, false, false), Next::Leave);
        assert_eq!(next(false, false, true, false, false), Next::Leave);
        assert_eq!(next(false, false, false, true, false), Next::Leave);
    }
}
