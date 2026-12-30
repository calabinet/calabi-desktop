//! While the physical screens stay connected but blacked out, apps still reopen
//! where they were last closed, possibly on one of them, where nobody can see
//! them. This brings such windows back to the primary (virtual) monitor.

use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromRect, MonitorFromWindow, HMONITOR, MONITORINFO,
    MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::WindowsAndMessaging::*;

const PRIMARY: u32 = 1; // MONITORINFOF_PRIMARY
/// Desktop and taskbars belong to their monitor.
const SHELL: [&str; 4] = ["Progman", "WorkerW", "Shell_TrayWnd", "Shell_SecondaryTrayWnd"];

/// Moves `window` from `from` into `to`, keeping its offset where it fits.
fn fit(window: RECT, from: RECT, to: RECT) -> RECT {
    let width = (window.right - window.left).min(to.right - to.left);
    let height = (window.bottom - window.top).min(to.bottom - to.top);
    let left = (to.left + window.left - from.left).clamp(to.left, to.right - width);
    let top = (to.top + window.top - from.top).clamp(to.top, to.bottom - height);
    RECT { left, top, right: left + width, bottom: top + height }
}

fn info(monitor: HMONITOR) -> Option<MONITORINFO> {
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool().then_some(info)
}

/// An application window, as opposed to the shell, a popup or our own cover.
unsafe fn movable(hwnd: HWND) -> bool {
    if !IsWindowVisible(hwnd).as_bool() {
        return false;
    }
    let mut pid = 0;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    let style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
    if pid == GetCurrentProcessId() || style & (WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0) != 0 {
        return false;
    }
    let mut cloaked = 0u32;
    let _ = DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&mut cloaked as *mut u32).cast(), 4);
    let mut class = [0u16; 64];
    let length = GetClassNameW(hwnd, &mut class).max(0) as usize;
    cloaked == 0 && !SHELL.contains(&String::from_utf16_lossy(&class[..length]).as_str())
}

unsafe extern "system" fn visit(hwnd: HWND, primary: LPARAM) -> BOOL {
    let home = *(primary.0 as *const MONITORINFO);
    if !movable(hwnd) {
        return true.into();
    }
    let mut placement = WINDOWPLACEMENT {
        length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    if GetWindowPlacement(hwnd, &mut placement).is_err() {
        return true.into();
    }
    // A minimized window will reappear where its restored rectangle is.
    let minimized = IsIconic(hwnd).as_bool();
    let mut rect = placement.rcNormalPosition;
    let monitor = if minimized {
        MonitorFromRect(&rect, MONITOR_DEFAULTTONEAREST)
    } else {
        if GetWindowRect(hwnd, &mut rect).is_err() {
            return true.into();
        }
        MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST)
    };
    let Some(current) = info(monitor) else {
        return true.into();
    };
    if current.dwFlags & PRIMARY != 0 || rect.right - rect.left < 50 || rect.bottom - rect.top < 50 {
        return true.into();
    }
    // Asynchronous throughout: a hung application must not stall the session.
    if minimized {
        placement.rcNormalPosition = fit(rect, current.rcWork, home.rcWork);
        placement.flags |= WPF_ASYNCWINDOWPLACEMENT;
        placement.showCmd = SW_SHOWMINNOACTIVE.0 as u32;
        let _ = SetWindowPlacement(hwnd, &placement);
        return true.into();
    }
    let maximized = IsZoomed(hwnd).as_bool();
    if maximized {
        let _ = ShowWindowAsync(hwnd, SW_RESTORE);
        rect = placement.rcNormalPosition;
    }
    let to = fit(rect, current.rcWork, home.rcWork);
    let _ = SetWindowPos(
        hwnd,
        None,
        to.left,
        to.top,
        to.right - to.left,
        to.bottom - to.top,
        SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
    );
    if maximized {
        let _ = ShowWindowAsync(hwnd, SW_MAXIMIZE);
    }
    true.into()
}

/// Call on a thread attached to the user's desktop, with the virtual monitor primary.
pub fn gather() {
    let origin = RECT { left: 0, top: 0, right: 1, bottom: 1 };
    let Some(home) = info(unsafe { MonitorFromRect(&origin, MONITOR_DEFAULTTONEAREST) }) else {
        return;
    };
    unsafe {
        let _ = EnumWindows(Some(visit), LPARAM(&home as *const MONITORINFO as isize));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, width: i32, height: i32) -> RECT {
        RECT { left, top, right: left + width, bottom: top + height }
    }

    #[test]
    fn windows_keep_their_offset_and_stay_inside_the_primary_monitor() {
        let (from, to) = (rect(1440, 0, 1280, 720), rect(0, 0, 1440, 860));
        assert_eq!(fit(rect(1500, 50, 800, 500), from, to), rect(60, 50, 800, 500));
        assert_eq!(fit(rect(2600, 600, 800, 500), from, to), rect(640, 360, 800, 500));
        assert_eq!(fit(rect(1000, -50, 3000, 2000), from, to), rect(0, 0, 1440, 860));
    }

    /// Lab: needs a second monitor. Moves a Notepad there and expects it back.
    #[test]
    #[ignore]
    fn brings_a_window_back_from_the_other_monitor() {
        use windows::core::w;
        let mut screens = crate::gamma::physical_screens();
        screens.retain(|s| (s.rect.0, s.rect.1) != (0, 0));
        let other = screens.first().expect("a second monitor").rect;
        let mut child = std::process::Command::new("notepad.exe").spawn().expect("notepad");
        std::thread::sleep(std::time::Duration::from_secs(2));
        unsafe {
            let hwnd = FindWindowW(w!("Notepad"), None).expect("notepad window");
            SetWindowPos(hwnd, None, other.0 + 40, other.1 + 40, 600, 400, SWP_NOZORDER)
                .expect("move away");
            gather();
            std::thread::sleep(std::time::Duration::from_millis(500));
            let mut at = RECT::default();
            GetWindowRect(hwnd, &mut at).expect("rect");
            let _ = child.kill();
            assert!(at.left < other.0, "still at {},{}", at.left, at.top);
        }
    }
}
