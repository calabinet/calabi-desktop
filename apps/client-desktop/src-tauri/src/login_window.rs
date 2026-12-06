use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Mutex,
};
use tauri::{AppHandle, Manager, PhysicalPosition, PhysicalSize, WebviewWindow};
use crate::daemon::Supervisor;

const BASE_LOGIN_WIDTH: f64 = 380.0;
const BASE_LOGIN_HEIGHT: f64 = 510.0;
const MIN_LOGIN_SIZE: f64 = 360.0;
const DEFAULT_WORKSPACE_WIDTH: f64 = 1100.0;
const DEFAULT_WORKSPACE_HEIGHT: f64 = 720.0;
const MIN_WORKSPACE_WIDTH: f64 = 880.0;
const MIN_WORKSPACE_HEIGHT: f64 = 560.0;
const ABS_MIN_WORKSPACE_SIZE: f64 = 360.0;
const WORKSPACE_EDGE_PADDING: f64 = 8.0;
const WORK_AREA_MARGIN: f64 = 48.0;
const MAX_CONTENT_SCALE: f64 = 2.5;
const SCALE_SNAP_TOLERANCE: f64 = 0.02;
const AXIS_MISMATCH_TOLERANCE: f64 = 0.15;

#[derive(Default)]
pub struct LoginWindow {
    state: Mutex<WindowState>,
    applying_depth: AtomicUsize,
    refresh_queued: AtomicBool,
    monitor_check_queued: AtomicBool,
}

struct ApplyingScope<'a>(&'a AtomicUsize);

impl<'a> ApplyingScope<'a> {
    fn enter(depth: &'a AtomicUsize) -> Self {
        depth.fetch_add(1, Ordering::AcqRel);
        Self(depth)
    }
}

impl Drop for ApplyingScope<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct WorkAreaKey {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    scale_bps: u32,
}

#[derive(Default, Clone)]
struct WindowState {
    compact: Option<bool>,
    compact_size: Option<(u32, u32)>,
    workspace: Option<(PhysicalSize<u32>, PhysicalPosition<i32>, bool)>,
    last_work_area: Option<WorkAreaKey>,
}

#[cfg(windows)]
fn os_text_scale_factor() -> f64 {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    let subkey: Vec<u16> = "SOFTWARE\\Microsoft\\Accessibility\0".encode_utf16().collect();
    let value: Vec<u16> = "TextScaleFactor\0".encode_utf16().collect();
    let mut percent: u32 = 0;
    let mut size: u32 = std::mem::size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&mut percent as *mut u32).cast(),
            &mut size,
        )
    };
    if status == 0 && (100..=250).contains(&percent) {
        percent as f64 / 100.0
    } else {
        1.0
    }
}

#[cfg(not(windows))]
fn os_text_scale_factor() -> f64 {
    1.0
}

fn resolve_content_scale(
    inner: PhysicalSize<u32>,
    monitor_scale: f64,
    viewport_width: Option<f64>,
    viewport_height: Option<f64>,
    os_text_scale: f64,
) -> f64 {
    let base = if os_text_scale.is_finite() {
        os_text_scale.clamp(1.0, MAX_CONTENT_SCALE)
    } else {
        1.0
    };
    if !monitor_scale.is_finite() || monitor_scale <= 0.0 || inner.width == 0 || inner.height == 0 {
        return base;
    }
    let sx = viewport_width
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|v| inner.width as f64 / (v * monitor_scale));
    let sy = viewport_height
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|v| inner.height as f64 / (v * monitor_scale));
    let measured = match (sx, sy) {
        (Some(x), Some(y)) => {
            let max_axis = x.max(y);
            if max_axis <= 0.0 || (x - y).abs() / max_axis > AXIS_MISMATCH_TOLERANCE {
                return base;
            }
            (x + y) * 0.5
        }
        (Some(x), None) => x,
        (None, Some(y)) => y,
        (None, None) => return base,
    };
    if !measured.is_finite() {
        return base;
    }
    if (measured - base).abs() < SCALE_SNAP_TOLERANCE {
        base
    } else {
        measured.clamp(1.0, MAX_CONTENT_SCALE)
    }
}

fn work_area_bounds(
    monitor: Option<&tauri::Monitor>,
    window_chrome_logical: Option<(f64, f64)>,
) -> Option<(f64, f64)> {
    let m = monitor?;
    let scale = m.scale_factor().max(1.0);
    let work = m.work_area().size;
    let (chrome_w, chrome_h) = window_chrome_logical.unwrap_or((WORK_AREA_MARGIN, WORK_AREA_MARGIN));
    Some((
        (work.width as f64 / scale - chrome_w.clamp(WORK_AREA_MARGIN, 120.0)).max(MIN_LOGIN_SIZE),
        (work.height as f64 / scale - chrome_h.clamp(WORK_AREA_MARGIN, 120.0)).max(MIN_LOGIN_SIZE),
    ))
}

fn compact_login_size(content_scale: f64, max_logical: Option<(f64, f64)>) -> (u32, u32) {
    let scale = if content_scale.is_finite() {
        content_scale.clamp(1.0, MAX_CONTENT_SCALE)
    } else {
        1.0
    };
    let (max_w, max_h) = max_logical.unwrap_or((1200.0, 800.0));
    let width = (BASE_LOGIN_WIDTH * scale).ceil().min(max_w.max(MIN_LOGIN_SIZE)).max(MIN_LOGIN_SIZE) as u32;
    let height = (BASE_LOGIN_HEIGHT * scale).ceil().min(max_h.max(MIN_LOGIN_SIZE)).max(MIN_LOGIN_SIZE) as u32;
    (width, height)
}

fn clamp_position_to_work_area(
    position: PhysicalPosition<i32>,
    outer_size: PhysicalSize<u32>,
    work_pos: PhysicalPosition<i32>,
    work_size: PhysicalSize<u32>,
) -> PhysicalPosition<i32> {
    let max_x = work_pos.x + work_size.width.saturating_sub(outer_size.width) as i32;
    let max_y = work_pos.y + work_size.height.saturating_sub(outer_size.height) as i32;
    PhysicalPosition::new(
        position.x.min(max_x).max(work_pos.x),
        position.y.min(max_y).max(work_pos.y),
    )
}

fn center_in_work_area(
    outer_size: PhysicalSize<u32>,
    work_pos: PhysicalPosition<i32>,
    work_size: PhysicalSize<u32>,
) -> PhysicalPosition<i32> {
    let x = work_pos.x + (work_size.width.saturating_sub(outer_size.width) / 2) as i32;
    let y = work_pos.y + (work_size.height.saturating_sub(outer_size.height) / 2) as i32;
    clamp_position_to_work_area(PhysicalPosition::new(x, y), outer_size, work_pos, work_size)
}

fn monitor_work_area_key(monitor: Option<&tauri::Monitor>) -> Option<WorkAreaKey> {
    let m = monitor?;
    let area = m.work_area();
    Some(WorkAreaKey {
        x: area.position.x,
        y: area.position.y,
        width: area.size.width,
        height: area.size.height,
        scale_bps: (m.scale_factor().max(0.5) * 100.0).round() as u32,
    })
}

fn window_chrome_logical(
    inner: PhysicalSize<u32>,
    outer: Result<PhysicalSize<u32>, tauri::Error>,
    scale: f64,
) -> Option<(f64, f64)> {
    let outer = outer.ok()?;
    if !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    let dw = outer.width.saturating_sub(inner.width) as f64 / scale;
    let dh = outer.height.saturating_sub(inner.height) as f64 / scale;
    Some((dw + 16.0, dh + 16.0))
}

fn workspace_chrome_logical(
    inner: PhysicalSize<u32>,
    outer: Option<PhysicalSize<u32>>,
    scale: f64,
) -> (f64, f64) {
    let (default_w, default_h) = if cfg!(windows) { (16.0, 40.0) } else { (4.0, 32.0) };
    if !scale.is_finite() || scale <= 0.0 {
        return (default_w, default_h);
    }
    let Some(outer) = outer else {
        return (default_w, default_h);
    };
    let dw = outer.width.saturating_sub(inner.width) as f64 / scale;
    let dh = outer.height.saturating_sub(inner.height) as f64 / scale;
    (
        dw.max(default_w).min(64.0),
        dh.max(default_h).min(120.0),
    )
}

fn workspace_work_area_bounds(
    work_size: PhysicalSize<u32>,
    scale: f64,
    chrome: (f64, f64),
) -> (f64, f64) {
    let scale = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
    let max_w = (work_size.width as f64 / scale - chrome.0 - WORKSPACE_EDGE_PADDING)
        .floor()
        .max(ABS_MIN_WORKSPACE_SIZE);
    let max_h = (work_size.height as f64 / scale - chrome.1 - WORKSPACE_EDGE_PADDING)
        .floor()
        .max(ABS_MIN_WORKSPACE_SIZE);
    (max_w, max_h)
}

fn workspace_min_size(max_inner: (f64, f64)) -> (f64, f64) {
    (
        MIN_WORKSPACE_WIDTH.min(max_inner.0).max(ABS_MIN_WORKSPACE_SIZE),
        MIN_WORKSPACE_HEIGHT.min(max_inner.1).max(ABS_MIN_WORKSPACE_SIZE),
    )
}

fn fit_workspace_size(desired_w: f64, desired_h: f64, max_inner: (f64, f64)) -> (f64, f64) {
    let (min_w, min_h) = workspace_min_size(max_inner);
    let w = desired_w.min(max_inner.0).max(min_w).round();
    let h = desired_h.min(max_inner.1).max(min_h).round();
    (w, h)
}

fn needs_workspace_fit(
    pos: PhysicalPosition<i32>,
    outer: PhysicalSize<u32>,
    work_pos: PhysicalPosition<i32>,
    work_size: PhysicalSize<u32>,
    work_area_changed: bool,
    force: bool,
) -> bool {
    if force || work_area_changed {
        return true;
    }
    let exceeds_work = outer.width > work_size.width || outer.height > work_size.height;
    let titlebar_above_top = pos.y < work_pos.y;
    let completely_off_x = pos.x + outer.width as i32 <= work_pos.x
        || pos.x >= work_pos.x + work_size.width as i32;
    let bottom_clipped_on_compact = pos.y + outer.height as i32 > work_pos.y + work_size.height as i32
        && outer.height + 24 >= work_size.height;
    exceeds_work || titlebar_above_top || completely_off_x || bottom_clipped_on_compact
}

fn estimate_outer_size(
    window: &tauri::Window,
    inner_logical: (f64, f64),
    chrome_logical: (f64, f64),
    scale: f64,
) -> PhysicalSize<u32> {
    let fallback = PhysicalSize::new(
        ((inner_logical.0 + chrome_logical.0) * scale).round().max(1.0) as u32,
        ((inner_logical.1 + chrome_logical.1) * scale).round().max(1.0) as u32,
    );
    match window.outer_size() {
        Ok(outer) if outer.width > 0 && outer.height > 0 => outer,
        _ => fallback,
    }
}

fn apply_workspace_fit(
    window: &tauri::Window,
    last_work_area: Option<WorkAreaKey>,
    force: bool,
    center: bool,
) -> Option<WorkAreaKey> {
    let monitor = window
        .current_monitor()
        .ok()
        .flatten()
        .or_else(|| window.primary_monitor().ok().flatten());
    let Some(m) = monitor else { return last_work_area; };
    let area = m.work_area();
    let work_key = monitor_work_area_key(Some(&m));
    let work_area_changed = work_key.is_some() && last_work_area != work_key;

    let scale = window
        .scale_factor()
        .ok()
        .filter(|s| s.is_finite() && *s > 0.0)
        .unwrap_or_else(|| m.scale_factor().max(1.0));
    let current_inner = window.inner_size().unwrap_or_else(|_| {
        PhysicalSize::new(
            (DEFAULT_WORKSPACE_WIDTH * scale).round() as u32,
            (DEFAULT_WORKSPACE_HEIGHT * scale).round() as u32,
        )
    });
    let current_outer = window.outer_size().ok();
    let chrome = workspace_chrome_logical(current_inner, current_outer, scale);
    let max_inner = workspace_work_area_bounds(area.size, scale, chrome);
    let (min_w, min_h) = workspace_min_size(max_inner);
    let _ = window.set_min_size(Some(tauri::LogicalSize::new(min_w, min_h)));

    if window.is_minimized().unwrap_or(false)
        || window.is_maximized().unwrap_or(false)
        || window.is_fullscreen().unwrap_or(false)
    {
        return work_key;
    }

    let pos = window.outer_position().unwrap_or(area.position);
    let outer = current_outer.unwrap_or_else(|| {
        estimate_outer_size(
            window,
            (current_inner.width as f64 / scale, current_inner.height as f64 / scale),
            chrome,
            scale,
        )
    });
    if !center && !needs_workspace_fit(pos, outer, area.position, area.size, work_area_changed, force) {
        return work_key;
    }

    let desired_w = current_inner.width as f64 / scale;
    let desired_h = current_inner.height as f64 / scale;
    let (target_w, target_h) = fit_workspace_size(desired_w, desired_h, max_inner);
    if (desired_w - target_w).abs() >= 2.0 || (desired_h - target_h).abs() >= 2.0 {
        let _ = window.set_size(tauri::LogicalSize::new(target_w, target_h));
    }

    let new_outer = estimate_outer_size(window, (target_w, target_h), chrome, scale);
    let next_pos = if center {
        center_in_work_area(new_outer, area.position, area.size)
    } else {
        clamp_position_to_work_area(pos, new_outer, area.position, area.size)
    };
    if center || next_pos != pos {
        let _ = window.set_position(next_pos);
    }
    work_key
}

fn apply_compact_refresh(
    window: &tauri::Window,
    prev_compact_size: Option<(u32, u32)>,
) -> Option<(Option<WorkAreaKey>, Option<(u32, u32)>)> {
    let current_inner = window.inner_size().ok()?;
    let current_scale = window.scale_factor().ok()?;
    let monitor = window.current_monitor().ok().flatten();
    let work_key = monitor_work_area_key(monitor.as_ref());
    let chrome = window_chrome_logical(current_inner, window.outer_size(), current_scale);
    let max_logical = work_area_bounds(monitor.as_ref(), chrome);
    let target = compact_login_size(os_text_scale_factor(), max_logical);
    let size_changed = prev_compact_size
        .map(|(w, h)| w.abs_diff(target.0) >= 2 || h.abs_diff(target.1) >= 2)
        .unwrap_or(true);
    let mut next_compact_size = prev_compact_size;
    if size_changed && window.set_size(tauri::LogicalSize::new(target.0 as f64, target.1 as f64)).is_ok() {
        next_compact_size = Some(target);
    }
    if let (Some(m), Ok(pos), Ok(outer)) = (monitor, window.outer_position(), window.outer_size()) {
        let clamped = clamp_position_to_work_area(pos, outer, m.work_area().position, m.work_area().size);
        if clamped != pos {
            let _ = window.set_position(clamped);
        }
    }
    Some((work_key, next_compact_size))
}

fn refresh_window_inner(window: &tauri::Window, force_workspace: bool) {
    let managed = window.app_handle().state::<LoginWindow>();
    let snapshot = {
        let Ok(state) = managed.state.lock() else { return; };
        state.clone()
    };
    let _applying = ApplyingScope::enter(&managed.applying_depth);
    match snapshot.compact {
        Some(true) => {
            if let Some((work_key, next_compact_size)) =
                apply_compact_refresh(window, snapshot.compact_size)
            {
                if let Ok(mut state) = managed.state.lock() {
                    if state.compact == Some(true) {
                        state.last_work_area = work_key;
                        state.compact_size = next_compact_size;
                    }
                }
            }
        }
        Some(false) => {
            let work_key = apply_workspace_fit(window, snapshot.last_work_area, force_workspace, false);
            if let Ok(mut state) = managed.state.lock() {
                if state.compact == Some(false) {
                    state.last_work_area = work_key;
                }
            }
        }
        None => {}
    }
}

pub fn refresh_window(window: &tauri::Window) {
    refresh_window_inner(window, false);
}

/// Queue a main-thread window refresh from `on_window_event`.
///
/// Running asynchronously on the next main-thread turn avoids re-entering
/// AppKit/Win32 window mutation APIs from inside synchronous delegate
/// callbacks (`Focused(true)`, `ScaleFactorChanged`) and skips self-induced
/// events while an explicit resize/reposition is in flight.
pub fn schedule_refresh(app: &AppHandle) {
    let managed = app.state::<LoginWindow>();
    if managed.applying_depth.load(Ordering::Acquire) > 0 {
        return;
    }
    if managed
        .refresh_queued
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let handle = app.clone();
    if app
        .run_on_main_thread(move || {
            let managed = handle.state::<LoginWindow>();
            managed.refresh_queued.store(false, Ordering::Release);
            if managed.applying_depth.load(Ordering::Acquire) > 0 {
                return;
            }
            if let Some(main) = handle.get_webview_window("main") {
                refresh_window(&main.as_ref().window());
            }
        })
        .is_err()
    {
        managed.refresh_queued.store(false, Ordering::Release);
    }
}

pub fn fit_webview_window(window: &WebviewWindow, force: bool) {
    refresh_window_inner(&window.as_ref().window(), force);
}

pub fn refresh_if_monitor_changed(app: &AppHandle) {
    let managed = app.state::<LoginWindow>();
    if managed
        .monitor_check_queued
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let handle = app.clone();
    if app
        .run_on_main_thread(move || {
            let managed = handle.state::<LoginWindow>();
            managed.monitor_check_queued.store(false, Ordering::Release);
            let Some(window) = handle.get_webview_window("main") else { return; };
            if !window.is_visible().unwrap_or(false) || window.is_minimized().unwrap_or(false) {
                return;
            }
            let monitor = window
                .current_monitor()
                .ok()
                .flatten()
                .or_else(|| window.primary_monitor().ok().flatten());
            let key = monitor_work_area_key(monitor.as_ref());
            let changed = {
                let Ok(state) = managed.state.lock() else { return; };
                state.compact.is_some() && key.is_some() && state.last_work_area != key
            };
            if changed {
                fit_webview_window(&window, true);
            }
        })
        .is_err()
    {
        managed.monitor_check_queued.store(false, Ordering::Release);
    }
}

#[tauri::command]
pub fn desktop_set_login_window(
    window: WebviewWindow,
    app: AppHandle,
    compact: bool,
    viewport_width: Option<f64>,
    viewport_height: Option<f64>,
) -> Result<(), String> {
    let supervisor = app.state::<Option<Arc<Supervisor>>>();
    let sup = supervisor.as_ref().ok_or("Daemon unavailable")?;
    let expected = reqwest::Url::parse(&sup.url()).map_err(|e| e.to_string())?;
    if window.label() != "main" || window.url().map_err(|e| e.to_string())?.origin() != expected.origin() {
        return Err("Untrusted login UI origin".into());
    }
    let managed = app.state::<LoginWindow>();
    let mut next_state = managed.state.lock().map_err(|e| e.to_string())?.clone();
    let _applying = ApplyingScope::enter(&managed.applying_depth);
    let changed = next_state.compact != Some(compact);
    if compact {
        // Sample inner size and DPI before leaving fullscreen/maximized state so
        // they still correspond to the viewport dimensions reported by the WebView.
        let current_inner = window.inner_size().map_err(|e| e.to_string())?;
        let current_scale = window.scale_factor().map_err(|e| e.to_string())?;
        if changed {
            if next_state.compact == Some(false) {
                next_state.workspace = Some((
                    current_inner,
                    window.outer_position().map_err(|e| e.to_string())?,
                    window.is_maximized().map_err(|e| e.to_string())?,
                ));
            }
            window.set_fullscreen(false).map_err(|e| e.to_string())?;
            window.unmaximize().map_err(|e| e.to_string())?;
            window.set_min_size(Some(tauri::LogicalSize::new(MIN_LOGIN_SIZE, MIN_LOGIN_SIZE))).map_err(|e| e.to_string())?;
        }
        let monitor = window.current_monitor().ok().flatten();
        next_state.last_work_area = monitor_work_area_key(monitor.as_ref());
        let chrome = window.inner_size().ok()
            .zip(window.scale_factor().ok())
            .and_then(|(inner, scale)| window_chrome_logical(inner, window.outer_size(), scale));
        let max_logical = work_area_bounds(monitor.as_ref(), chrome);
        let content_scale = resolve_content_scale(
            current_inner,
            current_scale,
            viewport_width,
            viewport_height,
            os_text_scale_factor(),
        );
        let target = compact_login_size(content_scale, max_logical);
        let size_changed = next_state.compact_size
            .map(|(w, h)| w.abs_diff(target.0) >= 2 || h.abs_diff(target.1) >= 2)
            .unwrap_or(true);
        if changed || size_changed {
            window.set_size(tauri::LogicalSize::new(target.0 as f64, target.1 as f64)).map_err(|e| e.to_string())?;
            next_state.compact_size = Some(target);
        }
        if changed {
            window.set_resizable(false).map_err(|e| e.to_string())?;
            window.set_maximizable(false).map_err(|e| e.to_string())?;
            if let (Some(m), Ok(outer)) = (monitor, window.outer_size()) {
                let centered = center_in_work_area(outer, m.work_area().position, m.work_area().size);
                window.set_position(centered).map_err(|e| e.to_string())?;
            } else {
                window.center().map_err(|e| e.to_string())?;
            }
        } else if size_changed {
            if let (Some(m), Ok(pos), Ok(outer)) = (monitor, window.outer_position(), window.outer_size()) {
                let clamped = clamp_position_to_work_area(pos, outer, m.work_area().position, m.work_area().size);
                if clamped != pos {
                    window.set_position(clamped).map_err(|e| e.to_string())?;
                }
            }
        }
    } else if changed {
        next_state.compact_size = None;
        window.set_resizable(true).map_err(|e| e.to_string())?;
        window.set_maximizable(true).map_err(|e| e.to_string())?;
        if let Some((size, position, maximized)) = next_state.workspace {
            let monitor = window
                .current_monitor()
                .ok()
                .flatten()
                .or_else(|| window.primary_monitor().ok().flatten());
            let scale = window
                .scale_factor()
                .ok()
                .filter(|s| s.is_finite() && *s > 0.0)
                .unwrap_or(1.0);
            let chrome = workspace_chrome_logical(
                window.inner_size().unwrap_or(size),
                window.outer_size().ok(),
                scale,
            );
            if let Some(m) = monitor {
                let area = m.work_area();
                let max_inner = workspace_work_area_bounds(area.size, scale, chrome);
                let (min_w, min_h) = workspace_min_size(max_inner);
                window.set_min_size(Some(tauri::LogicalSize::new(min_w, min_h))).map_err(|e| e.to_string())?;
                let (w, h) = fit_workspace_size(size.width as f64 / scale, size.height as f64 / scale, max_inner);
                window.set_size(tauri::LogicalSize::new(w, h)).map_err(|e| e.to_string())?;
                let outer = estimate_outer_size(&window.as_ref().window(), (w, h), chrome, scale);
                let clamped = clamp_position_to_work_area(position, outer, area.position, area.size);
                window.set_position(clamped).map_err(|e| e.to_string())?;
                next_state.last_work_area = monitor_work_area_key(Some(&m));
            } else {
                window.set_min_size(Some(tauri::LogicalSize::new(MIN_WORKSPACE_WIDTH, MIN_WORKSPACE_HEIGHT))).map_err(|e| e.to_string())?;
                window.set_size(size).map_err(|e| e.to_string())?;
                window.set_position(position).map_err(|e| e.to_string())?;
            }
            if maximized { window.maximize().map_err(|e| e.to_string())?; }
        } else {
            let monitor = window
                .current_monitor()
                .ok()
                .flatten()
                .or_else(|| window.primary_monitor().ok().flatten());
            let scale = window
                .scale_factor()
                .ok()
                .filter(|s| s.is_finite() && *s > 0.0)
                .unwrap_or(1.0);
            let chrome = workspace_chrome_logical(
                window.inner_size().unwrap_or_else(|_| PhysicalSize::new(420, 600)),
                window.outer_size().ok(),
                scale,
            );
            if let Some(m) = monitor {
                let area = m.work_area();
                let max_inner = workspace_work_area_bounds(area.size, scale, chrome);
                let (min_w, min_h) = workspace_min_size(max_inner);
                window.set_min_size(Some(tauri::LogicalSize::new(min_w, min_h))).map_err(|e| e.to_string())?;
                let (w, h) = fit_workspace_size(DEFAULT_WORKSPACE_WIDTH, DEFAULT_WORKSPACE_HEIGHT, max_inner);
                window.set_size(tauri::LogicalSize::new(w, h)).map_err(|e| e.to_string())?;
                let outer = estimate_outer_size(&window.as_ref().window(), (w, h), chrome, scale);
                let centered = center_in_work_area(outer, area.position, area.size);
                window.set_position(centered).map_err(|e| e.to_string())?;
                next_state.last_work_area = monitor_work_area_key(Some(&m));
            } else {
                window.set_min_size(Some(tauri::LogicalSize::new(MIN_WORKSPACE_WIDTH, MIN_WORKSPACE_HEIGHT))).map_err(|e| e.to_string())?;
                window.set_size(tauri::LogicalSize::new(DEFAULT_WORKSPACE_WIDTH, DEFAULT_WORKSPACE_HEIGHT)).map_err(|e| e.to_string())?;
                window.center().map_err(|e| e.to_string())?;
            }
        }
    } else {
        next_state.last_work_area =
            apply_workspace_fit(&window.as_ref().window(), next_state.last_work_area, false, false);
    }
    next_state.compact = Some(compact);
    let mut state = managed.state.lock().map_err(|e| e.to_string())?;
    *state = next_state;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn work_max(w: f64, h: f64) -> Option<(f64, f64)> {
        Some(((w - WORK_AREA_MARGIN).max(MIN_LOGIN_SIZE), (h - WORK_AREA_MARGIN).max(MIN_LOGIN_SIZE)))
    }

    #[test]
    fn normal_text_scale_keeps_exact_base_size() {
        let scale = resolve_content_scale(PhysicalSize::new(475, 638), 1.25, Some(380.0), Some(510.0), 1.0);
        assert_eq!(scale, 1.0);
        assert_eq!(compact_login_size(scale, work_max(1536.0, 825.0)), (380, 510));
    }

    #[test]
    fn enlarged_windows_text_scale_expands_login_window() {
        // 150% Windows text scaling on 100% DPI: 420x600 initial window yields 280x400 viewport.
        let scale = resolve_content_scale(PhysicalSize::new(420, 600), 1.0, Some(280.0), Some(400.0), 1.5);
        assert_eq!(scale, 1.5);
        assert_eq!(compact_login_size(scale, work_max(1920.0, 1032.0)), (570, 765));

        // 125% Windows text scaling on 125% DPI: 525x750 physical yields 336x480 viewport.
        let scale_125 = resolve_content_scale(PhysicalSize::new(525, 750), 1.25, Some(336.0), Some(480.0), 1.25);
        assert_eq!(scale_125, 1.25);
        assert_eq!(compact_login_size(scale_125, work_max(1536.0, 825.0)), (475, 638));
    }

    #[test]
    fn missing_viewport_falls_back_to_os_text_scale() {
        let scale = resolve_content_scale(PhysicalSize::new(420, 600), 1.0, None, None, 1.5);
        assert_eq!(scale, 1.5);
        assert_eq!(compact_login_size(scale, work_max(1920.0, 1032.0)), (570, 765));
    }

    #[test]
    fn mismatched_axes_from_transition_fall_back_to_os_text_scale() {
        let scale = resolve_content_scale(PhysicalSize::new(1100, 720), 1.0, Some(380.0), Some(510.0), 1.25);
        assert_eq!(scale, 1.25);
    }

    #[test]
    fn webview_zoom_beyond_os_text_scale_is_respected() {
        let scale = resolve_content_scale(PhysicalSize::new(420, 600), 1.0, Some(336.0), Some(480.0), 1.0);
        assert!((scale - 1.25).abs() < 1e-6);
        assert_eq!(compact_login_size(scale, work_max(1920.0, 1032.0)), (475, 638));
    }

    #[test]
    fn oversized_scale_clamps_to_monitor_work_area() {
        assert_eq!(compact_login_size(2.25, work_max(1280.0, 688.0)), (855, 640));
        assert_eq!(compact_login_size(2.25, work_max(700.0, 600.0)), (652, 552));
    }

    #[test]
    fn clamp_position_keeps_enlarged_window_inside_work_area() {
        let clamped = clamp_position_to_work_area(
            PhysicalPosition::new(1400, 600),
            PhysicalSize::new(600, 800),
            PhysicalPosition::new(0, 0),
            PhysicalSize::new(1920, 1032),
        );
        assert_eq!(clamped, PhysicalPosition::new(1320, 232));
    }

    #[test]
    fn os_text_scale_factor_stays_within_expected_bounds() {
        let scale = os_text_scale_factor();
        assert!((1.0..=MAX_CONTENT_SCALE).contains(&scale), "unexpected scale: {scale}");
    }

    #[test]
    fn workspace_fits_1280x720_rdp_work_area_without_clipping_titlebar_or_taskbar() {
        // 1280x720 phone RDP with 40px taskbar -> work area 1280x680, Windows frame 16x40.
        let chrome = workspace_chrome_logical(
            PhysicalSize::new(420, 600),
            Some(PhysicalSize::new(436, 639)),
            1.0,
        );
        let max_inner = workspace_work_area_bounds(PhysicalSize::new(1280, 680), 1.0, chrome);
        let expected_h = if cfg!(windows) { 632.0 } else { 633.0 };
        assert_eq!(max_inner, (1256.0, expected_h));
        let (w, h) = fit_workspace_size(DEFAULT_WORKSPACE_WIDTH, DEFAULT_WORKSPACE_HEIGHT, max_inner);
        assert_eq!((w, h), (1100.0, expected_h));
        let outer = PhysicalSize::new((w + chrome.0) as u32, (h + chrome.1) as u32);
        assert!(outer.width <= 1280 && outer.height <= 680);
        let pos = center_in_work_area(outer, PhysicalPosition::new(0, 0), PhysicalSize::new(1280, 680));
        assert!(pos.y >= 0, "titlebar clipped above top: {pos:?}");
        assert!(pos.y + outer.height as i32 <= 680, "bottom clipped behind taskbar: {pos:?}");
    }

    #[test]
    fn workspace_keeps_default_1100x720_on_full_hd_desktop() {
        let chrome = workspace_chrome_logical(
            PhysicalSize::new(1100, 720),
            Some(PhysicalSize::new(1116, 760)),
            1.0,
        );
        let max_inner = workspace_work_area_bounds(PhysicalSize::new(1920, 1040), 1.0, chrome);
        assert_eq!(workspace_min_size(max_inner), (880.0, 560.0));
        assert_eq!(
            fit_workspace_size(DEFAULT_WORKSPACE_WIDTH, DEFAULT_WORKSPACE_HEIGHT, max_inner),
            (1100.0, 720.0),
        );
    }

    #[test]
    fn workspace_shrinks_min_size_and_window_for_economy_and_portrait_rdp() {
        // 960x540 Economy RDP -> work area 960x500
        let max_econ = workspace_work_area_bounds(PhysicalSize::new(960, 500), 1.0, (16.0, 40.0));
        assert_eq!(workspace_min_size(max_econ), (880.0, 452.0));
        assert_eq!(
            fit_workspace_size(DEFAULT_WORKSPACE_WIDTH, DEFAULT_WORKSPACE_HEIGHT, max_econ),
            (936.0, 452.0),
        );

        // 720x1280 Portrait RDP -> work area 720x1240
        let max_portrait = workspace_work_area_bounds(PhysicalSize::new(720, 1240), 1.0, (16.0, 40.0));
        assert_eq!(workspace_min_size(max_portrait), (696.0, 560.0));
        assert_eq!(
            fit_workspace_size(DEFAULT_WORKSPACE_WIDTH, DEFAULT_WORKSPACE_HEIGHT, max_portrait),
            (696.0, 720.0),
        );
    }

    #[test]
    fn needs_workspace_fit_respects_normal_desktop_position_but_catches_clipping() {
        // Normal window on 1920x1040 work area: leave user placement untouched.
        assert!(!needs_workspace_fit(
            PhysicalPosition::new(200, 120),
            PhysicalSize::new(1116, 760),
            PhysicalPosition::new(0, 0),
            PhysicalSize::new(1920, 1040),
            false,
            false,
        ));
        // Titlebar above work area top (y < 0): must clamp.
        assert!(needs_workspace_fit(
            PhysicalPosition::new(82, -19),
            PhysicalSize::new(1116, 759),
            PhysicalPosition::new(0, 0),
            PhysicalSize::new(1280, 680),
            false,
            false,
        ));
        // Monitor work area shrank (e.g. RDP connected): must refit.
        assert!(needs_workspace_fit(
            PhysicalPosition::new(200, 120),
            PhysicalSize::new(1116, 760),
            PhysicalPosition::new(0, 0),
            PhysicalSize::new(1280, 680),
            true,
            false,
        ));
    }

    #[test]
    fn applying_scope_tracks_nested_depth_and_resets_on_drop() {
        let depth = AtomicUsize::new(0);
        assert_eq!(depth.load(Ordering::Acquire), 0);
        {
            let _outer = ApplyingScope::enter(&depth);
            assert_eq!(depth.load(Ordering::Acquire), 1);
            {
                let _inner = ApplyingScope::enter(&depth);
                assert_eq!(depth.load(Ordering::Acquire), 2);
            }
            assert_eq!(depth.load(Ordering::Acquire), 1);
        }
        assert_eq!(depth.load(Ordering::Acquire), 0);
    }
}
