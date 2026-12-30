//! Calabi Virtual Display Driver (UMDF 2.0 / IddCx 1.4) client and display topology manager.
//!
//! Talks directly to `CalabiVirtualDisplay` via SetupAPI + `DeviceIoControl` using the ABI
//! frozen in `tools/win-virtual-display/include/calabi_vdd_ioctl.h`:
//! - Detects whether the driver is installed and ready (`ready.virtual`).
//! - Hot-plugs / resizes / unplugs an on-demand virtual display (headless & arbitrary/portrait modes).
//! - Implements Level-1 physical-display-off privacy (`privacy: "idd_off"`) via `QueryDisplayConfig` /
//!   `SetDisplayConfig`, with disk-persisted topology recovery (`remote-display-restore.json`) and
//!   automatic fallback to Level-2 `WDA_EXCLUDEFROMCAPTURE` overlay if unavailable.

use std::ffi::c_void;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::capture::FrameSource;
use crate::logic::stable_display_id;
use std::io::Write;
use windows::core::{GUID, PCWSTR};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
    SetupDiGetDeviceInterfaceDetailW, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT,
    SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W,
};
use windows::Win32::Devices::Display::*;
use windows::Win32::Graphics::Gdi::{
    ChangeDisplaySettingsExW, EnumDisplaySettingsW, CDS_TYPE, DEVMODEW, DISP_CHANGE_SUCCESSFUL,
    DM_DISPLAYFREQUENCY, DM_PELSHEIGHT, DM_PELSWIDTH, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_MODE,
};

const DISPLAYCONFIG_PATH_ACTIVE: u32 = 0x0000_0001;
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, OpenInputDesktop, SetThreadDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS,
};

/// Attaches the calling thread to the currently active input desktop (Default / Winlogon)
/// so `QueryDisplayConfig` and `SetDisplayConfig` do not fail with `ERROR_ACCESS_DENIED (5)`
/// when the session is on the Winlogon lock screen or transitioning between desktops.
pub fn attach_input_desktop() {
    unsafe {
        if let Ok(desk) = OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(0),
            false,
            DESKTOP_ACCESS_FLAGS(0x01FF), // GENERIC_ALL / DESKTOP_ALL
        ) {
            let _ = SetThreadDesktop(desk);
            let _ = CloseDesktop(desk);
        }
    }
}

/// `{C41AB101-7D2E-4F90-8A55-9B3C4E12D001}` — matches `GUID_DEVINTERFACE_CALABI_VDD`.
const GUID_DEVINTERFACE_CALABI_VDD: GUID = GUID::from_values(
    0xc41ab101,
    0x7d2e,
    0x4f90,
    [0x8a, 0x55, 0x9b, 0x3c, 0x4e, 0x12, 0xd0, 0x01],
);

pub const CALABI_VDD_ABI_VERSION: u32 = 1;
pub const CALABI_VDD_MIN_WIDTH: u32 = 320;
pub const CALABI_VDD_MAX_WIDTH: u32 = 4096;
pub const CALABI_VDD_MIN_HEIGHT: u32 = 320;
pub const CALABI_VDD_MAX_HEIGHT: u32 = 4096;
pub const CALABI_VDD_MAX_PIXELS: u64 = 32_000_000;

/// `CTL_CODE(FILE_DEVICE_UNKNOWN (0x22), func, METHOD_BUFFERED (0), FILE_ANY_ACCESS (0))`
const fn ctl_code(func: u32) -> u32 {
    (0x0000_0022u32 << 16) | (func << 2)
}

pub const IOCTL_CALABI_VDD_GET_STATUS: u32 = ctl_code(0x800);
pub const IOCTL_CALABI_VDD_PLUG_IN: u32 = ctl_code(0x801);
const IOCTL_CALABI_VDD_UPDATE_MODES: u32 = ctl_code(0x803);
pub const IOCTL_CALABI_VDD_UNPLUG: u32 = ctl_code(0x802);

#[repr(C, packed)]
#[derive(Debug, Clone, Copy, Default)]
pub struct CalabiVddMode {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub flags: u32,
}

#[repr(C, packed)]
#[derive(Debug, Clone, Copy, Default)]
pub struct CalabiVddStatus {
    pub abi_version: u32,
    pub adapter_ready: u32,
    pub plugged: u32,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub frames_processed: u64,
}

/// Normalizes and clamps a requested virtual display mode to even dimensions within VDD bounds.
pub fn normalize_vdd_mode(width: u32, height: u32, refresh_hz: u32) -> Option<(u32, u32, u32)> {
    let w = (width.clamp(CALABI_VDD_MIN_WIDTH, CALABI_VDD_MAX_WIDTH)) & !1;
    let h = (height.clamp(CALABI_VDD_MIN_HEIGHT, CALABI_VDD_MAX_HEIGHT)) & !1;
    if (w as u64) * (h as u64) > CALABI_VDD_MAX_PIXELS {
        return None;
    }
    let hz = match refresh_hz {
        30 | 60 | 120 => refresh_hz,
        _ => 60,
    };
    Some((w, h, hz))
}

fn find_vdd_device_path() -> Option<Vec<u16>> {
    unsafe {
        let info = SetupDiGetClassDevsW(
            Some(&GUID_DEVINTERFACE_CALABI_VDD),
            PCWSTR::null(),
            None,
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        )
        .ok()?;
        let mut iface = SP_DEVICE_INTERFACE_DATA {
            cbSize: std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
            ..Default::default()
        };
        let mut result = None;
        if SetupDiEnumDeviceInterfaces(info, None, &GUID_DEVINTERFACE_CALABI_VDD, 0, &mut iface)
            .is_ok()
        {
            let mut needed: u32 = 0;
            let _ =
                SetupDiGetDeviceInterfaceDetailW(info, &iface, None, 0, Some(&mut needed), None);
            if needed as usize > std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() {
                let mut buf = vec![0u8; needed as usize];
                let detail = buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
                (*detail).cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
                if SetupDiGetDeviceInterfaceDetailW(info, &iface, Some(detail), needed, None, None)
                    .is_ok()
                {
                    let str_ptr = std::ptr::addr_of!((*detail).DevicePath) as *const u16;
                    let max_u16 = (needed as usize - 4) / 2;
                    let slice = std::slice::from_raw_parts(str_ptr, max_u16);
                    let len = slice.iter().position(|&c| c == 0).unwrap_or(max_u16);
                    let mut path = Vec::with_capacity(len + 1);
                    path.extend_from_slice(&slice[..len]);
                    path.push(0);
                    result = Some(path);
                }
            }
        }
        let _ = SetupDiDestroyDeviceInfoList(info);
        result
    }
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

#[derive(Clone)]
pub struct VddClient {
    device_path: Vec<u16>,
}

impl VddClient {
    /// Probes the local machine for an active, ready CalabiVirtualDisplay adapter.
    pub fn probe() -> Option<Self> {
        let device_path = find_vdd_device_path()?;
        let client = Self { device_path };
        let st = client.status().ok()?;
        let abi = { st.abi_version };
        let ready = { st.adapter_ready };
        if abi == CALABI_VDD_ABI_VERSION && ready == 1 {
            Some(client)
        } else {
            None
        }
    }

    fn open(&self) -> Result<OwnedHandle, String> {
        unsafe {
            let h = CreateFileW(
                PCWSTR(self.device_path.as_ptr()),
                (FILE_GENERIC_READ | FILE_GENERIC_WRITE).0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
            .map_err(|e| format!("open CalabiVirtualDisplay: {e}"))?;
            Ok(OwnedHandle(h))
        }
    }

    pub fn status(&self) -> Result<CalabiVddStatus, String> {
        let h = self.open()?;
        let mut out = CalabiVddStatus::default();
        let mut returned: u32 = 0;
        unsafe {
            DeviceIoControl(
                h.0,
                IOCTL_CALABI_VDD_GET_STATUS,
                None,
                0,
                Some(&mut out as *mut CalabiVddStatus as *mut c_void),
                std::mem::size_of::<CalabiVddStatus>() as u32,
                Some(&mut returned),
                None,
            )
            .map_err(|e| format!("IOCTL_CALABI_VDD_GET_STATUS: {e}"))?;
        }
        if returned as usize != size_of::<CalabiVddStatus>() {
            return Err("truncated driver status".into());
        }
        Ok(out)
    }

    fn set_mode(
        &self,
        ioctl: u32,
        width: u32,
        height: u32,
        refresh_hz: u32,
    ) -> Result<(u32, u32, u32), String> {
        let (w, h, hz) = normalize_vdd_mode(width, height, refresh_hz)
            .ok_or_else(|| format!("invalid virtual display mode {width}x{height}@{refresh_hz}"))?;
        let handle = self.open()?;
        let req = CalabiVddMode {
            width: w,
            height: h,
            refresh_hz: hz,
            flags: 0,
        };
        let mut returned: u32 = 0;
        unsafe {
            DeviceIoControl(
                handle.0,
                ioctl,
                Some(&req as *const CalabiVddMode as *const c_void),
                std::mem::size_of::<CalabiVddMode>() as u32,
                None,
                0,
                Some(&mut returned),
                None,
            )
            .map_err(|e| format!("VDD mode ioctl {ioctl:#x} ({w}x{h}@{hz}): {e}"))?;
        }
        Ok((w, h, hz))
    }

    pub fn unplug(&self) -> Result<(), String> {
        let handle = self.open()?;
        let mut returned: u32 = 0;
        unsafe {
            DeviceIoControl(
                handle.0,
                IOCTL_CALABI_VDD_UNPLUG,
                None,
                0,
                None,
                0,
                Some(&mut returned),
                None,
            )
            .map_err(|e| format!("IOCTL_CALABI_VDD_UNPLUG: {e}"))?;
        }
        Ok(())
    }
}

// Query directly into zero-initialized, aligned storage. Copying typed structs
// back to bytes would expose uninitialized union tails/padding. These two Win32
// records contain only integers and unions, no pointers or process handles.
type PathRecord = [u64; 9];
type ModeRecord = [u64; 8];
const _: () = {
    assert!(size_of::<PathRecord>() == size_of::<DISPLAYCONFIG_PATH_INFO>());
    assert!(size_of::<ModeRecord>() == size_of::<DISPLAYCONFIG_MODE_INFO>());
};

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct SavedTopology {
    version: u32,
    privacy: bool,
    paths: Vec<PathRecord>,
    modes: Vec<ModeRecord>,
}

impl SavedTopology {
    pub(crate) fn query(flags: QUERY_DISPLAY_CONFIG_FLAGS) -> Result<Self, String> {
        for _ in 0..4 {
            let (mut np, mut nm) = (0, 0);
            let rc = unsafe { GetDisplayConfigBufferSizes(flags, &mut np, &mut nm) };
            if rc.0 != 0 {
                return Err(format!("display sizes: {rc:?}"));
            }
            let mut paths = vec![[0; 9]; np as usize];
            let mut modes = vec![[0; 8]; nm as usize];
            let rc = unsafe {
                QueryDisplayConfig(
                    flags,
                    &mut np,
                    paths.as_mut_ptr().cast(),
                    &mut nm,
                    modes.as_mut_ptr().cast(),
                    None,
                )
            };
            if rc.0 == 122 {
                continue;
            }
            if rc.0 != 0 {
                return Err(format!("query topology: {rc:?}"));
            }
            paths.truncate(np as usize);
            modes.truncate(nm as usize);
            return Ok(Self {
                version: 1,
                privacy: false,
                paths,
                modes,
            });
        }
        Err("display topology unstable".into())
    }
    pub(crate) fn paths(&self) -> &[DISPLAYCONFIG_PATH_INFO] {
        unsafe { std::slice::from_raw_parts(self.paths.as_ptr().cast(), self.paths.len()) }
    }
    fn modes(&self) -> &[DISPLAYCONFIG_MODE_INFO] {
        unsafe { std::slice::from_raw_parts(self.modes.as_ptr().cast(), self.modes.len()) }
    }
    pub(crate) fn source(&self, p: &DISPLAYCONFIG_PATH_INFO) -> Option<DISPLAYCONFIG_SOURCE_MODE> {
        let s = p.sourceInfo;
        let m = self
            .modes()
            .get(unsafe { s.Anonymous.modeInfoIdx } as usize)?;
        (m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
            && m.id == s.id
            && m.adapterId == s.adapterId)
            .then(|| unsafe { m.Anonymous.sourceMode })
    }
    /// Adapter ids are new at every boot: a snapshot naming one that is gone can no longer
    /// be applied, and the boot has already put the displays back.
    pub(crate) fn names_missing_adapter(&self, current: &SavedTopology) -> bool {
        let present: Vec<_> = current
            .paths()
            .iter()
            .flat_map(|p| [p.sourceInfo.adapterId, p.targetInfo.adapterId])
            .collect();
        !present.is_empty()
            && self.paths().iter().any(|p| {
                !present.contains(&p.sourceInfo.adapterId) || !present.contains(&p.targetInfo.adapterId)
            })
    }
    pub(crate) fn valid(&self) -> bool {
        self.version == 1
            && (!self.paths.is_empty() || self.modes.is_empty())
            && self.paths().iter().all(|p| {
                let t = p.targetInfo;
                p.flags & DISPLAYCONFIG_PATH_ACTIVE != 0
                    && self.source(p).is_some()
                    && self
                        .modes()
                        .get(unsafe { t.Anonymous.modeInfoIdx } as usize)
                        .is_some_and(|m| {
                            m.id == t.id
                                && m.adapterId == t.adapterId
                                && m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_TARGET
                        })
            })
    }
    pub(crate) fn same_refresh(&self, other: &Self) -> bool {
        self.paths().iter().all(|p| {
            other.paths().iter().any(|q| {
                p.targetInfo.adapterId == q.targetInfo.adapterId
                    && p.targetInfo.id == q.targetInfo.id
                    && p.targetInfo.refreshRate == q.targetInfo.refreshRate
            })
        })
    }
    pub(crate) fn matches(&self, other: &Self) -> bool {
        self.paths.len() == other.paths.len()
            && self.paths().iter().all(|p| {
                other.paths().iter().any(|q| {
                    p.targetInfo.adapterId == q.targetInfo.adapterId
                        && p.targetInfo.id == q.targetInfo.id
                        && p.targetInfo.rotation == q.targetInfo.rotation
                        && p.sourceInfo.id == q.sourceInfo.id
                        && p.sourceInfo.adapterId == q.sourceInfo.adapterId
                        && self.source(p) == other.source(q)
                })
            })
    }
    fn persist(&self, path: &std::path::Path) -> Result<(), String> {
        if !self.valid() {
            return Err("incomplete topology".into());
        }
        let data = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        let save = || -> std::io::Result<()> {
            std::fs::create_dir_all(path.parent().unwrap())?;
            let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)?;
            let result = (|| {
                file.write_all(&data)?;
                file.sync_all()?;
                drop(file);
                // Atomic create without replacing a previous session's journal.
                std::fs::hard_link(&tmp, path)
            })();
            let _ = std::fs::remove_file(tmp);
            result
        };
        save().map_err(|e| format!("save display topology: {e}"))
    }
    fn restore(&self) -> Result<(), String> {
        if !self.valid() {
            return Err("invalid display recovery journal".into());
        }
        attach_input_desktop();
        if self.paths.is_empty() || self.matches(&Self::query(QDC_ONLY_ACTIVE_PATHS)?) {
            return Ok(());
        }
        self.apply()
    }
    pub(crate) fn apply(&self) -> Result<(), String> {
        let rc = unsafe {
            SetDisplayConfig(
                Some(self.paths()),
                Some(self.modes()),
                SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG,
            )
        };
        if rc != 0 {
            return Err(format!("restore topology: {rc}"));
        }
        wait_for("restore_match", || {
            self.matches(&Self::query(QDC_ONLY_ACTIVE_PATHS).ok()?)
                .then_some(())
        })
    }
}

pub(crate) fn wait_for<T>(phase: &str, mut check: impl FnMut() -> Option<T>) -> Result<T, String> {
    let deadline = Instant::now() + Duration::from_millis(4500);
    loop {
        if let Some(result) = check() {
            return Ok(result);
        }
        if Instant::now() >= deadline {
            return Err(format!("display transition timed out ({phase})"));
        }
        std::thread::sleep(Duration::from_millis(60));
    }
}

fn restore_marker_path() -> PathBuf {
    let base = std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    base.join("Calabi").join("remote-display-restore.json")
}

fn adapter_device_path_lower(adapter_id: windows::Win32::Foundation::LUID) -> Option<String> {
    #[repr(C)]
    struct AdapterNameReq {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
        adapter_device_path: [u16; 128],
    }
    let mut req = AdapterNameReq {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME,
            size: std::mem::size_of::<AdapterNameReq>() as u32,
            adapterId: adapter_id,
            id: 0,
        },
        adapter_device_path: [0u16; 128],
    };
    let rc = unsafe { DisplayConfigGetDeviceInfo(&mut req.header) };
    if rc != 0 {
        return None;
    }
    let len = req
        .adapter_device_path
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(req.adapter_device_path.len());
    Some(String::from_utf16_lossy(&req.adapter_device_path[..len]).to_ascii_lowercase())
}

fn same_instance(a: &str, b: &str) -> bool {
    // Both symbolic links identify the same devnode but have different
    // interface class GUIDs. Compare the entire bus/device/instance portion.
    match (a.rsplit_once("#{"), b.rsplit_once("#{")) {
        (Some((x, _)), Some((y, _))) => !x.is_empty() && x.eq_ignore_ascii_case(y),
        _ => false,
    }
}

impl VddClient {
    fn owns(&self, path: &DISPLAYCONFIG_PATH_INFO) -> bool {
        let t = path.targetInfo;
        t.outputTechnology == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_WIRED
            && adapter_device_path_lower(t.adapterId).is_some_and(|name| {
                same_instance(&name, &String::from_utf16_lossy(&self.device_path))
            })
    }
}

pub(crate) fn source_gdi_name(p: &DISPLAYCONFIG_PATH_INFO) -> Option<Vec<u16>> {
    let mut req = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
    req.header = source_header(
        p,
        DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
        size_of_val(&req),
    );
    if unsafe { DisplayConfigGetDeviceInfo(&mut req.header) } != 0 {
        return None;
    }
    let n = req.viewGdiDeviceName.iter().position(|&c| c == 0)?;
    if n == 0 {
        return None;
    }
    let mut out = req.viewGdiDeviceName[..n].to_vec();
    out.push(0);
    Some(out)
}

pub(crate) fn display_id(p: &DISPLAYCONFIG_PATH_INFO) -> Option<u32> {
    let name = source_gdi_name(p)?;
    let trimmed = &name[..name.len().saturating_sub(1)];
    (!trimmed.is_empty()).then(|| stable_display_id(&String::from_utf16_lossy(trimmed)))
}

fn enumerate_gdi_modes(gdi_name: &[u16]) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    for idx in 0..256u32 {
        let mut dm = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        let ok = unsafe {
            EnumDisplaySettingsW(
                PCWSTR(gdi_name.as_ptr()),
                ENUM_DISPLAY_SETTINGS_MODE(idx),
                &mut dm,
            )
            .as_bool()
        };
        if !ok {
            break;
        }
        if dm.dmBitsPerPel == 32 && dm.dmPelsWidth >= CALABI_VDD_MIN_WIDTH && dm.dmPelsHeight >= CALABI_VDD_MIN_HEIGHT {
            let pair = (dm.dmPelsWidth, dm.dmPelsHeight);
            if !out.contains(&pair) {
                out.push(pair);
            }
        }
    }
    out
}

fn pick_best_supported_mode(
    requested_w: u32,
    requested_h: u32,
    available: &[(u32, u32)],
) -> Option<(u32, u32)> {
    if available.is_empty() {
        return None;
    }
    if available.contains(&(requested_w, requested_h)) {
        return Some((requested_w, requested_h));
    }
    let req_landscape = requested_w >= requested_h;
    let req_ratio = requested_w as f64 / requested_h.max(1) as f64;
    let score_fit = |&(w, h): &(u32, u32)| {
        let same_orient = (w >= h) == req_landscape;
        let area = (w as u64) * (h as u64);
        let ratio_diff = ((w as f64 / h.max(1) as f64) - req_ratio).abs();
        (same_orient, area, -((ratio_diff * 1000.0) as i64))
    };
    if let Some(&best_fit) = available
        .iter()
        .filter(|&&(w, h)| w <= requested_w && h <= requested_h)
        .max_by_key(|m| score_fit(m))
    {
        return Some(best_fit);
    }
    let req_area = (requested_w as i64) * (requested_h as i64);
    available
        .iter()
        .copied()
        .min_by_key(|&(w, h)| {
            let same_orient = (w >= h) == req_landscape;
            let area_diff = ((w as i64) * (h as i64) - req_area).abs();
            (!same_orient, area_diff)
        })
}

pub(crate) fn resize_active_gdi(gdi_name: &[u16], w: u32, h: u32, hz: u32) -> Result<(), String> {
    let try_apply = |with_hz: bool| -> Result<(), String> {
        let mut dm = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            dmFields: if with_hz && hz > 0 {
                DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY
            } else {
                DM_PELSWIDTH | DM_PELSHEIGHT
            },
            dmPelsWidth: w,
            dmPelsHeight: h,
            dmDisplayFrequency: if with_hz { hz } else { 0 },
            ..Default::default()
        };
        let rc = unsafe {
            ChangeDisplaySettingsExW(
                PCWSTR(gdi_name.as_ptr()),
                Some(&mut dm),
                None,
                CDS_TYPE(0),
                None,
            )
        };
        if rc == DISP_CHANGE_SUCCESSFUL {
            Ok(())
        } else {
            Err(format!("ChangeDisplaySettingsExW({w}x{h}): {rc:?}"))
        }
    };
    try_apply(true).or_else(|_| try_apply(false))
}
pub(crate) fn current_refresh(gdi_name: &[u16]) -> u32 {
    let mut dm = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    let ok = unsafe {
        EnumDisplaySettingsW(PCWSTR(gdi_name.as_ptr()), ENUM_CURRENT_SETTINGS, &mut dm)
    };
    // Windows reserves 0 and 1 for the hardware default.
    if ok.as_bool() && dm.dmDisplayFrequency > 1 { dm.dmDisplayFrequency } else { 0 }
}

fn source_header(
    p: &DISPLAYCONFIG_PATH_INFO,
    kind: DISPLAYCONFIG_DEVICE_INFO_TYPE,
    size: usize,
) -> DISPLAYCONFIG_DEVICE_INFO_HEADER {
    DISPLAYCONFIG_DEVICE_INFO_HEADER {
        r#type: kind,
        size: size as u32,
        adapterId: p.sourceInfo.adapterId,
        id: p.sourceInfo.id,
    }
}

// The per-source DPI packets are private Windows extensions. Probe first,
// never write a guessed index, and report unsupported scaling to the peer.
const DPI_STEPS: [u32; 12] = [100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];

fn dpi_offset(percent: u32, min: i32, max: i32) -> Option<i32> {
    let index = DPI_STEPS.iter().position(|&x| x == percent)? as i32;
    let rel = min.checked_add(index)?;
    (min <= 0 && max >= 0 && rel <= max).then_some(rel)
}
pub(crate) fn query_scale(p: &DISPLAYCONFIG_PATH_INFO) -> Result<(i32, i32, i32), String> {
    #[repr(C)]
    struct Get {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
        min: i32,
        current: i32,
        max: i32,
    }
    let mut get = Get {
        header: source_header(p, DISPLAYCONFIG_DEVICE_INFO_TYPE(-3), size_of::<Get>()),
        min: 0,
        current: 0,
        max: 0,
    };
    if unsafe { DisplayConfigGetDeviceInfo(&mut get.header) } != 0 {
        return Err("DPI query unsupported".into());
    }
    Ok((get.min, get.current, get.max))
}

pub(crate) fn scale_percent((min, current, max): (i32, i32, i32)) -> Option<u32> {
    if min > 0 || max < 0 || current < min || current > max {
        return None;
    }
    DPI_STEPS.get(current.checked_sub(min)? as usize).copied()
}

/// Every scale this display can be set to at its present resolution.
pub(crate) fn scale_steps((min, _, max): (i32, i32, i32)) -> Vec<u32> {
    if min > 0 || max < 0 {
        return Vec::new();
    }
    DPI_STEPS.iter().copied().take((max - min) as usize + 1).collect()
}

pub(crate) fn set_scale(p: &DISPLAYCONFIG_PATH_INFO, percent: u32) -> Result<(), String> {
    let (min, _, max) = query_scale(p)?;
    set_scale_step(p, dpi_offset(percent, min, max).ok_or("unsupported DPI step")?)
}

/// `value` is relative to the scale Windows recommends for the display.
pub(crate) fn set_scale_step(p: &DISPLAYCONFIG_PATH_INFO, value: i32) -> Result<(), String> {
    #[repr(C)]
    struct Set {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
        value: i32,
    }
    let (min, current, max) = query_scale(p)?;
    if value < min || value > max {
        return Err("unsupported DPI step".into());
    }
    if value == current {
        return Ok(());
    }
    let set = Set {
        header: source_header(p, DISPLAYCONFIG_DEVICE_INFO_TYPE(-4), size_of::<Set>()),
        value,
    };
    if unsafe { DisplayConfigSetDeviceInfo(&set.header) } != 0 {
        return Err("DPI change rejected".into());
    }
    Ok(())
}

fn single_private_path(
    paths: &[DISPLAYCONFIG_PATH_INFO],
    owns: impl Fn(&DISPLAYCONFIG_PATH_INFO) -> bool,
) -> bool {
    matches!(paths,[p] if p.flags & DISPLAYCONFIG_PATH_ACTIVE !=0 && p.targetInfo.targetAvailable.as_bool() && owns(p))
}

fn same_source(a: &DISPLAYCONFIG_PATH_INFO, b: &DISPLAYCONFIG_PATH_INFO) -> bool {
    a.sourceInfo.adapterId == b.sourceInfo.adapterId && a.sourceInfo.id == b.sourceInfo.id
}

/// Whether any active output is in HDR, where gamma ramps have no effect.
pub fn hdr_active() -> Result<bool, String> {
    let topology = SavedTopology::query(QDC_ONLY_ACTIVE_PATHS)?;
    Ok(topology.paths().iter().any(|p| {
        let mut info = DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO::default();
        info.header = DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
            size: size_of::<DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO>() as u32,
            adapterId: p.targetInfo.adapterId,
            id: p.targetInfo.id,
        };
        // Outputs that cannot answer cannot be in HDR.
        unsafe {
            DisplayConfigGetDeviceInfo(&mut info.header) == 0
                && info.Anonymous.value & 0b10 != 0
        }
    }))
}

/// `primary` puts the virtual monitor at the origin with the others to its right,
/// so the taskbar, new windows and the sign-in box appear on it.
fn configure(client: &VddClient, private: bool, primary: bool, w: u32, h: u32) -> Result<(), String> {
    attach_input_desktop();
    let active = SavedTopology::query(QDC_ONLY_ACTIVE_PATHS)?;
    let mut paths = active.paths().to_vec();
    let mut modes = active.modes().to_vec();
    let current = paths.iter().find(|p| client.owns(p)).copied();
    if let Some(p) = current {
        if !private && paths.iter().filter(|q| same_source(q, &p)).count() != 1 {
            return Err("virtual source is cloned to another output".into());
        }
        if (!private || paths.len() == 1)
            && active.source(&p).is_some_and(|m| {
                (m.width, m.height) == (w, h)
                    && (!primary || (m.position.x, m.position.y) == (0, 0))
            })
        {
            return Ok(());
        }
    }
    let mut target = match current {
        Some(p) => p,
        None => wait_for("vdd_arrival", || {
            SavedTopology::query(QDC_ALL_PATHS)
                .ok()?
                .paths()
                .iter()
                .find(|p| {
                    p.targetInfo.targetAvailable.as_bool()
                        && client.owns(p)
                        && (private || !paths.iter().any(|q| same_source(q, p)))
                })
                .copied()
        })?,
    };
    let mut source = active
        .source(&target)
        .filter(|_| current.is_some())
        .unwrap_or_default();
    if private {
        paths.clear();
        modes.clear();
        source.position = Default::default();
    } else if primary {
        source.position = Default::default();
        let others: Vec<_> = paths.iter().filter(|p| !same_source(p, &target)).collect();
        let left = others
            .iter()
            .filter_map(|p| active.source(p))
            .map(|m| m.position.x)
            .min()
            .unwrap_or(0);
        let mut moved = Vec::new();
        for p in others {
            // Cloned outputs share one mode entry; move it once.
            let index = unsafe { p.sourceInfo.Anonymous.modeInfoIdx } as usize;
            if active.source(p).is_some() && !moved.contains(&index) {
                moved.push(index);
                unsafe { modes[index].Anonymous.sourceMode.position.x += w as i32 - left };
            }
        }
    } else if current.is_none() {
        source.position.x = paths
            .iter()
            .filter_map(|p| active.source(p))
            .map(|m| m.position.x + m.width as i32)
            .max()
            .unwrap_or(0);
    }
    source.width = w;
    source.height = h;
    source.pixelFormat = DISPLAYCONFIG_PIXELFORMAT_32BPP;
    let mut mode = DISPLAYCONFIG_MODE_INFO::default();
    mode.infoType = DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE;
    mode.id = target.sourceInfo.id;
    mode.adapterId = target.sourceInfo.adapterId;
    mode.Anonymous.sourceMode = source;
    target.flags = DISPLAYCONFIG_PATH_ACTIVE;
    target.sourceInfo.Anonymous.modeInfoIdx = modes.len() as u32;
    target.targetInfo.Anonymous.modeInfoIdx = u32::MAX;
    target.targetInfo.refreshRate = Default::default();
    target.targetInfo.scanLineOrdering = DISPLAYCONFIG_SCANLINE_ORDERING_UNSPECIFIED;
    target.targetInfo.rotation = DISPLAYCONFIG_ROTATION_IDENTITY;
    modes.push(mode);
    if let Some(slot) = paths.iter_mut().find(|p| same_source(p, &target)) {
        *slot = target
    } else {
        paths.push(target)
    }
    let rc = unsafe {
        SetDisplayConfig(
            Some(&paths),
            Some(&modes),
            SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
        )
    };
    if rc != 0 {
        return Err(format!("apply virtual display: {rc}"));
    }
    Ok(())
}

type Mode = (u32, u32, u32);

#[derive(Default)]
struct DpiCheck {
    asked: u32,
    actual: u32,
    due: Option<Instant>,
    retried: bool,
}

impl DpiCheck {
    fn schedule(&mut self, asked: u32, now: Instant) {
        *self = Self {
            asked,
            due: (asked != 0).then_some(now + Duration::from_millis(500)),
            ..Self::default()
        };
    }

    // A pending Winlogon change must never be advertised as a verified setting.
    fn report(&self) -> (u32, u32) {
        if self.due.is_some() { (0, 0) } else { (self.actual, self.asked) }
    }

    fn ready(&self, now: Instant, locked: bool) -> bool {
        !locked && self.due.is_some_and(|at| now >= at)
    }

    fn observe(&mut self, actual: u32, now: Instant) -> bool {
        self.actual = actual;
        if actual != self.asked && !self.retried {
            self.retried = true;
            self.due = Some(now + Duration::from_millis(750));
            return true;
        }
        self.due = None;
        false
    }
}

fn verify_refresh(hz: u32, mut read: impl FnMut() -> u32, retry: impl FnOnce()) -> (u32, u32) {
    let mut got = read();
    if got.saturating_add(1) < hz {
        if got > 0 {
            retry();
        }
        got = read();
    }
    (got, hz)
}


pub struct VddSession {
    refresh: (u32, u32),
    client: Option<VddClient>,
    mode: Option<Mode>,
    dpi: DpiCheck,
    initial_hz: u32,
    initial_scale: u32,
    headless: bool,
    private: bool,
    /// The session asked for privacy. It outlives a failed isolation, so a later
    /// resize can never turn the virtual monitor into a second extended screen.
    private_required: bool,
    /// Privacy by blacking the physical screens: they stay connected beside the
    /// virtual monitor, which is primary.
    keep_physical: bool,
    /// The size the controller will ask for, if it said.
    preferred: Option<(u32, u32)>,
    display_id: u32,
    journal: Option<SavedTopology>,
    guard: bool,
    /// The physical screens' own resolution and scale; idle while there is a virtual monitor.
    pub physical: crate::physical::PhysicalScreens,
    // Drop the exclusive lease before closing the watchdog pipe.
    _lease: Option<std::fs::File>,
    watchdog: Option<std::process::ChildStdin>,
}

/// Whether the virtual monitor has to be plugged in again to get `wanted`. Never while it is the
/// only display of a privacy session: unplugging it would light the physical screens. `safe` says
/// the physical screens stay connected and black, or there are none.
fn needs_replug(private: bool, safe: bool, listed: &[(u32, u32)], wanted: (u32, u32)) -> bool {
    !private && safe && !listed.is_empty() && !listed.contains(&wanted)
}

fn can_detach(private: bool, headless: bool) -> bool {
    !private && !headless
}

fn recover_journal(
    path: &std::path::Path,
    restore: impl FnOnce(&SavedTopology) -> Result<(), String>,
) -> Result<(), String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let saved: SavedTopology =
        serde_json::from_slice(&bytes).map_err(|e| format!("invalid display journal: {e}"))?;
    if !saved.valid() {
        return Err("invalid display snapshot".into());
    }
    restore(&saved)?;
    std::fs::remove_file(path).map_err(|e| e.to_string())
}

fn acquire_lease(marker: &std::path::Path) -> Result<std::fs::File, String> {
    use std::os::windows::fs::OpenOptionsExt;
    std::fs::create_dir_all(marker.parent().unwrap()).map_err(|e| e.to_string())?;
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .share_mode(0)
        .open(marker.with_extension("lock"))
        .map_err(|e| format!("display recovery busy: {e}"))
}

// The write end is owned only by the agent. EOF also occurs on TerminateProcess,
// where Rust destructors cannot run. A new session races recovery only for the
// exclusive lease, never for ownership of a live monitor.
fn spawn_watchdog() -> Result<std::process::ChildStdin, String> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    let mut child = Command::new(std::env::current_exe().map_err(|e| e.to_string())?)
        .arg("--watch-vdd")
        .creation_flags(0x08000000)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("display watchdog: {e}"))?;
    child.stdin.take().ok_or("missing watchdog pipe".into())
}

pub fn watch_parent() -> Result<(), String> {
    use std::io::Read;
    let _ = std::io::stdin().read(&mut [0]);
    let marker = restore_marker_path();
    if !marker.exists() && !crate::gamma::pending() && !crate::physical::pending() {
        return Ok(());
    }
    let lease = wait_for("watchdog_lease", || acquire_lease(&marker).ok())?;
    if !marker.exists() && crate::gamma::pending() && !crate::gamma::only_absent_left() {
        // No virtual monitor was involved: only the black-out has to be undone.
        crate::privacy::lock_if_exposed();
    }
    let recovered = if marker.exists() {
        recover_pending(&marker, VddClient::probe().as_ref(), true)
    } else {
        Ok(())
    };
    let scales_back = crate::physical::recover();
    // After the lock above, so the desktop is never lit while unlocked.
    crate::gamma::recover();
    drop(lease);
    if !scales_back || crate::gamma::pending() {
        spawn_finish_restore();
    }
    recovered
}

/// A process of its own, which can outlast the session for hours: its command line tells the
/// installer that this one may be stopped to replace the program. The record stays then, and the
/// next session finishes it.
pub fn spawn_finish_restore() {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    let spawned = std::env::current_exe().and_then(|exe| {
        Command::new(exe)
            .arg("--finish-restore")
            .creation_flags(0x08000000)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
    });
    if let Err(e) = spawned {
        crate::log_agent_line(&format!("screens left to the next session: {e}"));
    }
}

/// Puts back what could not be when the session ended: waits for a screen that takes its light
/// back (the lid opens, a monitor is switched on), and for the user's desktop, where the scale is
/// certain. A new session holding the lease has taken this over.
pub fn finish_restore() {
    let marker = restore_marker_path();
    loop {
        std::thread::sleep(Duration::from_secs(1));
        if !crate::gamma::pending() && !crate::physical::pending() {
            return;
        }
        let dark = crate::gamma::dark();
        if !crate::privacy::session_active() || (!dark && !(crate::physical::pending() && crate::gamma::at_desktop())) {
            continue;
        }
        let Ok(_lease) = acquire_lease(&marker) else {
            return;
        };
        let settled = crate::physical::recover();
        // Briefly: a new session waits for the lease meanwhile.
        crate::gamma::recover_within(Duration::ZERO);
        if settled && !crate::gamma::pending() {
            crate::log_agent_line("physical screens put back after the session");
            return;
        }
    }
}

/// `lock` is false only right after the remote user signed in: the journal is the one the logon
/// screen's agent left when its session went away, and locking would undo the sign-in.
fn recover_pending(
    marker: &std::path::Path,
    client: Option<&VddClient>,
    lock: bool,
) -> Result<(), String> {
    attach_input_desktop();
    recover_journal(marker, |saved| {
        if SavedTopology::query(QDC_ALL_PATHS).is_ok_and(|now| saved.names_missing_adapter(&now)) {
            // Left over from before a restart: keeping it would fail every later session.
            crate::log_fatal_error("discarding a display journal from before a restart");
            if let Some(c) = client {
                if c.status()?.plugged != 0 {
                    c.unplug()?;
                }
            }
            return Ok(());
        }
        if saved.privacy && lock {
            crate::privacy::recover_locally();
        }
        let c = client.ok_or("adapter unavailable during display recovery")?;
        restore_around_unplug(
            || saved.restore(),
            || {
                if c.status()?.plugged != 0 {
                    c.unplug()?;
                }
                Ok(())
            },
        )
    })
}

impl VddSession {
    pub fn new(synthetic: bool, lock_on_recovery: bool) -> Result<Self, String> {
        let client = if synthetic { None } else { VddClient::probe() };
        let marker = restore_marker_path();
        let mut scales_back = true;
        // Held without an adapter too: it also decides who undoes a black-out.
        let lease = if !synthetic {
            // An earlier session's screens may be being put back at this moment.
            let lease = wait_for("display_lease", || acquire_lease(&marker).ok())?;
            if client.is_none()
                && lock_on_recovery
                && crate::gamma::pending()
                && !crate::gamma::only_absent_left()
                && !marker.try_exists().map_err(|e| e.to_string())?
            {
                crate::privacy::lock_if_exposed();
            }
            scales_back = crate::physical::recover();
            crate::gamma::recover();
            if marker.try_exists().map_err(|e| e.to_string())? {
                recover_pending(&marker, client.as_ref(), lock_on_recovery)?;
            }
            Some(lease)
        } else {
            None
        };
        // A failed or declined lab install must not silently use an older
        // system adapter. Always finish outstanding privacy recovery first.
        let client = client.filter(|_| {
            std::env::current_exe().is_ok_and(|exe| !exe.with_file_name("vdd-disabled.log").exists())
        });
        let physical =
            crate::physical::PhysicalScreens::new(!synthetic && client.is_none(), !scales_back);
        Ok(Self {
            client,
            physical,
            refresh: (0, 0),
            mode: None,
            dpi: DpiCheck::default(),
            initial_hz: 60,
            initial_scale: 0,
            headless: false,
            private: false,
            private_required: false,
            keep_physical: false,
            preferred: None,
            display_id: 0,
            journal: None,
            guard: false,
            _lease: lease,
            watchdog: None,
        })
    }
    /// Starts the process that locks and lights the physical screens again should this one be
    /// killed while they are black. With a virtual monitor `resize` does it.
    pub fn watch_blackout(&mut self) -> Result<(), String> {
        if self.watchdog.is_none() {
            self.watchdog = Some(spawn_watchdog()?);
        }
        Ok(())
    }
    pub fn arm_privacy(&mut self) {
        self.guard = true;
    }
    pub fn is_available(&self) -> bool {
        self.client.is_some()
    }
    pub fn private(&self) -> bool {
        self.private
    }
    /// The only display to offer the controller while the physical ones are blacked.
    pub fn exclusive_display(&self) -> Option<u32> {
        (self.keep_physical && self.display_id != 0).then_some(self.display_id)
    }
    /// The virtual monitor is still primary.
    pub fn arranged(&self) -> bool {
        attach_input_desktop();
        self.client.as_ref().is_some_and(|c| {
            SavedTopology::query(QDC_ONLY_ACTIVE_PATHS).is_ok_and(|s| {
                s.paths().iter().any(|p| {
                    c.owns(p)
                        && s.source(p)
                            .is_some_and(|m| (m.position.x, m.position.y) == (0, 0))
                })
            })
        })
    }
    /// (read back, asked for), zeros before the first mode change.
    pub fn refresh(&self) -> (u32, u32) {
        self.refresh
    }
    pub fn prefer_size(&mut self, size: Option<(u32, u32)>, hz: u32, scale: u32) {
        self.initial_hz = hz;
        self.initial_scale = scale;
        self.preferred = size;
    }
    pub fn start_beside_physical(&mut self, source: &mut dyn FrameSource) -> Result<(), String> {
        let displays = source.displays();
        let (w, h) = self.preferred.unwrap_or_else(|| {
            displays
                .iter()
                .find(|d| d.main)
                .or(displays.first())
                .map(|d| (d.w, d.h))
                .filter(|&(w, h)| w >= 800 && h >= 600)
                .unwrap_or((1920, 1080))
        });
        self.keep_physical = true;
        let result = retry_within(
            START_ATTEMPTS,
            START_RETRY_BUDGET,
            Duration::from_millis(400),
            || self.resize(source, w, h, self.initial_hz, self.initial_scale),
        );
        if result.is_err() {
            self.keep_physical = false;
            if let Err(e) = self.finish() {
                eprintln!("virtual display release failed: {e}");
            }
            let _ = source.refresh_displays(None);
        }
        result
    }
    pub fn isolated(&self) -> bool {
        attach_input_desktop();
        self.client.as_ref().is_some_and(|c| {
            SavedTopology::query(QDC_ONLY_ACTIVE_PATHS)
                .is_ok_and(|s| single_private_path(s.paths(), |p| c.owns(p)))
        })
    }
    /// Re-enforces single-path private isolation if a desktop switch (e.g. Winlogon -> Default
    /// user login) caused Windows to reload a multi-display profile.
    pub fn reisolate(&self) -> Result<(), String> {
        attach_input_desktop();
        if self.keep_physical {
            let (Some(client), Some((w, h, _))) = (&self.client, self.mode) else {
                return Err("virtual monitor unavailable".into());
            };
            return if self.arranged() {
                Ok(())
            } else {
                configure(client, false, true, w, h)
            };
        }
        if self.isolated() {
            return Ok(());
        }
        if !self.private {
            return Ok(());
        }
        let (Some(client), Some((w, h, _))) = (&self.client, self.mode) else {
            return Err("privacy isolation unavailable".into());
        };
        configure(client, true, false, w, h)
    }
    pub fn debug_topology(&self) -> String {
        let Some(c) = self.client.as_ref() else {
            return "no_client".into();
        };
        match SavedTopology::query(QDC_ONLY_ACTIVE_PATHS) {
            Err(e) => format!("query_err={e}"),
            Ok(s) => {
                let parts: Vec<String> = s
                    .paths()
                    .iter()
                    .map(|p| {
                        let sz = s
                            .source(p)
                            .map(|m| format!("{}x{}", m.width, m.height))
                            .unwrap_or_else(|| "nosrc".into());
                        format!(
                            "tech={} active={} avail={} owns={} size={}",
                            p.targetInfo.outputTechnology.0,
                            (p.flags & DISPLAYCONFIG_PATH_ACTIVE) != 0,
                            p.targetInfo.targetAvailable.as_bool(),
                            c.owns(p),
                            sz
                        )
                    })
                    .collect();
                format!("paths({})=[{}]", parts.len(), parts.join("; "))
            }
        }
    }
    pub fn abort_privacy(&mut self) {
        self.private = false;
        self.guard = false;
        let _ = self.finish();
    }
    pub fn start(&mut self, source: &mut dyn FrameSource, private: bool) -> Result<(), String> {
        let displays = source.displays();
        self.headless = displays.is_empty();
        if !self.headless && !private {
            return Ok(());
        }
        self.private = private;
        self.private_required = private;
        let (w, h) = self.preferred.unwrap_or_else(|| {
            displays
                .iter()
                .find(|d| d.main)
                .or(displays.first())
                .map(|d| (d.w, d.h))
                .filter(|&(w, h)| w >= 800 && h >= 600)
                .unwrap_or((1920, 1080))
        });
        if !private {
            return self.resize(source, w, h, self.initial_hz, self.initial_scale);
        }
        // Right after a console handoff Windows is still loading the user's own
        // display profile and can undo the isolation, so one attempt is not enough.
        retry_within(
            START_ATTEMPTS,
            START_RETRY_BUDGET,
            Duration::from_millis(400),
            || self.resize(source, w, h, self.initial_hz, self.initial_scale),
        )
    }
    pub fn resize(
        &mut self,
        source: &mut dyn FrameSource,
        w: u32,
        h: u32,
        fps: u32,
        scale: u32,
    ) -> Result<(), String> {
        self.private |= self.private_required;
        let was_isolated = self.private && self.mode.is_some() && self.isolated();
        let result = self.apply_mode(source, w, h, fps, scale);
        // Never leave a half-isolated monitor beside the physical screens: take it
        // out again and let the caller keep the overlay. A session that was already
        // isolated keeps its state so the caller can end it and lock.
        if result.is_err() && self.private && !was_isolated && !self.isolated() {
            self.private = false;
            if let Err(e) = self.finish() {
                eprintln!("virtual display release failed: {e}");
            }
            let _ = source.refresh_displays(None);
        }
        result
    }

    fn apply_mode(
        &mut self,
        source: &mut dyn FrameSource,
        w: u32,
        h: u32,
        fps: u32,
        scale: u32,
    ) -> Result<(), String> {
        let started = Instant::now();
        let mut replugged = None;
        let primary = self.keep_physical;
        let client = self.client.as_ref().ok_or("missing virtual adapter")?;
        let wanted = normalize_vdd_mode(w, h, fps).ok_or("invalid virtual mode")?;
        let (w, h, hz) = wanted;
        let (mut target_w, mut target_h) = (w, h);
        if self.mode.is_some() {
            // Query supported modes before calling UPDATE_MODES so we skip driver mode-list
            // churn when the requested size is already exposed, and always pass a supported
            // mode to SetDisplayConfig so Windows CCD never falls back to physical monitors.
            let active_gdi = SavedTopology::query(QDC_ONLY_ACTIVE_PATHS)
                .ok()
                .and_then(|s| {
                    s.paths()
                        .iter()
                        .find(|p| client.owns(p) && p.targetInfo.targetAvailable.as_bool())
                        .and_then(source_gdi_name)
                });
            let mut avail = active_gdi
                .as_deref()
                .map(enumerate_gdi_modes)
                .unwrap_or_default();
            let mut updated_modes = false;
            if self.mode != Some(wanted) && !avail.contains(&(w, h)) {
                let _ = client.set_mode(IOCTL_CALABI_VDD_UPDATE_MODES, w, h, hz)?;
                updated_modes = true;
                if let Some(gdi_name) = active_gdi.as_deref() {
                    for _ in 0..6 {
                        std::thread::sleep(Duration::from_millis(50));
                        avail = enumerate_gdi_modes(gdi_name);
                        if avail.contains(&(w, h)) {
                            break;
                        }
                    }
                }
            }
            // The monitor's own mode list is fixed when it is plugged in, so UPDATE_MODES cannot
            // add a size the driver does not list. Plugging it in again with that size can.
            let replug = needs_replug(self.private, primary || self.headless, &avail, (w, h));
            if replug {
                client.unplug()?;
                wait_for("vdd_replug", || {
                    let gone = client.status().ok()?.plugged == 0
                        && !SavedTopology::query(QDC_ONLY_ACTIVE_PATHS)
                            .ok()?
                            .paths()
                            .iter()
                            .any(|p| client.owns(p));
                    gone.then_some(())
                })?;
                // The restore journal and the watchdog stay: the original layout has not changed.
                let previous = self.mode.take();
                match client.set_mode(IOCTL_CALABI_VDD_PLUG_IN, w, h, hz) {
                    Ok(mode) => self.mode = Some(mode),
                    Err(e) => {
                        // Put the old monitor back, so the session still has its screen.
                        if let Some((pw, ph, phz)) = previous {
                            self.mode = Some(client.set_mode(IOCTL_CALABI_VDD_PLUG_IN, pw, ph, phz)?);
                            configure(client, false, primary, pw, ph)?;
                        }
                        return Err(e);
                    }
                }
                configure(client, false, primary, w, h)?;
                avail = vec![(w, h)];
                replugged = Some(started.elapsed().as_millis());
            }
            if let Some((bw, bh)) = pick_best_supported_mode(w, h, &avail) {
                target_w = bw;
                target_h = bh;
            }
            // If UPDATE_MODES ran, Windows CCD may have re-enabled a physical/console output
            // while re-evaluating the mode list. Re-apply the single-path private topology via
            // SetDisplayConfig using the validated (target_w, target_h) to guarantee isolation.
            if replug {
                // Already arranged at the new size above.
            } else if let Some(gdi_name) = active_gdi.as_deref().filter(|_| !updated_modes) {
                if resize_active_gdi(gdi_name, target_w, target_h, hz).is_err()
                    || (self.private && !self.isolated())
                    || (primary && !self.arranged())
                {
                    configure(client, self.private, primary, target_w, target_h)?;
                }
            } else {
                configure(client, self.private, primary, target_w, target_h)?;
            }
            self.mode = Some((target_w, target_h, hz));
        } else {
            if client.status()?.plugged != 0 {
                return Err("virtual monitor already in use".into());
            }
            let mut orig = SavedTopology::query(QDC_ONLY_ACTIVE_PATHS)?;
            if orig.paths().iter().any(|p| client.owns(p)) {
                return Err("virtual monitor already active".into());
            }
            orig.privacy = self.private || primary;
            if self.watchdog.is_none() {
                self.watchdog = Some(spawn_watchdog()?);
            }
            // A journal kept by a failed restore still describes the original layout.
            if self.journal.is_none() {
                orig.persist(&restore_marker_path())?;
                self.journal = Some(orig);
            }
            self.mode = Some(client.set_mode(IOCTL_CALABI_VDD_PLUG_IN, w, h, hz)?);
            configure(client, self.private, primary, target_w, target_h)?;
        }
        let private = self.private;
        let mut applied = Instant::now();
        let mut reapply = || {
            if applied.elapsed() >= REAPPLY_INTERVAL {
                applied = Instant::now();
                // Failures are retried until the enclosing wait times out.
                let _ = configure(client, private, primary && !private, target_w, target_h);
            }
        };
        let (path, id) = wait_for("ccd_apply", || {
            let s = SavedTopology::query(QDC_ONLY_ACTIVE_PATHS).ok()?;
            if private && s.paths.len() != 1 {
                reapply();
                return None;
            }
            let p = s
                .paths()
                .iter()
                .find(|p| client.owns(p) && p.targetInfo.targetAvailable.as_bool())?;
            if s.paths().iter().filter(|q| same_source(q, p)).count() != 1 {
                return None;
            }
            let m = s.source(p)?;
            if (m.width, m.height) != (target_w, target_h) {
                return None;
            }
            Some((*p, display_id(p)?))
        })?;
        let arranged = started.elapsed().as_millis();
        if scale != 0 {
            // A rejected DPI write must not tear down a working private display.
            if let Err(e) = set_scale(&path, scale) {
                crate::log_agent_line(&format!("initial DPI change: {e}"));
            }
        }
        let mut seen = String::new();
        let captured = wait_for("dxgi_capture", || {
            // Windows may bring the physical screen back after it was detached.
            if private && !self.isolated() {
                reapply();
                seen = "isolation lost".into();
                return None;
            }
            if let Err(e) = source.refresh_displays(Some(id)) {
                seen = format!("refresh: {e}");
                return None;
            }
            let list = source.displays();
            let Some(d) = list.iter().find(|d| d.id == id) else {
                seen = format!("display {id} not listed ({} listed)", list.len());
                return None;
            };
            seen = format!("{}x{}, active {}", d.w, d.h, source.active_display_id());
            // A monitor that was just plugged in again gets the size Windows remembers for it,
            // some moments after ours was applied: apply ours again.
            if (d.w, d.h) != (target_w, target_h) {
                reapply();
            }
            capture_matches(id, target_w, target_h, source.active_display_id(), d, 0).then_some(())
        });
        crate::log_agent_line(&format!(
            "virtual mode {target_w}x{target_h}: replugged={replugged:?}ms arranged={arranged}ms done={}ms capture={captured:?} last=[{seen}] want_id={id}",
            started.elapsed().as_millis()
        ));
        captured?;
        // Setting a mode can succeed at another refresh rate, so read it back and try once more.
        let refresh = if let Some(gdi) = source_gdi_name(&path) {
            verify_refresh(hz, || current_refresh(&gdi), || {
                let _ = resize_active_gdi(&gdi, target_w, target_h, hz);
                std::thread::sleep(Duration::from_millis(200));
                if self.private && !self.isolated() {
                    let _ = configure(client, true, false, target_w, target_h);
                }
            })
        } else {
            (0, hz)
        };
        if self.private && !self.isolated() {
            return Err("privacy isolation lost".into());
        }
        self.display_id = id;
        self.refresh = refresh;
        self.dpi.schedule(scale, Instant::now());
        Ok(())
    }

    pub fn scale_report(&self) -> (u32, u32) {
        self.dpi.report()
    }

    pub fn scaled(&self) -> u32 {
        self.dpi.actual
    }

    pub fn on_unlock(&mut self) {
        self.dpi.schedule(self.dpi.asked, Instant::now());
    }

    // Resolve the live source again after desktop handoff. Never write to a physical
    // display, a cloned source or a stale source ID from before a replug.
    pub fn poll_scale(&mut self, now: Instant, locked: bool) -> bool {
        if !self.dpi.ready(now, locked) {
            return false;
        }
        attach_input_desktop();
        let path = SavedTopology::query(QDC_ONLY_ACTIVE_PATHS).ok().and_then(|s| {
            let client = self.client.as_ref()?;
            let p = s.paths().iter().find(|p| client.owns(p)
                && p.targetInfo.targetAvailable.as_bool()
                && display_id(p) == Some(self.display_id))?;
            (s.paths().iter().filter(|q| same_source(q, p)).count() == 1).then_some(*p)
        });
        let actual = path.as_ref().and_then(|p| query_scale(p).ok())
            .and_then(scale_percent).unwrap_or(0);
        if self.dpi.observe(actual, now) {
            if let Some(p) = path {
                if let Err(e) = set_scale(&p, self.dpi.asked) {
                    crate::log_agent_line(&format!("DPI retry: {e}"));
                }
            }
            return false;
        }
        crate::log_agent_line(&format!("DPI requested {}%, read back {actual}%", self.dpi.asked));
        true
    }

    pub fn off(&mut self, source: &mut dyn FrameSource) -> Result<(), String> {
        self.refresh = (0, 0);
        self.dpi = DpiCheck::default();
        if can_detach(self.private || self.keep_physical, self.headless) && self.mode.is_some() {
            self.finish()?;
            wait_for("vdd_off", || {
                source.refresh_displays(None).ok()?;
                (!source.displays().is_empty()).then_some(())
            })?;
        }
        Ok(())
    }
    fn finish(&mut self) -> Result<(), String> {
        let mut unplugged = false;
        let result = restore_around_unplug(
            || self.journal.as_ref().map_or(Ok(()), SavedTopology::restore),
            || {
                if let (Some(c), Some(_)) = (&self.client, self.mode) {
                    c.unplug()?;
                    unplugged = true;
                }
                Ok(())
            },
        );
        if unplugged {
            self.mode = None;
        }
        result?;
        if self.journal.is_some() {
            std::fs::remove_file(restore_marker_path()).map_err(|e| e.to_string())?;
            self.journal = None;
        }
        Ok(())
    }
}

const START_ATTEMPTS: u32 = 3;
/// No new attempt starts after this, keeping agent start inside the daemon's timeout.
const START_RETRY_BUDGET: Duration = Duration::from_secs(6);
const REAPPLY_INTERVAL: Duration = Duration::from_millis(600);

fn retry_within(
    attempts: u32,
    budget: Duration,
    pause: Duration,
    mut op: impl FnMut() -> Result<(), String>,
) -> Result<(), String> {
    let started = Instant::now();
    let mut tried = 0;
    loop {
        tried += 1;
        match op() {
            Err(e) if tried < attempts && started.elapsed() < budget => {
                eprintln!("virtual display attempt {tried} failed: {e}");
                std::thread::sleep(pause);
            }
            other => return other,
        }
    }
}

/// Restores the saved layout and always removes the virtual monitor, even when the
/// first restore fails. With the monitor gone Windows falls back to the console
/// layout by itself, so a remaining ACCESS_DENIED (5) is not an error.
fn restore_around_unplug(
    mut restore: impl FnMut() -> Result<(), String>,
    unplug: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let first = restore();
    unplug()?;
    if first.is_ok() {
        return Ok(());
    }
    match restore() {
        Err(e) if e != "restore topology: 5" => Err(e),
        _ => Ok(()),
    }
}

fn capture_matches(
    id: u32,
    w: u32,
    h: u32,
    active: u32,
    d: &crate::protocol::DisplayInfo,
    scale: u32,
) -> bool {
    active == id
        && d.id == id
        && (d.w, d.h) == (w, h)
        && (scale == 0 || (d.scale * 100.).round() as u32 == scale)
}

fn guarded_release<T>(armed: bool, confirm: impl FnOnce(), release: impl FnOnce() -> T) -> T {
    if armed {
        confirm()
    }
    release()
}

impl Drop for VddSession {
    fn drop(&mut self) {
        if let Err(e) = guarded_release(self.guard, crate::privacy::recover_locally, || {
            self.physical.restore();
            self.finish()
        }) {
            eprintln!("display recovery failed: {e}");
        }
        // The local screen has its own scale back.
        if self.dpi.asked != 0 || self.physical.scale_touched() {
            crate::shell::restart_search();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_journal_naming_an_adapter_from_an_earlier_boot_is_recognised() {
        let on = |adapter: u32| {
            let mut t = SavedTopology { version: 1, privacy: true, paths: vec![Default::default()], modes: vec![] };
            unsafe {
                let path = &mut *t.paths.as_mut_ptr().cast::<DISPLAYCONFIG_PATH_INFO>();
                path.sourceInfo.adapterId.LowPart = adapter;
                path.targetInfo.adapterId.LowPart = adapter;
            }
            t
        };
        assert!(on(1).names_missing_adapter(&on(2)));
        assert!(!on(2).names_missing_adapter(&on(2)));
        let none = SavedTopology { version: 1, privacy: false, paths: vec![], modes: vec![] };
        assert!(!on(1).names_missing_adapter(&none));
    }

    #[test]
    fn identity_requires_the_complete_driver_instance() {
        let control = r"\\?\ROOT#DISPLAY#0000#{calabi-control}";
        assert!(same_instance(control, r"\\?\root#display#0000#{adapter}"));
        assert!(!same_instance(control, r"\\?\ROOT#DISPLAY#0001#{adapter}"));
        assert!(!same_instance(
            control,
            r"\\?\ROOT#CalabiVirtualDisplay#0000#{other}"
        ));
        assert!(!same_instance(control, ""));
    }

    #[test]
    fn only_a_single_live_owned_path_can_report_idd_off() {
        let mut p = DISPLAYCONFIG_PATH_INFO::default();
        p.flags = DISPLAYCONFIG_PATH_ACTIVE;
        p.targetInfo.targetAvailable = true.into();
        assert!(single_private_path(&[p], |_| true));
        assert!(!single_private_path(&[], |_| true));
        assert!(!single_private_path(&[p, p], |_| true));
        assert!(!single_private_path(&[p], |_| false));
        p.targetInfo.targetAvailable = false.into();
        assert!(!single_private_path(&[p], |_| true));
    }

    #[test]
    fn off_never_removes_headless_or_privacy_output() {
        assert!(!can_detach(false, true));
        assert!(!can_detach(true, false));
        assert!(!can_detach(true, true));
        assert!(can_detach(false, false));
        let req: crate::protocol::VirtualDisplayReq =
            serde_json::from_str(r#"{"off":true,"ending":true}"#).unwrap();
        assert!(req.off && !can_detach(true, false));
    }

    #[test]
    fn wrong_primary_stale_geometry_and_wrong_dpi_are_not_success() {
        let d = crate::protocol::DisplayInfo {
            id: 3,
            w: 540,
            h: 1170,
            scale: 1.25,
            main: false,
            x: 1920,
            y: 0,
            rotation: 0,
        };
        assert!(capture_matches(3, 540, 1170, 3, &d, 125));
        assert!(!capture_matches(3, 540, 1170, 1, &d, 125));
        assert!(!capture_matches(3, 1170, 540, 3, &d, 125));
        assert!(!capture_matches(3, 540, 1170, 3, &d, 150));
        assert_eq!(dpi_offset(125, -2, 1), Some(-1));
        assert_eq!(dpi_offset(200, -2, 1), None);
        assert_eq!(dpi_offset(115, -2, 2), None);
    }

    #[test]
    fn failed_restore_still_removes_the_virtual_monitor() {
        let run = |results: [Result<(), &str>; 2]| {
            let unplugged = std::cell::Cell::new(false);
            let mut results = results.into_iter();
            let out = restore_around_unplug(
                || results.next().unwrap().map_err(String::from),
                || {
                    unplugged.set(true);
                    Ok(())
                },
            );
            assert!(unplugged.get());
            out
        };
        assert!(run([Ok(()), Ok(())]).is_ok());
        assert!(run([Err("restore topology: 87"), Ok(())]).is_ok());
        assert!(run([Err("restore topology: 5"), Err("restore topology: 5")]).is_ok());
        assert!(run([Err("restore topology: 5"), Err("restore topology: 87")]).is_err());
    }

    #[test]
    fn private_start_retries_until_it_holds_or_gives_up() {
        let count = std::cell::Cell::new(0);
        let attempt = |ok_at: u32| {
            count.set(count.get() + 1);
            if count.get() == ok_at {
                Ok(())
            } else {
                Err("timed out".to_string())
            }
        };
        let long = Duration::from_secs(60);
        assert!(retry_within(3, long, Duration::ZERO, || attempt(2)).is_ok());
        assert_eq!(count.replace(0), 2);
        assert!(retry_within(3, long, Duration::ZERO, || attempt(9)).is_err());
        assert_eq!(count.replace(0), 3);
        assert!(retry_within(3, Duration::ZERO, Duration::ZERO, || attempt(2)).is_err());
        assert_eq!(count.get(), 1);
    }

    #[test]
    fn lock_confirmation_precedes_release_even_on_error() {
        let confirmed = std::cell::Cell::new(false);
        let result: Result<(), &str> = guarded_release(
            true,
            || confirmed.set(true),
            || {
                assert!(confirmed.get());
                Err("restore failed")
            },
        );
        assert!(result.is_err());
        guarded_release(false, || panic!("non-private session locked"), || ());
    }

    fn fixture() -> SavedTopology {
        let mut s = SavedTopology {
            version: 1,
            privacy: false,
            paths: vec![[0; 9]; 2],
            modes: vec![[0; 8]; 4],
        };
        for i in 0..2 {
            unsafe {
                let p = &mut *s
                    .paths
                    .as_mut_ptr()
                    .add(i)
                    .cast::<DISPLAYCONFIG_PATH_INFO>();
                p.flags = DISPLAYCONFIG_PATH_ACTIVE;
                p.sourceInfo.id = i as u32;
                p.sourceInfo.Anonymous.modeInfoIdx = i as u32;
                p.targetInfo.id = 10 + i as u32;
                p.targetInfo.Anonymous.modeInfoIdx = 2 + i as u32;
                let src = &mut *s
                    .modes
                    .as_mut_ptr()
                    .add(i)
                    .cast::<DISPLAYCONFIG_MODE_INFO>();
                src.infoType = DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE;
                src.id = p.sourceInfo.id;
                src.Anonymous.sourceMode.width = 1920;
                src.Anonymous.sourceMode.height = 1080;
                src.Anonymous.sourceMode.position.x = -(i as i32) * 1920;
                let dst = &mut *s
                    .modes
                    .as_mut_ptr()
                    .add(i + 2)
                    .cast::<DISPLAYCONFIG_MODE_INFO>();
                dst.infoType = DISPLAYCONFIG_MODE_INFO_TYPE_TARGET;
                dst.id = p.targetInfo.id;
            }
        }
        s
    }

    #[test]
    fn journal_roundtrip_preserves_layout_and_survives_restore_failure() {
        let path =
            std::env::temp_dir().join(format!("calabi-test-layout-{}.json", std::process::id()));
        let orig = fixture();
        orig.persist(&path).unwrap();
        assert!(orig.persist(&path).is_err());
        assert!(recover_journal(&path, |_| Err("apply failed".into())).is_err());
        assert!(path.exists());
        recover_journal(&path, |s| {
            assert_eq!(s.paths, orig.paths);
            assert_eq!(s.modes, orig.modes);
            assert!(s.matches(&orig));
            assert_eq!(s.source(&s.paths()[1]).unwrap().position.x, -1920);
            Ok(())
        })
        .unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn exclusive_lease_prevents_recovery_while_session_is_live() {
        let path =
            std::env::temp_dir().join(format!("calabi-test-lease-{}.json", std::process::id()));
        let lease = acquire_lease(&path).unwrap();
        assert!(acquire_lease(&path).is_err());
        drop(lease);
        drop(acquire_lease(&path).unwrap());
        std::fs::remove_file(path.with_extension("lock")).unwrap();
    }

    #[test]
    fn headless_journal_remembers_privacy_without_physical_paths() {
        let mut s = fixture();
        s.paths.clear();
        s.modes.clear();
        s.privacy = true;
        let saved: SavedTopology =
            serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
        assert!(saved.valid() && saved.privacy && saved.paths.is_empty());
        assert!(saved.restore().is_ok());
    }

    #[test]
    fn clone_and_extended_layouts_are_distinct() {
        let extended = fixture();
        let mut cloned = fixture();
        let p = unsafe {
            &mut *cloned
                .paths
                .as_mut_ptr()
                .add(1)
                .cast::<DISPLAYCONFIG_PATH_INFO>()
        };
        p.sourceInfo.id = 0;
        p.sourceInfo.Anonymous.modeInfoIdx = 0;
        assert!(cloned.valid());
        assert!(!extended.matches(&cloned));
        cloned.paths.swap(0, 1);
        assert!(cloned.matches(&cloned));
    }

    #[test]
    fn invalid_or_partial_snapshot_cannot_restore() {
        let mut s = fixture();
        assert!(s.valid());
        s.modes.pop();
        assert!(!s.valid());
        assert!(serde_json::from_str::<SavedTopology>(r#"{"active_paths":2}"#).is_err());
    }

    #[test]
    fn ioctl_codes_and_abi_sizes_match_c_header() {
        assert_eq!(IOCTL_CALABI_VDD_UPDATE_MODES, 0x0022_200c);
        assert_eq!(IOCTL_CALABI_VDD_GET_STATUS, 0x0022_2000);
        assert_eq!(IOCTL_CALABI_VDD_PLUG_IN, 0x0022_2004);
        assert_eq!(IOCTL_CALABI_VDD_UNPLUG, 0x0022_2008);
        assert_eq!(std::mem::size_of::<CalabiVddMode>(), 16);
        assert_eq!(std::mem::size_of::<CalabiVddStatus>(), 32);
    }

    #[test]
    fn dpi_waits_for_unlock_and_reports_only_the_readback() {
        let now = Instant::now();
        let later = now + Duration::from_secs(1);
        let mut check = DpiCheck::default();
        check.schedule(150, now);
        assert!(!check.ready(later, true));
        assert!(check.ready(later, false));
        assert!(check.observe(100, later));
        assert_eq!(check.report(), (0, 0));
        assert!(!check.observe(125, later + Duration::from_secs(1)));
        assert_eq!(check.report(), (125, 150));
        assert!(!check.ready(later + Duration::from_secs(2), false));
        check.schedule(150, later);
        assert!(check.observe(0, later));
        assert!(!check.observe(150, later));
        assert_eq!(check.report(), (150, 150));
        check.schedule(125, now);
        assert!(check.observe(0, now));
        assert!(!check.observe(0, later));
        assert_eq!(check.report(), (0, 125));
        check.schedule(0, now);
        assert!(!check.ready(later, false));
        assert_eq!(check.report(), (0, 0));
        assert_eq!(scale_percent((-2, 0, 1)), Some(150));
        assert_eq!(scale_percent((-2, 2, 1)), None);
    }

    #[test]
    fn refresh_distinguishes_unknown_shortfall_retry_and_rounding() {
        for (first, second, expected, retries) in [
            (0, 0, 0, 0), (0, 120, 120, 0), (60, 60, 60, 1),
            (60, 120, 120, 1), (119, 0, 119, 0),
        ] {
            let mut readings = [first, second].into_iter();
            let mut count = 0;
            assert_eq!(verify_refresh(120, || readings.next().unwrap(), || count += 1), (expected, 120));
            assert_eq!(count, retries);
        }
    }

    #[test]
    fn normalize_vdd_mode_enforces_even_bounds_and_portrait() {
        assert_eq!(normalize_vdd_mode(1920, 1080, 60), Some((1920, 1080, 60)));
        assert_eq!(normalize_vdd_mode(541, 1171, 0), Some((540, 1170, 60)));
        assert_eq!(normalize_vdd_mode(100, 100, 120), Some((320, 320, 120)));
        assert_eq!(normalize_vdd_mode(4096, 4096, 30), Some((4096, 4096, 30)));
        // Non-standard refresh falls back to 60Hz.
        assert_eq!(normalize_vdd_mode(1280, 720, 75), Some((1280, 720, 60)));
    }

    #[test]
    #[ignore = "requires an isolated Windows display test machine"]
    fn real_driver_probe_plug_and_unplug_when_installed() {
        let client = VddClient::probe().expect("isolated test machine needs the updated driver");
        assert_eq!(
            { client.status().unwrap().plugged },
            0,
            "monitor is already occupied"
        );
        struct Cleanup<'a>(&'a VddClient);
        impl Drop for Cleanup<'_> {
            fn drop(&mut self) {
                let _ = self.0.unplug();
            }
        }
        let cleanup = Cleanup(&client);
        let st0 = client.status().expect("status before plug");
        assert_eq!({ st0.abi_version }, CALABI_VDD_ABI_VERSION);
        assert_eq!({ st0.adapter_ready }, 1);

        let (w, h, hz) = client
            .set_mode(IOCTL_CALABI_VDD_PLUG_IN, 1920, 1080, 60)
            .expect("plug 1080p");
        assert_eq!((w, h, hz), (1920, 1080, 60));
        let st1 = client.status().expect("status after 1080p plug");
        assert_eq!({ st1.plugged }, 1);
        assert_eq!({ st1.width }, 1920);
        assert_eq!({ st1.height }, 1080);

        let (pw, ph, phz) = client
            .set_mode(IOCTL_CALABI_VDD_UPDATE_MODES, 540, 1170, 60)
            .expect("plug portrait");
        assert_eq!((pw, ph, phz), (540, 1170, 60));
        let st2 = client.status().expect("status after portrait plug");
        assert_eq!({ st2.plugged }, 1);
        assert_eq!({ st2.width }, 540);
        assert_eq!({ st2.height }, 1170);

        configure(&client, false, false, 540, 1170).expect("apply portrait");
        let id = wait_for("probe_portrait", || {
            let s = SavedTopology::query(QDC_ONLY_ACTIVE_PATHS).ok()?;
            let p = s.paths().iter().find(|p| client.owns(p))?;
            let mode = s.source(p)?;
            if (mode.width, mode.height) != (540, 1170) {
                return None;
            }
            display_id(p)
        })
        .expect("actual portrait source");
        let mut source = crate::capture::DxgiCapturer::new().unwrap();
        source.refresh_displays(Some(id)).unwrap();
        assert_eq!(source.active_display_id(), id);
        drop(source);
        drop(cleanup);
        let st3 = client.status().expect("status after unplug");
        assert_eq!({ st3.plugged }, 0);
    }

    #[test]
    fn only_an_unlisted_size_replugs_and_never_the_only_private_display() {
        let listed = [(1920, 1080), (1600, 900)];
        assert!(needs_replug(false, true, &listed, (2252, 1080)));
        assert!(!needs_replug(false, true, &listed, (1920, 1080)));
        assert!(!needs_replug(true, true, &listed, (2252, 1080)));
        assert!(!needs_replug(false, false, &listed, (2252, 1080)));
        // No list to judge from: leave the monitor alone.
        assert!(!needs_replug(false, true, &[], (2252, 1080)));
    }

    #[test]
    fn pick_best_supported_mode_handles_exact_and_fallback_sizes() {
        let modes = [
            (638, 370),
            (1280, 720),
            (1600, 900),
            (1920, 1080),
            (2560, 1440),
            (1080, 1920),
        ];
        // Exact match wins immediately.
        assert_eq!(pick_best_supported_mode(2560, 1440, &modes), Some((2560, 1440)));
        // Retina 2880x1800 not in older driver list falls back cleanly to 2560x1440 (largest <= requested, landscape).
        assert_eq!(pick_best_supported_mode(2880, 1800, &modes), Some((2560, 1440)));
        // Portrait request prefers portrait orientation.
        assert_eq!(pick_best_supported_mode(1170, 2532, &modes), Some((1080, 1920)));
        // Empty list returns None.
        assert_eq!(pick_best_supported_mode(1920, 1080, &[]), None);
    }
}
