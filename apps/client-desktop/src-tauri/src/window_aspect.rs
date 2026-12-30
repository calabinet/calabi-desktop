//! Keeps the remote workspace window at the shape of the remote picture while it is windowed, so
//! resizing it scales the picture and never leaves bars beside it. The remote desktop's size is
//! chosen from this computer's screen (displayFit.ts), not from the window.

use tauri::WebviewWindow;

/// Locks the window to `aspect` (width, height of the picture), or frees it with `None`.
pub fn apply(window: &WebviewWindow, aspect: Option<(u32, u32)>) {
    let aspect = aspect.filter(|&(w, h)| w > 0 && h > 0);
    let target = window.clone();
    let _ = window.run_on_main_thread(move || platform::apply(&target, aspect));
    if let Some((w, h)) = aspect {
        fit_now(window, w, h);
    }
}

/// Brings a window that is already open to the shape: same width, unless that is too tall for the screen.
fn fit_now(window: &WebviewWindow, width: u32, height: u32) {
    if window.is_fullscreen().unwrap_or(false)
        || window.is_maximized().unwrap_or(false)
        || window.is_minimized().unwrap_or(false)
    {
        return;
    }
    let Ok(size) = window.inner_size() else { return };
    let tallest = window
        .current_monitor()
        .ok()
        .flatten()
        .map(|monitor| f64::from(monitor.work_area().size.height) * 0.94);
    let ratio = f64::from(width) / f64::from(height);
    let mut w = f64::from(size.width);
    let mut h = w / ratio;
    if let Some(tallest) = tallest.filter(|&tallest| h > tallest) {
        h = tallest;
        w = h * ratio;
    }
    if (w - f64::from(size.width)).abs() < 2.0 && (h - f64::from(size.height)).abs() < 2.0 {
        return;
    }
    let _ = window.set_size(tauri::PhysicalSize::new(w.round() as u32, h.round() as u32));
}

#[cfg(windows)]
mod platform {
    use std::sync::Mutex;
    use tauri::WebviewWindow;
    use windows_sys::Win32::{
        Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
        UI::{
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::{
                GetClientRect, GetWindowRect, WMSZ_BOTTOM, WMSZ_TOP, WMSZ_TOPLEFT, WMSZ_TOPRIGHT,
                WM_SIZING,
            },
        },
    };

    const SUBCLASS: usize = 0x43_41_52; // "CAR"
    static SHAPE: Mutex<Option<(u32, u32)>> = Mutex::new(None);

    pub fn apply(window: &WebviewWindow, aspect: Option<(u32, u32)>) {
        let Ok(hwnd) = window.hwnd() else { return };
        let hwnd = hwnd.0 as HWND;
        *SHAPE.lock().unwrap() = aspect;
        unsafe {
            if aspect.is_some() {
                SetWindowSubclass(hwnd, Some(sizing), SUBCLASS, 0);
            } else {
                RemoveWindowSubclass(hwnd, Some(sizing), SUBCLASS);
            }
        }
    }

    unsafe extern "system" fn sizing(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _id: usize,
        _data: usize,
    ) -> LRESULT {
        let shape = *SHAPE.lock().unwrap();
        if let (WM_SIZING, Some((aw, ah))) = (message, shape) {
            let mut outer: RECT = std::mem::zeroed();
            let mut inner: RECT = std::mem::zeroed();
            if lparam != 0
                && GetWindowRect(hwnd, &mut outer) != 0
                && GetClientRect(hwnd, &mut inner) != 0
            {
                let frame = (
                    (outer.right - outer.left) - inner.right,
                    (outer.bottom - outer.top) - inner.bottom,
                );
                super::constrain(&mut *(lparam as *mut RECT), wparam as u32, frame, (aw, ah), [
                    WMSZ_TOP, WMSZ_BOTTOM, WMSZ_TOPLEFT, WMSZ_TOPRIGHT,
                ]);
                DefSubclassProc(hwnd, message, wparam, lparam);
                return 1;
            }
        }
        DefSubclassProc(hwnd, message, wparam, lparam)
    }
}

/// Adjusts the rectangle Windows proposes while an edge is dragged. `edges` are the WMSZ values for
/// top, bottom, top-left and top-right.
#[cfg(windows)]
fn constrain(
    rect: &mut windows_sys::Win32::Foundation::RECT,
    edge: u32,
    frame: (i32, i32),
    aspect: (u32, u32),
    edges: [u32; 4],
) {
    let [top, bottom, top_left, top_right] = edges;
    let ratio = f64::from(aspect.0) / f64::from(aspect.1);
    if edge == top || edge == bottom {
        // The height is being dragged: the width follows.
        let height = (rect.bottom - rect.top - frame.1).max(1);
        rect.right = rect.left + (f64::from(height) * ratio).round() as i32 + frame.0;
    } else {
        // A side or a corner: the height follows the width.
        let width = (rect.right - rect.left - frame.0).max(1);
        let outer = (f64::from(width) / ratio).round() as i32 + frame.1;
        if edge == top_left || edge == top_right {
            rect.top = rect.bottom - outer;
        } else {
            rect.bottom = rect.top + outer;
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use tauri::WebviewWindow;

    extern "C" {
        fn calabi_macos_set_aspect(ns_window: *mut std::ffi::c_void, width: f64, height: f64);
    }

    pub fn apply(window: &WebviewWindow, aspect: Option<(u32, u32)>) {
        let Ok(ns) = window.ns_window() else { return };
        let (w, h) = aspect.unwrap_or((0, 0));
        unsafe { calabi_macos_set_aspect(ns, f64::from(w), f64::from(h)) };
    }
}

#[cfg(all(test, windows))]
mod tests {
    use windows_sys::Win32::Foundation::RECT;

    #[test]
    fn a_dragged_window_keeps_the_picture_shape() {
        let edges = [3, 6, 4, 5];
        // Right edge: 1600 wide inside a 16x39 frame gives 900 high.
        let mut r = RECT { left: 0, top: 0, right: 1616, bottom: 500 };
        super::constrain(&mut r, 2, (16, 39), (16, 9), edges);
        assert_eq!((r.right, r.bottom), (1616, 939));
        // Bottom edge: the width follows the height.
        let mut r = RECT { left: 0, top: 0, right: 500, bottom: 939 };
        super::constrain(&mut r, 6, (16, 39), (16, 9), edges);
        assert_eq!((r.right, r.bottom), (1616, 939));
        // Top-left corner: the bottom stays where it is.
        let mut r = RECT { left: 0, top: 100, right: 1616, bottom: 1200 };
        super::constrain(&mut r, 4, (16, 39), (16, 9), edges);
        assert_eq!((r.top, r.bottom), (261, 1200));
    }
}
