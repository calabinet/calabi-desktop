//! SendInput injection (ScanCode / ExtendedKey / UTF-16 Unicode / VirtualDesk mouse / scroll)
//! + dedicated low-level physical input blocker (WH_KEYBOARD_LL / WH_MOUSE_LL, magic 0xCA1AB101).

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::thread::{self, JoinHandle};

use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, OpenInputDesktop, SetThreadDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS,
    HDESK,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, GetSystemMetrics, PeekMessageW,
    PostThreadMessageW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, HHOOK,
    KBDLLHOOKSTRUCT, MSG, MSLLHOOKSTRUCT, PM_NOREMOVE, SM_CXSCREEN, SM_CYSCREEN, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_QUIT,
};

use crate::logic::{
    hid_usage_to_scancode, map_display_norm_to_virtual_desktop, InputEvent, PressedKeys,
};
use crate::protocol::DisplayInfo;

pub const CALABI_INJECT_MAGIC: usize = 0xCA1A_B101;

static HOOKS_READY: AtomicBool = AtomicBool::new(false);
static BLOCK_PHYSICAL: AtomicBool = AtomicBool::new(false);
static PHYS_MODS: AtomicU8 = AtomicU8::new(0);
static EMERGENCY_EXIT_REQUESTED: AtomicBool = AtomicBool::new(false);

const MOD_LCTRL: u8 = 1 << 0;
const MOD_RCTRL: u8 = 1 << 1;
const MOD_LALT: u8 = 1 << 2;
const MOD_RALT: u8 = 1 << 3;
const MOD_LSHIFT: u8 = 1 << 4;
const MOD_RSHIFT: u8 = 1 << 5;

const WM_KEYDOWN_U32: u32 = 0x0100;
const WM_KEYUP_U32: u32 = 0x0101;
const WM_SYSKEYDOWN_U32: u32 = 0x0104;
const WM_SYSKEYUP_U32: u32 = 0x0105;

/// Pure state transition for the local physical emergency exit combo: Ctrl+Alt+Shift+Esc.
/// Runs in O(1) without heap allocation so WH_KEYBOARD_LL stays sub-microsecond.
pub fn update_emergency_hotkey_state(mods: u8, vk: u32, down: bool) -> (u8, bool) {
    let bit = match vk {
        0x11 => MOD_LCTRL | MOD_RCTRL,   // VK_CONTROL
        0xA2 => MOD_LCTRL,               // VK_LCONTROL
        0xA3 => MOD_RCTRL,               // VK_RCONTROL
        0x12 => MOD_LALT | MOD_RALT,     // VK_MENU
        0xA4 => MOD_LALT,                // VK_LMENU
        0xA5 => MOD_RALT,                // VK_RMENU
        0x10 => MOD_LSHIFT | MOD_RSHIFT, // VK_SHIFT
        0xA0 => MOD_LSHIFT,              // VK_LSHIFT
        0xA1 => MOD_RSHIFT,              // VK_RSHIFT
        _ => 0,
    };
    let next = if bit != 0 {
        if down {
            mods | bit
        } else {
            mods & !bit
        }
    } else {
        mods
    };
    let has_ctrl = (next & (MOD_LCTRL | MOD_RCTRL)) != 0;
    let has_alt = (next & (MOD_LALT | MOD_RALT)) != 0;
    let has_shift = (next & (MOD_LSHIFT | MOD_RSHIFT)) != 0;
    let triggered = down && vk == 0x1B && has_ctrl && has_alt && has_shift; // VK_ESCAPE
    (next, triggered)
}

unsafe extern "system" fn kb_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && BLOCK_PHYSICAL.load(Ordering::Relaxed) {
        let info = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        if info.dwExtraInfo != CALABI_INJECT_MAGIC {
            let msg = wparam.0 as u32;
            let is_down = msg == WM_KEYDOWN_U32 || msg == WM_SYSKEYDOWN_U32;
            let is_up = msg == WM_KEYUP_U32 || msg == WM_SYSKEYUP_U32;
            if (is_down || is_up) && info.flags.0 & 0x10 == 0 {
                let prev = PHYS_MODS.load(Ordering::Relaxed);
                let (next, triggered) = update_emergency_hotkey_state(prev, info.vkCode, is_down);
                if next != prev {
                    PHYS_MODS.store(next, Ordering::Relaxed);
                }
                if triggered {
                    EMERGENCY_EXIT_REQUESTED.store(true, Ordering::SeqCst);
                }
            }
            return LRESULT(1);
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

unsafe extern "system" fn mouse_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && BLOCK_PHYSICAL.load(Ordering::Relaxed) {
        let info = &*(lparam.0 as *const MSLLHOOKSTRUCT);
        if info.dwExtraInfo != CALABI_INJECT_MAGIC {
            return LRESULT(1);
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

/// Manages the dedicated ultra-lightweight hook thread for blocking physical keyboard/mouse input.
pub struct PhysicalInputBlocker {
    tid: AtomicU32,
    handle: Option<JoinHandle<()>>,
}

fn valid_hook_thread(tid: u32) -> bool {
    tid != 0 && tid != u32::MAX
}

impl PhysicalInputBlocker {
    pub fn new() -> Self {
        Self {
            tid: AtomicU32::new(0),
            handle: None,
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        if !enabled {
            PHYS_MODS.store(0, Ordering::SeqCst);
        }
        BLOCK_PHYSICAL.store(enabled, Ordering::SeqCst);
        if enabled && self.handle.is_none() {
            self.start_thread();
        } else if !enabled {
            self.stop_thread();
        }
    }

    pub fn ready(&self) -> bool {
        HOOKS_READY.load(Ordering::Acquire)
    }

    /// Returns true once if the local physical user pressed the emergency privacy exit combo
    /// (Ctrl+Alt+Shift+Esc) while input blocking was active.
    pub fn take_emergency_exit(&self) -> bool {
        EMERGENCY_EXIT_REQUESTED.swap(false, Ordering::SeqCst)
    }

    /// Reinstall hooks on the newly active desktop (e.g. Default <-> Winlogon switch).
    pub fn reattach_desktop(&mut self) {
        if BLOCK_PHYSICAL.load(Ordering::SeqCst) {
            self.stop_thread();
            self.start_thread();
        }
    }

    fn start_thread(&mut self) {
        let tid_slot = std::sync::Arc::new(AtomicU32::new(0));
        let tid_clone = std::sync::Arc::clone(&tid_slot);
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
                    return;
                }
                hdesk = Some(hd);
            }
            if hdesk.is_none() {
                return;
            }
            let tid = unsafe { GetCurrentThreadId() };

            let hmod: Option<HINSTANCE> =
                unsafe { GetModuleHandleW(None).ok().map(HINSTANCE::from) };
            let kb: Option<HHOOK> =
                unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(kb_hook), hmod, 0).ok() };
            let ms: Option<HHOOK> =
                unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), hmod, 0).ok() };

            let mut msg = MSG::default();
            // Publish a target only after its message queue exists. A startup timeout
            // marks the slot cancelled so a late thread cannot strand input hooks.
            unsafe {
                let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
            }
            HOOKS_READY.store(kb.is_some() && ms.is_some(), Ordering::Release);
            let started = tid_clone
                .compare_exchange(0, tid, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok();
            unsafe {
                while started
                    && kb.is_some()
                    && ms.is_some()
                    && GetMessageW(&mut msg, None, 0, 0).0 > 0
                {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                HOOKS_READY.store(false, Ordering::Release);
                if let Some(k) = kb {
                    let _ = UnhookWindowsHookEx(k);
                }
                if let Some(m) = ms {
                    let _ = UnhookWindowsHookEx(m);
                }
                if let Some(hd) = hdesk {
                    let _ = CloseDesktop(hd);
                }
            }
        });
        // Wait briefly for thread ID
        for _ in 0..50 {
            let t = tid_slot.load(Ordering::SeqCst);
            if t != 0 || h.is_finished() {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(2));
        }
        self.tid
            .store(tid_slot.swap(u32::MAX, Ordering::SeqCst), Ordering::SeqCst);
        self.handle = Some(h);
    }

    fn stop_thread(&mut self) {
        let tid = self.tid.swap(0, Ordering::SeqCst);
        if valid_hook_thread(tid) {
            unsafe {
                let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for PhysicalInputBlocker {
    fn drop(&mut self) {
        BLOCK_PHYSICAL.store(false, Ordering::SeqCst);
        PHYS_MODS.store(0, Ordering::SeqCst);
        EMERGENCY_EXIT_REQUESTED.store(false, Ordering::SeqCst);
        self.stop_thread();
    }
}

fn scancode_input(scancode: u16, extended: bool, down: bool) -> INPUT {
    let mut flags = KEYEVENTF_SCANCODE;
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: Default::default(),
                wScan: scancode,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: CALABI_INJECT_MAGIC,
            },
        },
    }
}

pub fn send_harmless_wake_nudge() {
    let inputs = [
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 1,
                    dy: 0,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE,
                    time: 0,
                    dwExtraInfo: CALABI_INJECT_MAGIC,
                },
            },
        },
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: -1,
                    dy: 0,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE,
                    time: 0,
                    dwExtraInfo: CALABI_INJECT_MAGIC,
                },
            },
        },
    ];
    unsafe {
        let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

pub struct InputInjector {
    pressed: PressedKeys,
    pressed_buttons: u8,
    displays: Vec<DisplayInfo>,
    active_display: u32,
}

impl InputInjector {
    pub fn new() -> Self {
        Self {
            pressed: PressedKeys::default(),
            pressed_buttons: 0,
            displays: Vec::new(),
            active_display: 1,
        }
    }

    pub fn set_displays(&mut self, displays: Vec<DisplayInfo>, active_display: u32) {
        self.displays = displays;
        self.active_display = active_display;
    }

    /// Maps pointer coordinates strictly against the currently active captured display.
    /// Returns None if the input carries a stale display_id that does not match active_display
    /// or if no active display is attached (prevents cross-monitor mis-clicks during switches).
    fn map_pointer(&self, display_id: u32, x_norm: u16, y_norm: u16) -> Option<(i32, i32)> {
        if self.active_display == 0 {
            return None;
        }
        if display_id != 0 && display_id != self.active_display {
            return None;
        }
        let d = self
            .displays
            .iter()
            .find(|d| d.id == self.active_display)?;
        let vdesk = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )
        };
        Some(map_display_norm_to_virtual_desktop(
            x_norm,
            y_norm,
            (d.x, d.y, d.w, d.h),
            vdesk,
        ))
    }

    pub fn dispatch(&mut self, ev: InputEvent) {
        match ev {
            InputEvent::Move {
                display_id,
                x_norm,
                y_norm,
            } => {
                let Some((dx, dy)) = self.map_pointer(display_id, x_norm, y_norm) else {
                    return;
                };
                let inp = [INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx,
                            dy,
                            mouseData: 0,
                            dwFlags: MOUSEEVENTF_MOVE
                                | MOUSEEVENTF_ABSOLUTE
                                | MOUSEEVENTF_VIRTUALDESK,
                            time: 0,
                            dwExtraInfo: CALABI_INJECT_MAGIC,
                        },
                    },
                }];
                unsafe {
                    let _ = SendInput(&inp, std::mem::size_of::<INPUT>() as i32);
                }
            }
            InputEvent::Button {
                display_id,
                x_norm,
                y_norm,
                button,
                down,
                ..
            } => {
                let Some((dx, dy)) = self.map_pointer(display_id, x_norm, y_norm) else {
                    return;
                };
                let (btn_flag, mdata) = match (button, down) {
                    (0, true) => (MOUSEEVENTF_LEFTDOWN, 0),
                    (0, false) => (MOUSEEVENTF_LEFTUP, 0),
                    (1, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
                    (1, false) => (MOUSEEVENTF_RIGHTUP, 0),
                    (2, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
                    (2, false) => (MOUSEEVENTF_MIDDLEUP, 0),
                    (3, true) => (MOUSEEVENTF_XDOWN, 1),
                    (3, false) => (MOUSEEVENTF_XUP, 1),
                    (4, true) => (MOUSEEVENTF_XDOWN, 2),
                    (4, false) => (MOUSEEVENTF_XUP, 2),
                    _ => return,
                };
                if button <= 4 {
                    if down {
                        self.pressed_buttons |= 1 << button;
                    } else {
                        self.pressed_buttons &= !(1 << button);
                    }
                }
                let inp = [INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx,
                            dy,
                            mouseData: mdata,
                            dwFlags: MOUSEEVENTF_MOVE
                                | MOUSEEVENTF_ABSOLUTE
                                | MOUSEEVENTF_VIRTUALDESK
                                | btn_flag,
                            time: 0,
                            dwExtraInfo: CALABI_INJECT_MAGIC,
                        },
                    },
                }];
                unsafe {
                    let _ = SendInput(&inp, std::mem::size_of::<INPUT>() as i32);
                }
            }
            InputEvent::Scroll { dx, dy, .. } => {
                let mut batch = Vec::new();
                if dy != 0 {
                    batch.push(INPUT {
                        r#type: INPUT_MOUSE,
                        Anonymous: INPUT_0 {
                            mi: MOUSEINPUT {
                                dx: 0,
                                dy: 0,
                                mouseData: dy as u32,
                                dwFlags: MOUSEEVENTF_WHEEL,
                                time: 0,
                                dwExtraInfo: CALABI_INJECT_MAGIC,
                            },
                        },
                    });
                }
                if dx != 0 {
                    batch.push(INPUT {
                        r#type: INPUT_MOUSE,
                        Anonymous: INPUT_0 {
                            mi: MOUSEINPUT {
                                dx: 0,
                                dy: 0,
                                mouseData: dx as u32,
                                dwFlags: MOUSEEVENTF_HWHEEL,
                                time: 0,
                                dwExtraInfo: CALABI_INJECT_MAGIC,
                            },
                        },
                    });
                }
                if !batch.is_empty() {
                    unsafe {
                        let _ = SendInput(&batch, std::mem::size_of::<INPUT>() as i32);
                    }
                }
            }
            InputEvent::Text(text) => {
                let mut batch = Vec::new();
                for u in text.encode_utf16() {
                    batch.push(INPUT {
                        r#type: INPUT_KEYBOARD,
                        Anonymous: INPUT_0 {
                            ki: KEYBDINPUT {
                                wVk: Default::default(),
                                wScan: u,
                                dwFlags: KEYEVENTF_UNICODE,
                                time: 0,
                                dwExtraInfo: CALABI_INJECT_MAGIC,
                            },
                        },
                    });
                    batch.push(INPUT {
                        r#type: INPUT_KEYBOARD,
                        Anonymous: INPUT_0 {
                            ki: KEYBDINPUT {
                                wVk: Default::default(),
                                wScan: u,
                                dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                                time: 0,
                                dwExtraInfo: CALABI_INJECT_MAGIC,
                            },
                        },
                    });
                }
                if !batch.is_empty() {
                    unsafe {
                        let _ = SendInput(&batch, std::mem::size_of::<INPUT>() as i32);
                    }
                }
            }
            InputEvent::KeyHID { usage, down, .. } => {
                if let Some((sc, ext)) = hid_usage_to_scancode(usage) {
                    self.pressed.record(sc, ext, down);
                    let inp = [scancode_input(sc, ext, down)];
                    unsafe {
                        let _ = SendInput(&inp, std::mem::size_of::<INPUT>() as i32);
                    }
                }
            }
        }
    }

    pub fn dispatch_system_action(&mut self, action: &str) {
        match action {
            "win_key" => {
                let inp = [
                    scancode_input(0x5B, true, true),
                    scancode_input(0x5B, true, false),
                ];
                unsafe {
                    let _ = SendInput(&inp, std::mem::size_of::<INPUT>() as i32);
                }
            }
            "task_manager" => {
                // Ctrl + Shift + Esc
                let inp = [
                    scancode_input(0x1D, false, true),
                    scancode_input(0x2A, false, true),
                    scancode_input(0x01, false, true),
                    scancode_input(0x01, false, false),
                    scancode_input(0x2A, false, false),
                    scancode_input(0x1D, false, false),
                ];
                unsafe {
                    let _ = SendInput(&inp, std::mem::size_of::<INPUT>() as i32);
                }
            }
            "lock" => {
                lock_workstation_now();
            }
            _ => {}
        }
    }

    /// A left click at a point in screen pixels, for the lock screen's password box.
    /// The middle of the primary screen, which is the one being viewed.
    pub fn click_screen_center(&mut self) {
        let (w, h) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
        self.click_screen_point(w / 2, h / 2);
    }

    pub fn click_screen_point(&mut self, x: i32, y: i32) {
        let (vx, vy, vw, vh) = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )
        };
        if vw <= 1 || vh <= 1 {
            return;
        }
        let dx = ((x - vx) as i64 * 65535 / (vw - 1) as i64) as i32;
        let dy = ((y - vy) as i64 * 65535 / (vh - 1) as i64) as i32;
        let at = |flag| INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK | flag,
                    time: 0,
                    dwExtraInfo: CALABI_INJECT_MAGIC,
                },
            },
        };
        unsafe {
            let _ = SendInput(
                &[at(MOUSEEVENTF_LEFTDOWN), at(MOUSEEVENTF_LEFTUP)],
                std::mem::size_of::<INPUT>() as i32,
            );
        }
    }

    /// Types a lock-screen unlock password via KEYEVENTF_UNICODE followed by Enter.
    /// Caller MUST verify the active input desktop is `winlogon` immediately before calling.
    pub fn inject_unlock_password(&mut self, password: &str) {
        self.release_all_pressed();
        let mut batch = Vec::with_capacity(password.len() * 2 + 2);
        for u in password.encode_utf16() {
            batch.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: Default::default(),
                        wScan: u,
                        dwFlags: KEYEVENTF_UNICODE,
                        time: 0,
                        dwExtraInfo: CALABI_INJECT_MAGIC,
                    },
                },
            });
            batch.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: Default::default(),
                        wScan: u,
                        dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                        time: 0,
                        dwExtraInfo: CALABI_INJECT_MAGIC,
                    },
                },
            });
        }
        // Enter (scancode 0x1C)
        batch.push(scancode_input(0x1C, false, true));
        batch.push(scancode_input(0x1C, false, false));
        unsafe {
            let _ = SendInput(&batch, std::mem::size_of::<INPUT>() as i32);
        }
    }

    pub fn release_all_pressed(&mut self) {
        let held = self.pressed.take_all();
        let mut batch: Vec<INPUT> = held
            .into_iter()
            .map(|(sc, ext)| scancode_input(sc, ext, false))
            .collect();
        let btns = self.pressed_buttons;
        self.pressed_buttons = 0;
        for b in 0..=4u8 {
            if btns & (1 << b) != 0 {
                let (flag, mdata) = match b {
                    0 => (MOUSEEVENTF_LEFTUP, 0),
                    1 => (MOUSEEVENTF_RIGHTUP, 0),
                    2 => (MOUSEEVENTF_MIDDLEUP, 0),
                    3 => (MOUSEEVENTF_XUP, 1),
                    4 => (MOUSEEVENTF_XUP, 2),
                    _ => continue,
                };
                batch.push(INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx: 0,
                            dy: 0,
                            mouseData: mdata,
                            dwFlags: flag,
                            time: 0,
                            dwExtraInfo: CALABI_INJECT_MAGIC,
                        },
                    },
                });
            }
        }
        if !batch.is_empty() {
            unsafe {
                let _ = SendInput(&batch, std::mem::size_of::<INPUT>() as i32);
            }
        }
    }
}

impl Drop for InputInjector {
    fn drop(&mut self) {
        self.release_all_pressed();
    }
}

pub fn lock_workstation_now() {
    use windows::Win32::System::Shutdown::LockWorkStation;
    let _ = unsafe { LockWorkStation() };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_shutdown_rejects_unpublished_and_cancelled_ids() {
        assert!(!valid_hook_thread(0));
        assert!(!valid_hook_thread(u32::MAX));
        assert!(valid_hook_thread(123));
    }

    #[test]
    fn emergency_exit_hotkey_requires_ctrl_alt_shift_esc() {
        let mut mods = 0u8;
        let mut triggered;
        // Esc alone does not trigger
        (mods, triggered) = update_emergency_hotkey_state(mods, 0x1B, true);
        assert!(!triggered);
        // Ctrl + Alt + Esc (missing Shift) does not trigger
        (mods, triggered) = update_emergency_hotkey_state(mods, 0xA2, true); // LCtrl
        assert!(!triggered);
        (mods, triggered) = update_emergency_hotkey_state(mods, 0xA4, true); // LAlt
        assert!(!triggered);
        (mods, triggered) = update_emergency_hotkey_state(mods, 0x1B, true); // Esc
        assert!(!triggered);
        // Add Shift + Esc -> triggers!
        (mods, triggered) = update_emergency_hotkey_state(mods, 0xA0, true); // LShift
        assert!(!triggered);
        (mods, triggered) = update_emergency_hotkey_state(mods, 0x1B, true); // Esc down
        assert!(triggered);
        // Key up of Esc does not re-trigger
        (mods, triggered) = update_emergency_hotkey_state(mods, 0x1B, false);
        assert!(!triggered);
        // Release Shift -> Esc no longer triggers
        (mods, triggered) = update_emergency_hotkey_state(mods, 0xA0, false);
        assert!(!triggered);
        (_, triggered) = update_emergency_hotkey_state(mods, 0x1B, true);
        assert!(!triggered);
    }

    #[test]
    fn map_pointer_rejects_mismatched_display_id() {
        let mut inj = InputInjector::new();
        inj.set_displays(
            vec![
                DisplayInfo { id: 1, w: 1920, h: 1080, scale: 1.0, main: true, x: 0, y: 0, rotation: 0 },
                DisplayInfo { id: 2, w: 1920, h: 1080, scale: 1.0, main: false, x: 1920, y: 0, rotation: 0 },
            ],
            1,
        );
        assert!(inj.map_pointer(2, 1000, 1000).is_none(), "stale display_id 2 must be dropped while active is 1");
        assert!(inj.map_pointer(1, 1000, 1000).is_some(), "matching active display_id 1 must map");
        inj.set_displays(vec![], 0);
        assert!(inj.map_pointer(1, 1000, 1000).is_none(), "no active display must drop pointer input");
    }
}
