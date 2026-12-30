//! A laptop's own panel behind a closed lid. Windows can go on listing it while it is switched off,
//! and it then refuses gamma ramps. Nobody can see it, so it must neither end a privacy session nor
//! keep an external screen from being lit again.

use std::ffi::c_void;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows::core::GUID;
use windows::Win32::Devices::Display::*;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Power::{
    PowerSettingRegisterNotification, DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, POWERBROADCAST_SETTING,
};
use windows::Win32::UI::WindowsAndMessaging::DEVICE_NOTIFY_CALLBACK;

const GUID_LIDSWITCH_STATE_CHANGE: GUID = GUID::from_u128(0xba3e0f4d_b817_4094_a2d1_d56379e6a0f3);
const UNKNOWN: u8 = 0;
const CLOSED: u8 = 1;
const OPEN: u8 = 2;
static STATE: AtomicU8 = AtomicU8::new(UNKNOWN);

unsafe extern "system" fn changed(_: *const c_void, _: u32, setting: *const c_void) -> u32 {
    if let Some(s) = unsafe { setting.cast::<POWERBROADCAST_SETTING>().as_ref() } {
        if s.PowerSetting == GUID_LIDSWITCH_STATE_CHANGE && s.DataLength >= 1 {
            STATE.store(if s.Data[0] == 0 { CLOSED } else { OPEN }, Ordering::Release);
        }
    }
    0
}

/// False when unknown: every screen counts then.
pub fn closed() -> bool {
    static REGISTERED: OnceLock<()> = OnceLock::new();
    REGISTERED.get_or_init(|| {
        // Kept for the life of the process, as the registration is.
        let subscribe = Box::leak(Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
            Callback: Some(changed),
            Context: std::ptr::null_mut(),
        }));
        let mut handle = std::ptr::null_mut();
        let rc = unsafe {
            PowerSettingRegisterNotification(
                &GUID_LIDSWITCH_STATE_CHANGE,
                DEVICE_NOTIFY_CALLBACK,
                HANDLE((subscribe as *mut DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS).cast()),
                &mut handle,
            )
        };
        // Windows says how the lid is right after registering.
        let asked = Instant::now();
        while rc.0 == 0
            && STATE.load(Ordering::Acquire) == UNKNOWN
            && asked.elapsed() < Duration::from_millis(300)
        {
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    STATE.load(Ordering::Acquire) == CLOSED
}

fn built_in(technology: DISPLAYCONFIG_VIDEO_OUTPUT_TECHNOLOGY) -> bool {
    [
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EMBEDDED,
    ]
    .contains(&technology)
}

/// Screens shown on built-in panels alone. One mirrored to an external monitor can still be seen.
fn unseen(outputs: Vec<(Vec<u16>, bool)>) -> Vec<Vec<u16>> {
    let mut names: Vec<_> = outputs.iter().filter(|(_, inside)| *inside).map(|(n, _)| n.clone()).collect();
    names.retain(|n| outputs.iter().all(|(other, inside)| other != n || *inside));
    names.dedup();
    names
}

/// The screens behind the closed lid, by GDI name; none while it is open.
pub fn hidden_screens() -> Vec<Vec<u16>> {
    if !closed() {
        return Vec::new();
    }
    let Ok(now) = crate::vdd::SavedTopology::query(QDC_ONLY_ACTIVE_PATHS) else {
        return Vec::new();
    };
    unseen(
        now.paths()
            .iter()
            .filter_map(|p| {
                Some((crate::vdd::source_gdi_name(p)?, built_in(p.targetInfo.outputTechnology)))
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_panel_nobody_can_see_is_hidden() {
        let n = |c: u16| vec![c, 0];
        assert_eq!(unseen(vec![(n(1), true), (n(2), false)]), [n(1)]);
        // Mirrored to an external monitor.
        assert!(unseen(vec![(n(1), true), (n(1), false)]).is_empty());
        assert!(built_in(DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL));
        assert!(!built_in(DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI));
    }

    #[test]
    fn asking_for_the_lid_is_safe_on_any_computer() {
        let _ = hidden_screens();
    }
}
