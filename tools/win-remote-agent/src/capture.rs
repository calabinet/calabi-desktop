//! Screen capture engine:
//! - Production path: dynamic OpenInputDesktop / SetThreadDesktop across Default / Winlogon /
//!   Screen-saver + DXGI IDXGIOutputDuplication (skips LastPresentTime == 0 pointer-only frames,
//!   nudges idle Winlogon desktop to trigger first present, rebuilds on DXGI_ERROR_ACCESS_LOST).
//! - Synthetic path (`--synthetic`): deterministic desktop BGRA frame source for automated
//!   E2E integration tests in RDP/headless environments where DXGI DuplicateOutput is unavailable.

use std::time::{Duration, Instant};

use windows::core::Interface;
use windows::Win32::Foundation::{HANDLE, RECT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_READ,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_MODE_ROTATION_ROTATE180, DXGI_MODE_ROTATION_ROTATE270, DXGI_MODE_ROTATION_ROTATE90,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication,
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    DXGI_OUTDUPL_MOVE_RECT, DXGI_OUTDUPL_POINTER_SHAPE_INFO,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME,
};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, SetThreadDesktop,
    DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, HDESK, UOI_NAME,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};

use crate::input::send_harmless_wake_nudge;
use crate::logic::{
    convert_dxgi_pointer_to_rgba, encode_cursor_payload, encode_hidden_cursor_payload, rotate_bgra,
    stable_display_id, tiny_change, CursorShapeKind,
};
use crate::protocol::DisplayInfo;

pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    pub texture: Option<DesktopTexture>,
    pub bgra: Vec<u8>,
    pub row_pitch: u32,
}

#[derive(Clone)]
pub struct DesktopTexture {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub luid: u64,
    pub texture: ID3D11Texture2D,
}

// Owned by one encoder worker, never shared between devices or generations.
#[derive(Default)]
pub struct Readback {
    staging: Option<(ID3D11Device, ID3D11Texture2D)>,
    bytes: Vec<u8>,
}

impl Readback {
    #[cfg(test)]
    pub fn staging(&self) -> ID3D11Texture2D {
        self.staging.as_ref().unwrap().1.clone()
    }
    pub fn read(&mut self, source: &DesktopTexture) -> Result<(&[u8], u32), String> {
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            source.texture.GetDesc(&mut desc);
            let reuse = self.staging.as_ref().is_some_and(|(device, texture)| {
                let mut old = D3D11_TEXTURE2D_DESC::default();
                texture.GetDesc(&mut old);
                *device == source.device
                    && old.Width == desc.Width
                    && old.Height == desc.Height
                    && old.Format == desc.Format
            });
            if !reuse {
                desc.Usage = D3D11_USAGE_STAGING;
                desc.BindFlags = 0;
                desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                let mut staging = None;
                source
                    .device
                    .CreateTexture2D(&desc, None, Some(&mut staging))
                    .map_err(|e| e.to_string())?;
                let staging = staging.ok_or("missing readback texture")?;
                self.staging = Some((source.device.clone(), staging));
            }
            let staging = &self.staging.as_ref().unwrap().1;
            source.context.CopyResource(staging, &source.texture);
            let mut map = Default::default();
            source
                .context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut map))
                .map_err(|e| e.to_string())?;
            self.bytes.clear();
            self.bytes.extend_from_slice(std::slice::from_raw_parts(
                map.pData.cast::<u8>(),
                map.RowPitch as usize * desc.Height as usize,
            ));
            source.context.Unmap(staging, 0);
            Ok((&self.bytes, map.RowPitch))
        }
    }
}

pub enum CaptureStep {
    Frame(CapturedFrame),
    Idle,
    Reset,
    DesktopSwitched(String),
    Unavailable { code: &'static str, detail: String },
}

impl DesktopTexture {
    // Preserve the last static image while retiring a worker's writable capture slot.
    pub fn independent_copy(&self) -> Result<Self, String> {
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            self.texture.GetDesc(&mut desc);
            let mut dst = None;
            self.device
                .CreateTexture2D(&desc, None, Some(&mut dst))
                .map_err(|e| e.to_string())?;
            let texture = dst.ok_or("missing replacement snapshot")?;
            self.context.CopyResource(&texture, &self.texture);
            Ok(Self {
                texture,
                ..self.clone()
            })
        }
    }
}

pub trait FrameSource {
    fn retire_snapshot(&mut self, _cached: &mut Option<std::sync::Arc<CapturedFrame>>) {}
    fn displays(&self) -> Vec<DisplayInfo>;
    fn active_display_id(&self) -> u32 {
        1
    }
    fn select_display(&mut self, _id: u32) -> Result<(), String> {
        Err("display switching not supported on this capture source".into())
    }
    fn refresh_displays(&mut self, _target: Option<u32>) -> Result<(), String> {
        Err("unsupported display refresh".into())
    }
    fn take_cursor(&mut self) -> Option<Vec<u8>> {
        None
    }
    fn take_displays_changed(&mut self) -> Option<Vec<DisplayInfo>> {
        None
    }
    fn current_desktop(&self) -> String;
    /// How many pixels changed since this was last asked; every one when it is not known. What
    /// the screen reports can be far too much, so the picture itself is looked at, but only until
    /// more than `enough` pixels differ; with 0 the report has to do, which costs nothing.
    fn take_changed_pixels(&mut self, _enough: u64) -> u64 {
        u64::MAX
    }
    fn acquire(&mut self, timeout_ms: u32) -> Result<CaptureStep, String>;
}

// --- Real DXGI Desktop Duplication + Dynamic Desktop Attachment ---

pub struct DxgiCapturer {
    current_desktop: String,
    current_hdesk: Option<HDESK>,
    device: Option<ID3D11Device>,
    context: Option<ID3D11DeviceContext>,
    dupl: Option<IDXGIOutputDuplication>,
    snapshot: Option<ID3D11Texture2D>,
    rot_readback: Readback,
    displays: Vec<DisplayInfo>,
    displays_dirty: bool,
    changes: ChangeMeter,
    selected_display_id: u32,
    pinned_virtual: Option<u32>,
    width: u32,
    height: u32,
    rotation: u16,
    needs_wake_nudge: bool,
    luid: u64,
    pointer_buf: Vec<u8>,
    last_cursor_shape: Option<Vec<u8>>,
    last_cursor_sent: Option<Vec<u8>>,
    cursor_visible: Option<bool>,
    pending_cursor: Option<Vec<u8>>,
    init_failures: u32,
    init_fail_since: Option<Instant>,
    next_retry_at: Option<Instant>,
}

fn desktop_name_for(hdesk: HDESK) -> String {
    let mut buf = [0u16; 256];
    let mut needed = 0u32;
    if unsafe {
        GetUserObjectInformationW(
            HANDLE(hdesk.0),
            UOI_NAME,
            Some(buf.as_mut_ptr() as _),
            (buf.len() * 2) as u32,
            Some(&mut needed),
        )
    }
    .is_ok()
    {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let raw = String::from_utf16_lossy(&buf[..len]);
        match raw.to_ascii_lowercase().as_str() {
            "default" => "default".to_string(),
            "winlogon" => "winlogon".to_string(),
            "screen-saver" => "screensaver".to_string(),
            _ => raw,
        }
    } else {
        "unknown".to_string()
    }
}

pub fn input_desktop() -> String {
    unsafe {
        let Ok(desk) = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ACCESS_FLAGS(1)) else {
            return "unknown".into();
        };
        let name = desktop_name_for(desk);
        let _ = CloseDesktop(desk);
        name
    }
}

impl DxgiCapturer {
    pub fn new() -> Result<Self, String> {
        let mut cap = Self {
            current_desktop: String::new(),
            current_hdesk: None,
            device: None,
            context: None,
            dupl: None,
            snapshot: None,
            rot_readback: Readback::default(),
            displays: Vec::new(),
            displays_dirty: false,
            changes: ChangeMeter::default(),
            selected_display_id: 0,
            pinned_virtual: None,
            width: 0,
            height: 0,
            rotation: 0,
            needs_wake_nudge: true,
            luid: 0,
            pointer_buf: Vec::new(),
            last_cursor_shape: None,
            last_cursor_sent: None,
            cursor_visible: None,
            pending_cursor: None,
            init_failures: 0,
            init_fail_since: None,
            next_retry_at: None,
        };
        let _ = cap.check_and_attach_desktop();
        if let Err(_) = cap.rebuild_duplication(None) {
            cap.init_failures = 1;
            cap.init_fail_since = Some(Instant::now());
            cap.next_retry_at = Some(Instant::now() + Duration::from_millis(200));
        }
        cap.displays_dirty = false; // Initial displays are sent right after CaptureHello.
        Ok(cap)
    }

    fn reset_cursor_state(&mut self) {
        self.last_cursor_shape = None;
        self.last_cursor_sent = None;
        self.cursor_visible = None;
        self.pending_cursor = None;
    }

    fn check_and_attach_desktop(&mut self) -> Option<String> {
        let Ok(hdesk) = (unsafe {
            OpenInputDesktop(
                DESKTOP_CONTROL_FLAGS(0),
                false,
                DESKTOP_ACCESS_FLAGS(0x0200_0000),
            )
        }) else {
            return None;
        };
        let name = desktop_name_for(hdesk);
        if name == self.current_desktop {
            unsafe {
                let _ = CloseDesktop(hdesk);
            }
            return None;
        }
        // Destroy existing DXGI duplication before switching thread desktop.
        self.dupl = None;
        self.snapshot = None;
        self.context = None;
        self.device = None;
        if unsafe { SetThreadDesktop(hdesk) }.is_ok() {
            if let Some(old) = self.current_hdesk.replace(hdesk) {
                unsafe {
                    let _ = CloseDesktop(old);
                }
            }
            self.current_desktop = name.clone();
            self.needs_wake_nudge = true;
            Some(name)
        } else {
            unsafe {
                let _ = CloseDesktop(hdesk);
            }
            None
        }
    }

    fn rebuild_duplication(
        &mut self,
        strict_target: Option<u32>,
    ) -> Result<(), (&'static str, String)> {
        self.dupl = None;
        self.snapshot = None;
        self.context = None;
        self.device = None;
        self.reset_cursor_state();

        let factory: IDXGIFactory1 = unsafe {
            CreateDXGIFactory1().map_err(|e| ("capture_unavailable", format!("CreateDXGIFactory1: {e}")))?
        };
        let fl = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];

        // First enumerate all desktop-attached outputs across all adapters with stable IDs and rotation.
        let mut enumerated: Vec<(DisplayInfo, IDXGIAdapter1, IDXGIOutput1)> = Vec::new();
        let mut used_ids: Vec<u32> = Vec::new();
        let mut aidx = 0u32;
        loop {
            let adapter: IDXGIAdapter1 = match unsafe { factory.EnumAdapters1(aidx) } {
                Ok(a) => a,
                Err(_) => break,
            };
            aidx += 1;
            let mut oidx = 0u32;
            loop {
                let output = match unsafe { adapter.EnumOutputs(oidx) } {
                    Ok(o) => o,
                    Err(_) => break,
                };
                oidx += 1;
                let Ok(odesc) = (unsafe { output.GetDesc() }) else {
                    continue;
                };
                if !odesc.AttachedToDesktop.as_bool() {
                    continue;
                }
                let Ok(o1) = output.cast::<IDXGIOutput1>() else {
                    continue;
                };
                let r = odesc.DesktopCoordinates;
                let w = (r.right - r.left).max(64) as u32;
                let h = (r.bottom - r.top).max(64) as u32;
                let mut dpi_x = 96u32;
                let mut dpi_y = 96u32;
                let scale = if unsafe {
                    GetDpiForMonitor(odesc.Monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y)
                }
                .is_ok()
                    && dpi_x >= 96
                {
                    ((dpi_x as f64 / 96.0) * 100.0).round() / 100.0
                } else {
                    1.0
                };
                let rotation = if odesc.Rotation == DXGI_MODE_ROTATION_ROTATE90 {
                    90
                } else if odesc.Rotation == DXGI_MODE_ROTATION_ROTATE180 {
                    180
                } else if odesc.Rotation == DXGI_MODE_ROTATION_ROTATE270 {
                    270
                } else {
                    0
                };
                let name_len = odesc
                    .DeviceName
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(odesc.DeviceName.len());
                let dev_name = String::from_utf16_lossy(&odesc.DeviceName[..name_len]);
                let mut id = stable_display_id(&dev_name);
                while used_ids.contains(&id) {
                    id = id.saturating_add(1).max(1);
                }
                used_ids.push(id);
                enumerated.push((
                    DisplayInfo {
                        id,
                        w,
                        h,
                        scale,
                        main: r.left == 0 && r.top == 0,
                        x: r.left,
                        y: r.top,
                        rotation,
                    },
                    adapter.clone(),
                    o1,
                ));
            }
        }
        let next_displays: Vec<DisplayInfo> = enumerated.iter().map(|(d, _, _)| d.clone()).collect();
        if next_displays != self.displays {
            self.displays = next_displays;
            self.displays_dirty = true;
        }
        if enumerated.is_empty() {
            return Err((
                "no_display",
                "no active display attached to the Windows desktop".into(),
            ));
        }

        let order: Vec<usize> = if let Some(target_id) = strict_target {
            match enumerated.iter().position(|(d, _, _)| d.id == target_id) {
                Some(pos) => vec![pos],
                None => {
                    return Err((
                        "display_switch_failed",
                        format!("display {target_id} is no longer attached"),
                    ));
                }
            }
        } else {
            let preferred_id = if self.selected_display_id > 0
                && enumerated
                    .iter()
                    .any(|(d, _, _)| d.id == self.selected_display_id)
            {
                self.selected_display_id
            } else {
                enumerated
                    .iter()
                    .find(|(d, _, _)| d.main)
                    .map(|(d, _, _)| d.id)
                    .unwrap_or(enumerated[0].0.id)
            };
            let mut list = Vec::with_capacity(enumerated.len());
            if let Some(pos) = enumerated.iter().position(|(d, _, _)| d.id == preferred_id) {
                list.push(pos);
            }
            for i in 0..enumerated.len() {
                if !list.contains(&i) {
                    list.push(i);
                }
            }
            list
        };

        for idx in order {
            let (ref info, ref adapter, ref o1) = enumerated[idx];
            let mut dev = None;
            let mut ctx = None;
            let mut ok = unsafe {
                D3D11CreateDevice(
                    adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    windows::Win32::Foundation::HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                    Some(&fl),
                    D3D11_SDK_VERSION,
                    Some(&mut dev),
                    None,
                    Some(&mut ctx),
                )
            };
            if ok.is_err() {
                ok = unsafe {
                    D3D11CreateDevice(
                        adapter,
                        D3D_DRIVER_TYPE_UNKNOWN,
                        windows::Win32::Foundation::HMODULE::default(),
                        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                        Some(&fl),
                        D3D11_SDK_VERSION,
                        Some(&mut dev),
                        None,
                        Some(&mut ctx),
                    )
                };
            }
            if ok.is_ok() {
                if let (Some(d), Some(c)) = (dev, ctx) {
                    if let Ok(dupl) = unsafe { o1.DuplicateOutput(&d) } {
                        self.selected_display_id = info.id;
                        self.width = info.w;
                        self.height = info.h;
                        self.rotation = info.rotation;
                        let id = unsafe { adapter.GetDesc1() }
                            .map_err(|e| ("capture_unavailable", e.to_string()))?
                            .AdapterLuid;
                        self.luid = ((id.HighPart as u64) << 32) | id.LowPart as u64;
                        let mt = d
                            .cast::<ID3D11Multithread>()
                            .map_err(|e| ("capture_unavailable", e.to_string()))?;
                        unsafe {
                            let _ = mt.SetMultithreadProtected(true);
                        }
                        self.device = Some(d);
                        self.context = Some(c);
                        self.dupl = Some(dupl);
                        self.init_failures = 0;
                        self.init_fail_since = None;
                        self.next_retry_at = None;
                        return Ok(());
                    }
                }
            }
        }
        if strict_target.is_some() {
            Err((
                "display_switch_failed",
                "target display could not be duplicated via DXGI".into(),
            ))
        } else {
            Err((
                "capture_unavailable",
                "no DXGI output available for DuplicateOutput".into(),
            ))
        }
    }

    fn update_pointer_state(&mut self, fi: &DXGI_OUTDUPL_FRAME_INFO) {
        if fi.PointerShapeBufferSize > 0 && fi.PointerShapeBufferSize <= (2 * 1024 * 1024) {
            if let Some(dupl) = self.dupl.as_ref() {
                let buf_size = fi.PointerShapeBufferSize as usize;
                if self.pointer_buf.len() < buf_size {
                    self.pointer_buf.resize(buf_size, 0);
                }
                let mut required = 0u32;
                let mut info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
                let ok = unsafe {
                    dupl.GetFramePointerShape(
                        self.pointer_buf.len() as u32,
                        self.pointer_buf.as_mut_ptr() as _,
                        &mut required,
                        &mut info,
                    )
                };
                if ok.is_ok() && required > 0 {
                    let kind = if info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32 {
                        Some(CursorShapeKind::Monochrome)
                    } else if info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32 {
                        Some(CursorShapeKind::Color)
                    } else if info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32 {
                        Some(CursorShapeKind::MaskedColor)
                    } else {
                        None
                    };
                    if let Some(kind) = kind {
                        let used = (required as usize).min(self.pointer_buf.len());
                        if let Some((w, h, rgba)) = convert_dxgi_pointer_to_rgba(
                            kind,
                            info.Width,
                            info.Height,
                            info.Pitch,
                            &self.pointer_buf[..used],
                        ) {
                            let hx = info.HotSpot.x.max(0) as u32;
                            let hy = info.HotSpot.y.max(0) as u32;
                            if let Some(wire) = encode_cursor_payload(w, h, hx, hy, 100, &rgba) {
                                self.last_cursor_shape = Some(wire);
                            }
                        }
                    }
                }
            }
        }

        if fi.LastMouseUpdateTime > 0 {
            let visible = fi.PointerPosition.Visible.as_bool();
            if !visible {
                if self.cursor_visible != Some(false) {
                    self.cursor_visible = Some(false);
                    self.last_cursor_sent = None;
                    self.pending_cursor = Some(encode_hidden_cursor_payload());
                }
            } else {
                let became_visible = self.cursor_visible == Some(false);
                self.cursor_visible = Some(true);
                if let Some(ref shape) = self.last_cursor_shape {
                    if became_visible || self.last_cursor_sent.as_ref() != Some(shape) {
                        self.last_cursor_sent = Some(shape.clone());
                        self.pending_cursor = Some(shape.clone());
                    }
                }
            }
        } else if fi.PointerShapeBufferSize > 0 && self.cursor_visible != Some(false) {
            if let Some(ref shape) = self.last_cursor_shape {
                if self.last_cursor_sent.as_ref() != Some(shape) {
                    self.last_cursor_sent = Some(shape.clone());
                    self.pending_cursor = Some(shape.clone());
                }
            }
        }
    }
}

impl Drop for DxgiCapturer {
    fn drop(&mut self) {
        self.dupl = None;
        self.snapshot = None;
        self.context = None;
        self.device = None;
        if let Some(hd) = self.current_hdesk.take() {
            unsafe {
                let _ = CloseDesktop(hd);
            }
        }
    }
}

impl FrameSource for DxgiCapturer {
    fn retire_snapshot(&mut self, cached: &mut Option<std::sync::Arc<CapturedFrame>>) {
        self.snapshot = None;
        let Some(old) = cached.take() else { return };
        if let Some(src) = &old.texture {
            if let Ok(fresh) = src.independent_copy() {
                self.snapshot = Some(fresh.texture.clone());
                *cached = Some(std::sync::Arc::new(CapturedFrame {
                    width: old.width,
                    height: old.height,
                    texture: Some(fresh),
                    bgra: Vec::new(),
                    row_pitch: 0,
                }));
            }
        }
    }
    fn displays(&self) -> Vec<DisplayInfo> {
        self.displays.clone()
    }

    fn active_display_id(&self) -> u32 {
        if self.selected_display_id > 0 {
            self.selected_display_id
        } else {
            self.displays.first().map(|d| d.id).unwrap_or(0)
        }
    }

    fn select_display(&mut self, id: u32) -> Result<(), String> {
        if id == 0 {
            return Err("invalid display id".into());
        }
        if id == self.selected_display_id && self.dupl.is_some() {
            return Ok(());
        }
        let prev = self.selected_display_id;
        match self.rebuild_duplication(Some(id)) {
            Ok(()) => {
                self.pinned_virtual = None;
                self.needs_wake_nudge = true;
                Ok(())
            }
            Err((_, detail)) => {
                // Attempt to restore previous display cleanly without silently claiming the switch worked.
                if prev > 0 && self.rebuild_duplication(Some(prev)).is_ok() {
                    self.needs_wake_nudge = true;
                }
                Err(detail)
            }
        }
    }

    fn refresh_displays(&mut self, target: Option<u32>) -> Result<(), String> {
        self.pinned_virtual = target;
        self.selected_display_id = 0;
        self.init_failures = 0;
        self.init_fail_since = None;
        self.next_retry_at = None;
        self.rebuild_duplication(target).map_err(|(_, detail)| detail)?;
        self.needs_wake_nudge = true;
        Ok(())
    }

    fn take_cursor(&mut self) -> Option<Vec<u8>> {
        self.pending_cursor.take()
    }

    fn take_changed_pixels(&mut self, enough: u64) -> u64 {
        match (&self.device, &self.context, &self.snapshot) {
            (Some(device), Some(context), Some(texture)) => {
                self.changes.take(device, context, texture, enough)
            }
            _ => u64::MAX,
        }
    }

    fn take_displays_changed(&mut self) -> Option<Vec<DisplayInfo>> {
        if self.displays_dirty {
            self.displays_dirty = false;
            Some(self.displays.clone())
        } else {
            None
        }
    }

    fn current_desktop(&self) -> String {
        if self.current_desktop.is_empty() {
            "unknown".to_string()
        } else {
            self.current_desktop.clone()
        }
    }

    fn acquire(&mut self, timeout_ms: u32) -> Result<CaptureStep, String> {
        if let Some(new_desk) = self.check_and_attach_desktop() {
            let _ = self.rebuild_duplication(self.pinned_virtual);
            return Ok(CaptureStep::DesktopSwitched(new_desk));
        }
        if self.dupl.is_none() {
            if let Some(next) = self.next_retry_at {
                if Instant::now() < next {
                    std::thread::sleep(Duration::from_millis((timeout_ms as u64).min(20)));
                    return Ok(CaptureStep::Idle);
                }
            }
            if let Err((code, detail)) = self.rebuild_duplication(self.pinned_virtual) {
                self.init_failures = self.init_failures.saturating_add(1);
                let since = *self.init_fail_since.get_or_insert_with(Instant::now);
                let backoff_ms = match self.init_failures {
                    1 => 200,
                    2 => 400,
                    3 => 800,
                    _ => 1000,
                };
                self.next_retry_at = Some(Instant::now() + Duration::from_millis(backoff_ms));
                if (code == "no_display" && self.init_failures >= 2)
                    || since.elapsed() >= Duration::from_secs(4)
                {
                    return Ok(CaptureStep::Unavailable { code, detail });
                }
                return Ok(CaptureStep::Idle);
            }
        }
        if self.needs_wake_nudge {
            send_harmless_wake_nudge();
            self.needs_wake_nudge = false;
        }

        let dupl = self.dupl.as_ref().unwrap().clone();
        let mut fi = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut res = None;
        match unsafe { dupl.AcquireNextFrame(timeout_ms, &mut fi, &mut res) } {
            Ok(()) => {
                // Track cursor shape AND visibility even on pointer-only frames (LastPresentTime == 0).
                if fi.PointerShapeBufferSize > 0 || fi.LastMouseUpdateTime > 0 {
                    self.update_pointer_state(&fi);
                }
                //-2 proven rule: LastPresentTime == 0 is a pointer-only frame whose texture is
                // uninitialized black; NEVER feed it to the encoder.
                let mut out_frame = None;
                if fi.LastPresentTime != 0 {
                    self.changes.note(changed_rects(&dupl, &fi));
                    if let Some(ref r) = res {
                        if let Ok(tex) = r.cast::<ID3D11Texture2D>() {
                            let mut desc = D3D11_TEXTURE2D_DESC::default();
                            unsafe { tex.GetDesc(&mut desc) };
                            // Duplication owns tex only until ReleaseFrame. Retain one GPU snapshot
                            // for static refreshes; the worker consumes it before the next acquire.
                            let need_alloc = self.snapshot.as_ref().map_or(true, |snap| {
                                let mut sdesc = D3D11_TEXTURE2D_DESC::default();
                                unsafe { snap.GetDesc(&mut sdesc) };
                                sdesc.Width != desc.Width
                                    || sdesc.Height != desc.Height
                                    || sdesc.Format != desc.Format
                            });
                            if need_alloc {
                                let cache_desc = D3D11_TEXTURE2D_DESC {
                                    Usage: D3D11_USAGE_DEFAULT,
                                    BindFlags: (D3D11_BIND_RENDER_TARGET.0
                                        | D3D11_BIND_SHADER_RESOURCE.0)
                                        as u32,
                                    CPUAccessFlags: 0,
                                    MiscFlags: 0,
                                    ..desc
                                };
                                self.snapshot = None;
                                if let Err(e) = unsafe {
                                    self.device.as_ref().unwrap().CreateTexture2D(
                                        &cache_desc,
                                        None,
                                        Some(&mut self.snapshot),
                                    )
                                } {
                                    unsafe {
                                        let _ = dupl.ReleaseFrame();
                                    }
                                    return Err(format!("desktop texture: {e}"));
                                }
                            }
                            if let (Some(ctx), Some(tex_cache)) = (&self.context, &self.snapshot) {
                                unsafe {
                                    ctx.CopyResource(tex_cache, &tex);
                                }
                                let dt = DesktopTexture {
                                    device: self.device.as_ref().unwrap().clone(),
                                    context: ctx.clone(),
                                    luid: self.luid,
                                    texture: tex_cache.clone(),
                                };
                                if self.rotation != 0 {
                                    if let Ok((bytes, pitch)) = self.rot_readback.read(&dt) {
                                        if let Some((rw, rh, rotated)) = rotate_bgra(
                                            bytes,
                                            pitch,
                                            desc.Width,
                                            desc.Height,
                                            self.rotation,
                                        ) {
                                            self.width = rw;
                                            self.height = rh;
                                            out_frame = Some(CapturedFrame {
                                                width: rw,
                                                height: rh,
                                                bgra: rotated,
                                                row_pitch: rw * 4,
                                                texture: None,
                                            });
                                        }
                                    }
                                } else {
                                    self.width = desc.Width;
                                    self.height = desc.Height;
                                    out_frame = Some(CapturedFrame {
                                        width: desc.Width,
                                        height: desc.Height,
                                        bgra: Vec::new(),
                                        row_pitch: 0,
                                        texture: Some(dt),
                                    });
                                }
                            }
                        }
                    }
                }
                drop(res.take());
                unsafe {
                    let _ = dupl.ReleaseFrame();
                }
                match out_frame {
                    Some(f) => Ok(CaptureStep::Frame(f)),
                    None => Ok(CaptureStep::Idle),
                }
            }
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => Ok(CaptureStep::Idle),
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                self.dupl = None;
                self.snapshot = None;
                self.reset_cursor_state();
                Ok(CaptureStep::Reset)
            }
            Err(_) => {
                self.dupl = None;
                self.snapshot = None;
                self.reset_cursor_state();
                std::thread::sleep(Duration::from_millis(50));
                Ok(CaptureStep::Reset)
            }
        }
    }
}

/// The parts of the screen a frame says were moved or redrawn. None when it says nothing, as with
/// the first frame.
fn changed_rects(
    dupl: &IDXGIOutputDuplication,
    fi: &DXGI_OUTDUPL_FRAME_INFO,
) -> Option<Vec<RECT>> {
    if fi.TotalMetadataBufferSize == 0 {
        return None;
    }
    let size = fi.TotalMetadataBufferSize as usize;
    let mut moved = vec![
        DXGI_OUTDUPL_MOVE_RECT::default();
        size.div_ceil(size_of::<DXGI_OUTDUPL_MOVE_RECT>())
    ];
    let mut dirty = vec![RECT::default(); size.div_ceil(size_of::<RECT>())];
    let (mut moved_bytes, mut dirty_bytes) = (0u32, 0u32);
    unsafe {
        dupl.GetFrameMoveRects(
            size_of_val(&moved[..]) as u32,
            moved.as_mut_ptr(),
            &mut moved_bytes,
        )
        .ok()?;
        dupl.GetFrameDirtyRects(
            size_of_val(&dirty[..]) as u32,
            dirty.as_mut_ptr(),
            &mut dirty_bytes,
        )
        .ok()?;
    }
    dirty.truncate(dirty_bytes as usize / size_of::<RECT>());
    moved.truncate(moved_bytes as usize / size_of::<DXGI_OUTDUPL_MOVE_RECT>());
    dirty.extend(moved.iter().map(|m| m.DestinationRect));
    Some(dirty)
}

/// Finds out how much of the picture really changed.
///
/// What the screen reports is only an upper bound: a terminal or a web page that draws on a canvas
/// reports all of it for one digit (749x960 pixels, measured 2026-12-26). So a large report is
/// checked against the picture last looked at.
#[derive(Default)]
struct ChangeMeter {
    /// Readable copies of the picture last looked at and of what is compared with it.
    copies: Option<(ID3D11Device, ID3D11Texture2D, ID3D11Texture2D)>,
    size: (u32, u32),
    /// Encloses all that may differ from the picture last looked at.
    bounds: Option<RECT>,
    /// Pixels reported since the last question.
    reported: u64,
    large_at: Option<Instant>,
}

impl ChangeMeter {
    /// While the picture really moves, looking this often is enough.
    const LARGE_HOLDS: Duration = Duration::from_millis(200);
    /// Rows compared first. Fetching a whole 4K picture takes too long when its top tells enough.
    const FIRST_ROWS: u32 = 32;

    fn note(&mut self, rects: Option<Vec<RECT>>) {
        let Some(rects) = rects else {
            self.size = (0, 0);
            self.reported = u64::MAX;
            return;
        };
        for r in rects {
            let area = (r.right - r.left).max(0) as u64 * (r.bottom - r.top).max(0) as u64;
            self.reported = self.reported.saturating_add(area);
            let b = self.bounds.get_or_insert(r);
            *b = RECT {
                left: b.left.min(r.left),
                top: b.top.min(r.top),
                right: b.right.max(r.right),
                bottom: b.bottom.max(r.bottom),
            };
        }
    }

    fn take(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        texture: &ID3D11Texture2D,
        enough: u64,
    ) -> u64 {
        let reported = std::mem::take(&mut self.reported);
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        let (width, height) = (desc.Width, desc.Height);
        // `bounds` stays, so whatever is not looked at now is the next time.
        if enough == 0
            || tiny_change(reported, width, height)
            || self.large_at.is_some_and(|t| t.elapsed() < Self::LARGE_HOLDS)
        {
            return reported;
        }
        let changed = self.compare(device, context, texture, desc, enough).unwrap_or(u64::MAX);
        self.large_at = (changed > enough).then(Instant::now);
        // Counting stopped there, so how many there really are is not known.
        if changed > enough { reported } else { changed.min(reported) }
    }

    fn compare(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        texture: &ID3D11Texture2D,
        mut desc: D3D11_TEXTURE2D_DESC,
        enough: u64,
    ) -> Option<u64> {
        let (width, height) = (desc.Width, desc.Height);
        if self.size != (width, height) || self.copies.as_ref().is_none_or(|c| c.0 != *device) {
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            desc.MiscFlags = 0;
            let copy = || {
                let mut copy = None;
                unsafe { device.CreateTexture2D(&desc, None, Some(&mut copy)) }.ok()?;
                copy
            };
            let (seen, now) = (copy()?, copy()?);
            unsafe { context.CopyResource(&seen, texture) };
            self.copies = Some((device.clone(), seen, now));
            self.size = (width, height);
            self.bounds = None;
            return None;
        }
        let b = self.bounds.take()?;
        let (left, right) = (b.left.max(0) as u32, (b.right.max(0) as u32).min(width));
        let (top, bottom) = (b.top.max(0) as u32, (b.bottom.max(0) as u32).min(height));
        if left >= right || top >= bottom {
            return Some(0);
        }
        let (_, seen, now) = self.copies.as_ref()?;
        let part = |top, bottom| D3D11_BOX { left, top, front: 0, right, bottom, back: 1 };
        let (mut changed, mut from, mut rows) = (0, top, Self::FIRST_ROWS);
        while from < bottom && changed <= enough {
            let to = (from + rows).min(bottom);
            unsafe {
                let area = part(from, to);
                context.CopySubresourceRegion(now, 0, left, from, 0, texture, 0, Some(&area));
            }
            let Some(found) = differing(context, seen, now, (left, from, right, to)) else {
                self.size = (0, 0);
                return None;
            };
            changed += found;
            (from, rows) = (to, rows * 2);
        }
        // Nobody waits for this one: it is not read before the next look.
        let all = part(top, bottom);
        unsafe { context.CopySubresourceRegion(seen, 0, left, top, 0, texture, 0, Some(&all)) };
        Some(changed)
    }
}

/// The pixels that differ between two readable textures within (left, top, right, bottom).
fn differing(
    context: &ID3D11DeviceContext,
    a: &ID3D11Texture2D,
    b: &ID3D11Texture2D,
    (left, top, right, bottom): (u32, u32, u32, u32),
) -> Option<u64> {
    let (from, len) = (left as usize * 4, (right - left) as usize * 4);
    let (mut ma, mut mb) = (Default::default(), Default::default());
    unsafe {
        context.Map(a, 0, D3D11_MAP_READ, 0, Some(&mut ma)).ok()?;
        if context.Map(b, 0, D3D11_MAP_READ, 0, Some(&mut mb)).is_err() {
            context.Unmap(a, 0);
            return None;
        }
        let row = |m: &windows::Win32::Graphics::Direct3D11::D3D11_MAPPED_SUBRESOURCE, y: usize| {
            std::slice::from_raw_parts(m.pData.cast::<u8>().add(y * m.RowPitch as usize + from), len)
        };
        let changed = (top as usize..bottom as usize)
            .map(|y| differing_in_row(row(&ma, y), row(&mb, y)))
            .sum();
        context.Unmap(b, 0);
        context.Unmap(a, 0);
        Some(changed)
    }
}

/// How many BGRA pixels of a row differ, in runs of eight.
fn differing_in_row(a: &[u8], b: &[u8]) -> u64 {
    if a == b {
        return 0;
    }
    a.chunks(32).zip(b.chunks(32)).filter(|(a, b)| a != b).map(|(a, _)| a.len() as u64 / 4).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_pixels_that_differ_count_as_changed() {
        let a = vec![9u8; 100 * 4];
        let mut b = a.clone();
        assert_eq!(differing_in_row(&a, &b), 0);
        b[50 * 4] = 1; // one pixel: its run of eight
        b[99 * 4] = 1; // and the four left over at the end
        assert_eq!(differing_in_row(&a, &b), 8 + 4);
        assert_eq!(differing_in_row(&a, &[0; 400]), 100);
    }

    #[test]
    #[ignore = "requires a D3D11 device"]
    fn gpu_a_redrawn_canvas_with_one_new_digit_is_a_tiny_change() {
        let (device, context, _) = crate::encoder::create_best_encode_device().unwrap();
        let (w, h) = (1920u32, 1080u32);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        let mut texture = None;
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)).unwrap() };
        let texture = texture.unwrap();
        let mut screen = vec![30u8; (w * h * 4) as usize];
        let mut show = |x: u32, y: u32, bw: u32, bh: u32, v: u8| {
            for row in y..y + bh {
                screen[((row * w + x) * 4) as usize..][..(bw * 4) as usize].fill(v);
            }
            unsafe {
                context.UpdateSubresource(&texture, 0, None, screen.as_ptr().cast(), w * 4, 0);
            }
        };
        let canvas = || Some(vec![RECT { left: 1157, top: 57, right: 1906, bottom: 1017 }]);
        let mut meter = ChangeMeter::default();
        show(0, 0, w, h, 30);
        meter.note(None);
        assert!(!tiny_change(meter.take(&device, &context, &texture, 100_000), w, h));
        meter.large_at = None;
        for v in 0..5 {
            show(1197, 364, 8, 13, 100 + v);
            meter.note(canvas());
            let started = Instant::now();
            assert_eq!(meter.take(&device, &context, &texture, 100_000), 8 * 13);
            eprintln!("compared in {:?}", started.elapsed());
        }
        // The canvas really scrolls: large, and not looked at again at once.
        show(1157, 57, 749, 960, 200);
        meter.note(canvas());
        assert_eq!(meter.take(&device, &context, &texture, 100_000), 749 * 960);
        show(1197, 364, 8, 13, 1);
        meter.note(canvas());
        assert_eq!(meter.take(&device, &context, &texture, 100_000), 749 * 960);
        // Nor is it looked at when there is no time to. What was skipped is looked at later.
        meter.large_at = None;
        meter.note(canvas());
        assert_eq!(meter.take(&device, &context, &texture, 0), 749 * 960);
        assert!(meter.large_at.is_none() && meter.bounds.is_some());
        meter.note(canvas());
        assert_eq!(meter.take(&device, &context, &texture, 100_000), 8 * 13);
        // The dearest case: all of a 4K screen changed.
        let desc = D3D11_TEXTURE2D_DESC { Width: 3840, Height: 2160, ..desc };
        let mut texture = None;
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)).unwrap() };
        let texture = texture.unwrap();
        let all = RECT { left: 0, top: 0, right: 3840, bottom: 2160 };
        let mut screen = vec![0u8; 3840 * 2160 * 4];
        for v in 0..12u8 {
            // All of it, or a digit at the very bottom, for which every row is looked at.
            let whole = v % 2 == 0;
            let at = if whole { 0 } else { (2100 * 3840 + 8) * 4 };
            let len = if whole { screen.len() } else { 32 };
            screen[at..at + len].fill(v + 1);
            unsafe {
                context.UpdateSubresource(&texture, 0, None, screen.as_ptr().cast(), 3840 * 4, 0);
                // Not part of what is measured: wait until the picture is there.
                let mut probe = D3D11_TEXTURE2D_DESC { Usage: D3D11_USAGE_STAGING, ..desc };
                probe.BindFlags = 0;
                probe.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                let mut settled = None;
                device.CreateTexture2D(&probe, None, Some(&mut settled)).unwrap();
                let settled = settled.unwrap();
                context.CopyResource(&settled, &texture);
                let mut map = Default::default();
                context.Map(&settled, 0, D3D11_MAP_READ, 0, Some(&mut map)).unwrap();
                context.Unmap(&settled, 0);
            }
            meter.large_at = None;
            meter.note(Some(vec![all]));
            let started = Instant::now();
            let changed = meter.take(&device, &context, &texture, 100_000);
            eprintln!("4K, whole {whole}: {changed} in {:?}", started.elapsed());
            assert_eq!(changed, if whole { 3840 * 2160 } else { 8 });
        }
    }
}

// --- Deterministic Synthetic Frame Source (--synthetic for E2E tests) ---

pub struct SyntheticCapturer {
    width: u32,
    height: u32,
    frame_idx: u32,
    static_after: u32,
    /// Once the picture is still, a 24x24 block goes on changing this often (0 = never).
    tiny_every: std::time::Duration,
    tiny_at: Option<Instant>,
    buf: Vec<u8>,
}

impl SyntheticCapturer {
    pub fn new(width: u32, height: u32, static_after: u32, tiny_every_ms: u32) -> Self {
        let w = (width & !1).max(64);
        let h = (height & !1).max(64);
        Self {
            width: w,
            height: h,
            frame_idx: 0,
            static_after,
            tiny_every: Duration::from_millis(tiny_every_ms as u64),
            tiny_at: None,
            buf: vec![0u8; (w * h * 4) as usize],
        }
    }
}

impl FrameSource for SyntheticCapturer {
    fn displays(&self) -> Vec<DisplayInfo> {
        vec![DisplayInfo {
            id: 1,
            w: self.width,
            h: self.height,
            scale: 1.0,
            main: true,
            x: 0,
            y: 0,
            rotation: 0,
        }]
    }

    fn current_desktop(&self) -> String {
        "default".to_string()
    }

    fn take_changed_pixels(&mut self, _enough: u64) -> u64 {
        if self.tiny_at.is_some() { 24 * 24 } else { u64::MAX }
    }

    fn acquire(&mut self, timeout_ms: u32) -> Result<CaptureStep, String> {
        if self.static_after > 0 && self.frame_idx >= self.static_after {
            if !self.tiny_every.is_zero()
                && self.tiny_at.is_none_or(|t| t.elapsed() >= self.tiny_every)
            {
                self.tiny_at = Some(Instant::now());
                self.frame_idx = self.frame_idx.wrapping_add(1).max(self.static_after);
                for y in 40..64 {
                    for x in 40..64 {
                        let noise = (self.frame_idx ^ (y / 3 * 31 + x / 3))
                            .wrapping_mul(2_654_435_761);
                        let p = ((y * self.width + x) * 4) as usize;
                        self.buf[p..p + 3].fill(if noise >> 31 == 1 { 220 } else { 24 });
                    }
                }
                return Ok(CaptureStep::Frame(CapturedFrame {
                    width: self.width,
                    height: self.height,
                    texture: None,
                    bgra: self.buf.clone(),
                    row_pitch: self.width * 4,
                }));
            }
            std::thread::sleep(std::time::Duration::from_millis(timeout_ms.min(10) as u64));
            return Ok(CaptureStep::Idle);
        }
        let w = self.width as usize;
        let h = self.height as usize;
        let shift = (self.frame_idx as usize * 17) % w;
        for y in 0..h {
            let row = y * w * 4;
            for x in 0..w {
                let p = row + x * 4;
                let in_box = x >= shift && x < (shift + 160).min(w) && y >= 80 && y < 240;
                if in_box {
                    self.buf[p] = 240;
                    self.buf[p + 1] = 180;
                    self.buf[p + 2] = 60;
                } else {
                    self.buf[p] = ((x * 255) / w) as u8;
                    self.buf[p + 1] = ((y * 255) / h) as u8;
                    self.buf[p + 2] = 40;
                }
                self.buf[p + 3] = 255;
            }
        }
        self.frame_idx = self.frame_idx.wrapping_add(1);
        Ok(CaptureStep::Frame(CapturedFrame {
            width: self.width,
            height: self.height,
            texture: None,
            bgra: self.buf.clone(),
            row_pitch: self.width * 4,
        }))
    }
}
