use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex,
};

use serde::Deserialize;
use serde_json::{json, Value};
use tauri::{
    ipc::Response, Manager, State, Theme, WebviewUrl, WebviewWindow, WebviewWindowBuilder,
};

use crate::rdp_workspace::Bridge;
use tauri_plugin_clipboard_manager::ClipboardExt;

pub const LABEL: &str = "ssh-session-workspace";
pub const LOGIN_DISPLAY_PREFIX: &str = "remote-display ";

#[derive(Clone, Copy)]
pub struct LoginDisplay(i32, i32);

impl LoginDisplay {
    pub fn parse(value: &str) -> Option<Self> {
        let (x, y) = value.split_once(' ')?;
        Some(Self(x.parse().ok()?, y.parse().ok()?))
    }
}

#[derive(Default)]
pub struct Workspace {
    opening: tokio::sync::Mutex<()>,
    state: Arc<Mutex<WorkspaceState>>,
    generation: AtomicU64,
}

#[cfg(target_os = "macos")]
extern "C" {
    fn calabi_macos_minimize_window(ns_window: *mut std::ffi::c_void);
    fn calabi_macos_minimize_in_transition(ns_window: *mut std::ffi::c_void) -> bool;
    fn calabi_macos_show_workspace(ns_window: *mut std::ffi::c_void, enter_fullscreen: bool);
}

/// Shows and activates the remote workspace window, optionally entering full screen.
/// On macOS, uses AppKit directly so `NSApp` activates after the separate login helper exits and
/// `toggleFullScreen:` runs on the next main-loop turn after the window is visible on screen.
pub fn show_and_activate(window: &WebviewWindow, enter_fullscreen: bool) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let win = window.clone();
        window
            .run_on_main_thread(move || {
                if let Ok(ns) = win.ns_window() {
                    unsafe { calabi_macos_show_workspace(ns, enter_fullscreen) };
                }
            })
            .map_err(|error| error.to_string())?;
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        window
            .show()
            .and_then(|_| window.unminimize())
            .map_err(|error| error.to_string())?;
        if enter_fullscreen && !window.is_fullscreen().unwrap_or(false) {
            let _ = window.set_fullscreen(true);
        }
        let _ = window.set_focus();
        Ok(())
    }
}

/// Moves a hidden workspace window onto the monitor containing `display`, centered within its work
/// area, so that entering full screen happens on the same screen as the login dialog.
async fn move_to_login_display(window: &WebviewWindow, display: LoginDisplay) {
    let LoginDisplay(x, y) = display;
    let (send, receive) = tokio::sync::oneshot::channel();
    let handle = window.app_handle().clone();
    let _ = window.app_handle().run_on_main_thread(move || {
        let _ = send.send(handle.monitor_from_point(f64::from(x), f64::from(y)).ok().flatten());
    });
    let Some(monitor) = receive.await.ok().flatten() else {
        return;
    };
    let work = monitor.work_area();
    let scale = monitor.scale_factor();
    let (w, h) = match window.outer_size() {
        Ok(size) if size.width > 0 && size.height > 0 => (f64::from(size.width), f64::from(size.height)),
        _ => (1024.0 * scale, 640.0 * scale),
    };
    let px = f64::from(work.position.x) + ((f64::from(work.size.width) - w) / 2.0).max(0.0);
    let py = f64::from(work.position.y) + ((f64::from(work.size.height) - h) / 2.0).max(0.0);
    let _ = window.set_position(tauri::PhysicalPosition::new(px.round() as i32, py.round() as i32));
}

#[derive(Default)]
struct WorkspaceState {
    generation: u64,
    close_requested: Option<std::time::Instant>,
    url: Option<reqwest::Url>,
    active: Option<String>,
    sessions: Vec<Entry>,
    pending_mac_display: Option<LoginDisplay>,
    #[cfg(any(windows, all(target_os = "macos", feature = "rdp-native-macos")))]
    native_rdp: bool,
}

impl WorkspaceState {
    fn active_rdp(&self) -> Option<Arc<Bridge>> {
        self.sessions
            .iter()
            .find(|entry| Some(entry.id.as_str()) == self.active.as_deref())
            .and_then(|entry| entry.rdp.clone())
    }

    /// The active remote desktop's chosen size and scale (None: follow the window).
    fn active_display(&self) -> (Option<(u16, u16)>, Option<i16>) {
        self.sessions
            .iter()
            .find(|entry| Some(entry.id.as_str()) == self.active.as_deref())
            .map_or((None, None), |entry| (entry.resolution, entry.scale))
    }

    fn native_rdp(&self) -> bool {
        #[cfg(any(windows, all(target_os = "macos", feature = "rdp-native-macos")))]
        return self.native_rdp;
        #[cfg(not(any(windows, all(target_os = "macos", feature = "rdp-native-macos"))))]
        false
    }
}

struct Entry {
    id: String,
    name: String,
    rdp: Option<Arc<Bridge>>,
    /// The Mac this session controls. A Mac session lives
    /// in the page (its WebSocket and decoder), so there is nothing to stop here.
    mac: Option<String>,
    /// The Windows PC this native video session controls.
    /// Like a Mac session, its WebSocket and WebCodecs decoder live in the workspace page.
    win_native: Option<String>,
    /// A remote desktop's chosen size. None: it follows the
    /// window. The picture is fitted to the window either way.
    resolution: Option<(u16, u16)>,
    /// A remote desktop's chosen scale in percent (the size of text and icons, like Windows' own
    /// setting); the whole picture stays in view. None: it follows the window's own scale.
    scale: Option<i16>,
    /// The shape of a video session's picture, which the window keeps (window_aspect.rs).
    aspect: Option<(u32, u32)>,
}

impl Entry {
    fn protocol(&self) -> &'static str {
        if self.rdp.is_some() {
            "rdp"
        } else if self.mac.is_some() {
            "mac"
        } else if self.win_native.is_some() {
            "win_native"
        } else {
            "ssh"
        }
    }

    fn native_peer(&self) -> Option<&str> {
        self.mac.as_deref().or(self.win_native.as_deref())
    }

    fn stop(&self, app: &tauri::AppHandle) {
        if let Some(rdp) = &self.rdp {
            rdp.stop();
        } else if self.mac.is_some() {
            #[cfg(any(windows, target_os = "macos"))]
            tauri::async_runtime::spawn(crate::mac_login::close());
        } else if self.win_native.is_some() {
            // The page owns the WebSocket; only a sign-in window may still be open.
            #[cfg(any(windows, target_os = "macos"))]
            tauri::async_runtime::spawn(async {
                if crate::mac_login::for_windows().await {
                    crate::mac_login::close().await;
                }
            });
        } else {
            crate::ssh::remove_session(&app.state::<crate::ssh::Windows>(), &self.id);
        }
    }
}

/// The sizes a remote desktop can be set to (every one fits the helper's 4096-pixel limit).
/// The scales a remote desktop can be set to, in percent.
const SCALES: [u16; 5] = [100, 125, 150, 175, 200];

/// A size a remote desktop can be set to: what the helper accepts (4096 pixels a side, 32 million in all).
/// The page lists the sizes that make sense for the screen it is on.
fn resolution_ok(width: u16, height: u16) -> bool {
    (640..=4096).contains(&width) && (480..=4096).contains(&height) && u64::from(width) * u64::from(height) <= 32 * 1024 * 1024
}

/// The window's size in the units the helper wants, its scale (percent) and whether it is full screen.
#[cfg(any(windows, target_os = "macos"))]
fn window_viewport(window: &WebviewWindow) -> Option<(u16, u16, i16, bool)> {
    let (Ok(size), Ok(scale), Ok(fullscreen)) = (
        window.inner_size(),
        window.scale_factor(),
        window.is_fullscreen(),
    ) else {
        return None;
    };
    if !scale.is_finite() || scale < 1.0 {
        return None;
    }
    #[cfg(target_os = "macos")]
    let (width, height) = {
        let logical = size.to_logical::<f64>(scale);
        (logical.width.round() as u32, logical.height.round() as u32)
    };
    #[cfg(windows)]
    let (width, height) = (size.width, size.height);
    let (Ok(width), Ok(height)) = (u16::try_from(width), u16::try_from(height)) else {
        return None;
    };
    if width == 0 || height == 0 {
        return None;
    }
    Some((
        width,
        height,
        (scale * 100.0).round().clamp(100.0, 500.0) as i16,
        fullscreen,
    ))
}

#[cfg(any(windows, target_os = "macos"))]
fn sync_rdp_viewport(window: &WebviewWindow) {
    if window.is_minimized().unwrap_or(false) || !window.is_visible().unwrap_or(true) {
        return;
    }
    #[cfg(target_os = "macos")]
    if let Ok(ns) = window.ns_window() {
        if unsafe { calabi_macos_minimize_in_transition(ns) } {
            return;
        }
    }
    let workspace = window.state::<Workspace>();
    let (rdp, (resolution, scale)) = {
        let state = workspace.state.lock().unwrap();
        (state.active_rdp(), state.active_display())
    };
    let Some(rdp) = rdp else { return };
    apply_display(&rdp, window, resolution, scale);
}

/// Tells the remote desktop its size and scale: the window's own, unless a size or scale was chosen.
#[cfg(any(windows, target_os = "macos"))]
fn apply_display(rdp: &Bridge, window: &WebviewWindow, resolution: Option<(u16, u16)>, scale: Option<i16>) {
    let viewport = window_viewport(window);
    if resolution.is_none() && scale.is_none() {
        if let Some((width, height, scale, fullscreen)) = viewport {
            rdp.resize(width, height, scale, fullscreen);
        }
        return;
    }
    // A chosen size or scale goes out as a plain layout; the picture is fitted to the window either way.
    let Some((vw, vh, vscale, _)) = viewport else { return };
    // The pixels the remote desktop gets: the chosen size, else the window's own (physical pixels).
    #[cfg(windows)]
    let own = (u32::from(vw), u32::from(vh));
    // The macOS helper takes points and multiplies them by the scale to get pixels.
    #[cfg(target_os = "macos")]
    let own = (u32::from(vw) * vscale as u32 / 100, u32::from(vh) * vscale as u32 / 100);
    let (pw, ph) = resolution.map_or(own, |(w, h)| (u32::from(w), u32::from(h)));
    let scale = scale.unwrap_or(vscale).clamp(100, 500);
    #[cfg(windows)]
    let (width, height) = (pw, ph);
    #[cfg(target_os = "macos")]
    let (width, height) = (pw * 100 / scale as u32, ph * 100 / scale as u32);
    let (Ok(width), Ok(height)) = (u16::try_from(width), u16::try_from(height)) else { return };
    let _ = rdp.input(12, width, height, scale);
}

pub fn sync_viewport(window: &WebviewWindow) {
    #[cfg(any(windows, target_os = "macos"))]
    sync_rdp_viewport(window);
    #[cfg(not(any(windows, target_os = "macos")))]
    let _ = window;
}

pub fn url(mut url: reqwest::Url) -> reqwest::Url {
    url.set_fragment(Some("/ssh-session"));
    url
}

pub async fn add(
    app: &tauri::AppHandle,
    url: reqwest::Url,
    id: &str,
    name: &str,
    rdp: Option<Arc<Bridge>>,
    login_display: Option<LoginDisplay>,
) -> Result<WebviewWindow, String> {
    add_entry(app, url, id, name, rdp, None, None, login_display).await
}

/// Adds a Mac session. The window stays hidden (when it is new) and the session is not brought to the
/// front until the page says the login has worked (`mac_ready`), so no half-made desktop shows.
pub async fn add_mac(
    app: &tauri::AppHandle,
    url: reqwest::Url,
    id: &str,
    name: &str,
    peer: &str,
) -> Result<WebviewWindow, String> {
    add_entry(app, url, id, name, None, Some(peer.to_string()), None, None).await
}

/// Adds a native Windows remote-control session. The session renders in the shared remote workspace
/// and signals `mac_ready` once mounted to bring the window to the front.
pub async fn add_win_native(
    app: &tauri::AppHandle,
    url: reqwest::Url,
    id: &str,
    name: &str,
    peer: &str,
) -> Result<WebviewWindow, String> {
    add_entry(app, url, id, name, None, None, Some(peer.to_string()), None).await
}

/// The peer of the Mac session `id`, if there is one.
pub fn mac_peer(app: &tauri::AppHandle, id: &str) -> Option<String> {
    let workspace = app.state::<Workspace>();
    let state = workspace.state.lock().unwrap();
    state
        .sessions
        .iter()
        .find(|entry| entry.id == id)
        .and_then(|entry| entry.mac.clone())
}

/// The peer of a native video session (`mac` or `win_native`), if there is one.
pub fn native_peer(app: &tauri::AppHandle, id: &str) -> Option<String> {
    let workspace = app.state::<Workspace>();
    let state = workspace.state.lock().unwrap();
    state
        .sessions
        .iter()
        .find(|entry| entry.id == id)
        .and_then(|entry| entry.native_peer().map(str::to_string))
}

/// The id of the open Mac session, and the Mac it controls.
pub fn open_mac(app: &tauri::AppHandle) -> Option<(String, String)> {
    let workspace = app.state::<Workspace>();
    let state = workspace.state.lock().unwrap();
    state
        .sessions
        .iter()
        .find_map(|entry| entry.mac.clone().map(|peer| (entry.id.clone(), peer)))
}

/// The id of the open native Windows session, and the PC it controls.
pub fn open_win_native(app: &tauri::AppHandle) -> Option<(String, String)> {
    let workspace = app.state::<Workspace>();
    let state = workspace.state.lock().unwrap();
    state
        .sessions
        .iter()
        .find_map(|entry| entry.win_native.clone().map(|peer| (entry.id.clone(), peer)))
}

async fn add_entry(
    app: &tauri::AppHandle,
    url: reqwest::Url,
    id: &str,
    name: &str,
    rdp: Option<Arc<Bridge>>,
    mac: Option<String>,
    win_native: Option<String>,
    login_display: Option<LoginDisplay>,
) -> Result<WebviewWindow, String> {
    let workspace = app.state::<Workspace>();
    let _opening = workspace.opening.lock().await;
    let window = if let Some(window) = app.get_webview_window(LABEL) {
        if workspace.state.lock().unwrap().url.as_ref() != Some(&url) {
            return Err("Remote workspace origin changed".into());
        }
        window
    } else {
        let monitor = if let Some(LoginDisplay(x, y)) = login_display {
            let (send, receive) = tokio::sync::oneshot::channel();
            let handle = app.clone();
            // The monitor's work area and scale query AppKit on macOS.
            let _ = app.run_on_main_thread(move || {
                let _ = send.send(handle.monitor_from_point(f64::from(x), f64::from(y)).ok().flatten());
            });
            receive.await.ok().flatten()
        } else {
            None
        };
        let (mut width, mut height) = (1024.0_f64, 640.0_f64);
        if let Some(monitor) = &monitor {
            let work = monitor
                .work_area()
                .size
                .to_logical::<f64>(monitor.scale_factor());
            width = width.min((work.width - 32.0).max(480.0));
            height = height.min((work.height - 48.0).max(320.0));
        }
        // Windows logical origins can overlap on mixed-DPI screens. Move the
        // hidden window in physical pixels before requesting fullscreen.
        let place_after_build = cfg!(windows) && monitor.is_some();
        let position = monitor.map(|monitor| {
            let work = monitor.work_area();
            let scale = monitor.scale_factor();
            let x = f64::from(work.position.x)
                + ((f64::from(work.size.width) - width * scale) / 2.0).max(0.0);
            let y = f64::from(work.position.y)
                + ((f64::from(work.size.height) - height * scale) / 2.0).max(0.0);
            (x, y, scale)
        });
        // Open RDP sessions fullscreen on build; Mac sessions stay hidden during sign-in and
        // enter fullscreen on the login dialog's monitor once credentials are submitted / ready.
        let start_fullscreen = rdp.is_some();
        let build = |alpha| {
            let allowed = url.clone();
            let builder = WebviewWindowBuilder::new(app, LABEL, WebviewUrl::External(url.clone()))
                .title("Calabi")
                .inner_size(width, height)
                .min_inner_size(480.0, 320.0)
                .fullscreen(start_fullscreen && !place_after_build)
                .theme(Some(Theme::Dark))
                .background_color(tauri::window::Color(8, 12, 22, alpha))
                .visible(false)
                // The session connects while the window is still hidden behind its sign-in window.
                .background_throttling(tauri::utils::config::BackgroundThrottlingPolicy::Disabled)
                .user_agent(&crate::desktop_user_agent())
                .on_navigation(move |next| next == &allowed)
                .on_new_window(|_, _| tauri::webview::NewWindowResponse::Deny);
            let builder = match position {
                Some((x, y, scale)) if !place_after_build => builder.position(x / scale, y / scale),
                _ => builder,
            };
            #[cfg(all(target_os = "macos", feature = "rdp-native-macos"))]
            let builder = builder
                .transparent(true)
                .background_color(tauri::window::Color(0, 0, 0, 0));
            builder.build().map_err(|error| error.to_string())
        };
        #[cfg(windows)]
        let (window, native_requested) = if std::env::args_os().any(|arg| arg == "--rdp-canvas-renderer") {
            (build(255)?, false)
        } else {
            match build(0) {
                Ok(window) => (window, true),
                Err(error) => {
                    log::warn!("rdp_render transparent workspace unavailable; using canvas: {error}");
                    (build(255)?, false)
                }
            }
        };
        #[cfg(not(windows))]
        let window = build(255)?;
        if let Some((x, y, scale)) = position.filter(|_| place_after_build) {
            let _ = window.set_position(tauri::PhysicalPosition::new(
                x.round() as i32,
                y.round() as i32,
            ));
            let _ = window.set_size(
                tauri::LogicalSize::new(width, height).to_physical::<u32>(scale),
            );
            if start_fullscreen {
                let _ = window.set_fullscreen(true);
            }
        }
        let app = app.clone();
        let generation = workspace.generation.fetch_add(1, Ordering::Relaxed) + 1;
        workspace.state.lock().unwrap().generation = generation;
        window.on_window_event(move |event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let workspace = app.state::<Workspace>();
                let mut state = workspace.state.lock().unwrap();
                if state.generation == generation && state.sessions.iter().any(|s| s.win_native.is_some()) {
                    // Let the existing authorized snapshot loop drain privacy sessions.
                    // A second close after the deadline still works if the WebView hung.
                    let start = state.close_requested.get_or_insert_with(std::time::Instant::now);
                    if start.elapsed() < std::time::Duration::from_secs(10) {
                        api.prevent_close();
                    }
                }
            }
            #[cfg(any(windows, target_os = "macos"))]
            if matches!(
                event,
                tauri::WindowEvent::Resized(_)
                    | tauri::WindowEvent::ScaleFactorChanged { .. }
                    | tauri::WindowEvent::Focused(true)
            ) {
                if let Some(window) = app.get_webview_window(LABEL) {
                    sync_rdp_viewport(&window);
                }
            }
            if matches!(event, tauri::WindowEvent::Destroyed) {
                let workspace = app.state::<Workspace>();
                let previous = {
                    let mut state = workspace.state.lock().unwrap();
                    if state.generation != generation {
                        return;
                    }
                    std::mem::take(&mut *state)
                };
                for entry in previous.sessions {
                    entry.stop(&app);
                }
                #[cfg(any(windows, target_os = "macos"))]
                tauri::async_runtime::spawn(crate::mac_login::close());
            }
        });
        #[cfg(all(target_os = "macos", feature = "rdp-native-macos"))]
        {
            let state = Arc::clone(&workspace.state);
            let attached = crate::macos_rdp_view::attach(&window, move || {
                let state = state.lock().unwrap();
                if state.generation != generation {
                    return None;
                }
                state.active_rdp()
            })
            .await;
            let mut state = workspace.state.lock().unwrap();
            if state.generation == generation {
                state.native_rdp = attached;
            }
            if attached {
                log::info!("rdp_render native view attached");
            } else {
                log::warn!("rdp_render native view unavailable; using canvas");
            }
        }
        #[cfg(windows)]
        if native_requested {
            let state = Arc::clone(&workspace.state);
            let attached = crate::windows_rdp_view::attach(&window, move || {
                let state = state.lock().unwrap();
                if state.generation != generation {
                    return None;
                }
                state.active_rdp()
            })
            .await;
            let mut state = workspace.state.lock().unwrap();
            if state.generation == generation {
                state.native_rdp = attached;
            }
            if attached {
                log::info!("rdp_render native view attached (Win32 GDI)");
            } else {
                let _ = window.set_background_color(Some(tauri::window::Color(8, 12, 22, 255)));
                log::warn!("rdp_render native view unavailable; using canvas");
            }
        }
        window
    };
    {
        let mut state = workspace.state.lock().unwrap();
        state.close_requested = None;
        state.url = Some(url);
        let is_native = mac.is_some() || win_native.is_some();
        state.sessions.push(Entry {
            id: id.into(),
            name: name.into(),
            rdp,
            mac,
            win_native,
            resolution: None,
            scale: None,
            aspect: None,
        });
        if is_native {
            return Ok(window);
        }
    }
    if let Err(error) = select(&window, id) {
        let _ = remove_inner(app, &workspace, id);
        return Err(error);
    }
    Ok(window)
}

pub fn select(window: &WebviewWindow, id: &str) -> Result<(), String> {
    let workspace = window.state::<Workspace>();
    let name = {
        let mut state = workspace.state.lock().unwrap();
        let entry = state
            .sessions
            .iter()
            .find(|entry| entry.id == id)
            .ok_or("Unknown remote session")?;
        let name = entry.name.clone();
        if state.active.as_deref() != Some(id) {
            if let Some(previous) = state
                .sessions
                .iter()
                .find(|entry| Some(entry.id.as_str()) == state.active.as_deref())
                .and_then(|entry| entry.rdp.as_ref())
            {
                previous.select(false)?;
            }
            state.active = None;
            if let Some(next) = state
                .sessions
                .iter()
                .find(|entry| entry.id == id)
                .and_then(|entry| entry.rdp.as_ref())
            {
                next.select(true)?;
            }
            state.active = Some(id.into());
        }
        name
    };
    let _ = window.set_title(&format!("Calabi · {name}"));
    apply_aspect(window);
    #[cfg(any(windows, target_os = "macos"))]
    sync_rdp_viewport(window);
    Ok(())
}

pub async fn remove(app: &tauri::AppHandle, id: &str) -> Result<(), String> {
    let workspace = app.state::<Workspace>();
    let _opening = workspace.opening.lock().await;
    remove_inner(app, &workspace, id)
}

/// The window takes the shape of the session in front, if that one has a picture shape.
fn apply_aspect(window: &WebviewWindow) {
    let workspace = window.state::<Workspace>();
    let aspect = {
        let state = workspace.state.lock().unwrap();
        state
            .sessions
            .iter()
            .find(|entry| Some(entry.id.as_str()) == state.active.as_deref())
            .and_then(|entry| entry.aspect)
    };
    crate::window_aspect::apply(window, aspect);
}

fn remove_inner(app: &tauri::AppHandle, workspace: &Workspace, id: &str) -> Result<(), String> {
    let (entry, next) = {
        let mut state = workspace.state.lock().unwrap();
        let Some(index) = state.sessions.iter().position(|entry| entry.id == id) else {
            return Ok(());
        };
        let entry = state.sessions.remove(index);
        crate::mac_files::forget(id);
        if let Some(offer) = crate::mac_files::take_paste(id) {
            // Files copied on that Mac can no longer be read: withdraw them from the local paste host.
            #[cfg(windows)]
            {
                let agent = app.state::<std::sync::Arc<crate::files::FileAgent>>().inner().clone();
                tauri::async_runtime::spawn(async move {
                    let _ = agent.call(json!({"action":"mac_paste","mac_paste":{"op":"clear","offer":offer}})).await;
                });
            }
            #[cfg(target_os = "macos")]
            {
                tauri::async_runtime::spawn_blocking(move || {
                    let _ = crate::mac_paste_macos::clear(&offer);
                });
            }
        }
        let next = if state.active.as_deref() == Some(id) || state.active.is_none() {
            state.active = None;
            state
                .sessions
                .get(index)
                .or_else(|| state.sessions.last())
                .map(|entry| entry.id.clone())
        } else {
            state.active.clone()
        };
        (entry, next)
    };
    entry.stop(app);
    if let Some(window) = app.get_webview_window(LABEL) {
        if let Some(next) = next {
            select(&window, &next)?;
        } else {
            workspace.state.lock().unwrap().url = None;
            window.destroy().map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

pub fn active(window: &WebviewWindow, id: &str) -> bool {
    window
        .state::<Workspace>()
        .state
        .lock()
        .unwrap()
        .active
        .as_deref()
        == Some(id)
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    Snapshot,
    FinishClose { generation: u64 },
    Minimize,
    Select {
        id: String,
    },
    Fullscreen {
        enabled: Option<bool>,
    },
    Close {
        id: String,
    },
    RdpInput {
        id: String,
        kind: u16,
        a: u16,
        b: u16,
        delta: i16,
    },
    RdpCanvasStats {
        id: String,
        width: u32,
        height: u32,
        elapsed_ms: u32,
        received: u32,
        submitted: u32,
        max_gap_ms: u32,
    },
    RdpStats {
        id: String,
    },
    /// The Mac session's login has worked: bring it to the front and show the window.
    MacReady {
        id: String,
    },
    /// The Mac sign-in dialog (the RDP helper's own window, see mac_login.rs).
    MacLoginOpen {
        id: String,
        name: Option<String>,
        account: Option<String>,
    },
    MacLoginNext,
    /// The shape of a video session's picture, which the windowed window keeps; neither frees it.
    AspectLock {
        id: String,
        width: Option<u32>,
        height: Option<u32>,
    },
    /// A remote desktop's scale in percent (one of the list below), or none to follow the window.
    RdpScale { id: String, scale: Option<u16> },
    /// A remote desktop's size: a width and height from the list below, or neither to follow the window.
    RdpResolution {
        id: String,
        width: Option<u16>,
        height: Option<u16>,
    },
    /// The Mac login worked: remember this Mac in the remote list (account only, never the password).
    MacRecord {
        id: String,
        name: Option<String>,
        account: String,
    },
    /// The picture on the remembered Mac's card in the remote list (hex of width, height, RGBA).
    MacPreview {
        id: String,
        account: String,
        pixels: String,
    },
    MacLoginReply {
        reply: String,
    },
    /// This computer's clipboard text, for the Mac session in front.
    MacClipboardRead {
        id: String,
    },
    /// Text copied on the Mac, for this computer's clipboard.
    MacClipboardWrite {
        id: String,
        text: String,
    },
    /// This computer's clipboard image (PNG base64), for the Mac session in front.
    MacClipboardReadImage {
        id: String,
    },
    /// PNG image (base64) copied on the Mac, for this computer's clipboard.
    MacClipboardWriteImage {
        id: String,
        data: String,
    },
    /// The files copied on this computer, listed for the Mac session in front.
    MacFilesOffer {
        id: String,
    },
    /// Part of a file of that list, when the Mac asks for it.
    MacFilesRead {
        id: String,
        offer: String,
        index: usize,
        offset: u64,
        count: u64,
    },
    /// Files copied on the Mac, for Explorer to paste; `files` empty
    /// withdraws the offer.
    MacPasteOffer {
        id: String,
        offer: String,
        files: Vec<crate::mac_files::PasteFile>,
    },
    /// The pieces Explorer waits for, for the page to ask the Mac.
    MacPasteWants {
        id: String,
        offer: String,
    },
    /// The Mac's answer to one piece (base64), then the next pieces to ask for.
    MacPasteData {
        id: String,
        offer: String,
        index: usize,
        offset: u64,
        status: u8,
        data: String,
    },
}

/// Clipboard text a Mac session may read or write: the Mac's 1 MiB with every line break doubled.
const MAC_CLIPBOARD_LIMIT: usize = 2 << 20;
/// Clipboard PNG image a Mac session may read or write (matches daemon ClipboardImageLimit).
const MAC_CLIPBOARD_IMAGE_LIMIT: usize = 8 << 20;
const MAC_CLIPBOARD_IMAGE_MAX_PIXELS: usize = 32_000_000;

fn encode_b64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if c.len() > 1 { T[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if c.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
    }
    out
}

fn decode_b64(input: &str) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    if bytes.len() % 4 != 0 {
        return None;
    }
    let val = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for (i, chunk) in bytes.chunks_exact(4).enumerate() {
        let last = (i + 1) * 4 == bytes.len();
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        if chunk[2] == b'=' {
            if !last || chunk[3] != b'=' {
                return None;
            }
            out.push((a << 2) | (b >> 4));
        } else if chunk[3] == b'=' {
            if !last {
                return None;
            }
            let c = val(chunk[2])?;
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
        } else {
            let c = val(chunk[2])?;
            let d = val(chunk[3])?;
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
            out.push((c << 6) | d);
        }
    }
    Some(out)
}

fn downscale_rgba_half(rgba: &[u8], width: u32, height: u32) -> (Vec<u8>, u32, u32) {
    let nw = (width / 2).max(1);
    let nh = (height / 2).max(1);
    let w = width as usize;
    let mut out = vec![0u8; (nw as usize) * (nh as usize) * 4];
    for y in 0..nh as usize {
        let sy = (y * 2).min((height as usize).saturating_sub(1));
        let sy2 = (sy + 1).min((height as usize).saturating_sub(1));
        for x in 0..nw as usize {
            let sx = (x * 2).min(w.saturating_sub(1));
            let sx2 = (sx + 1).min(w.saturating_sub(1));
            let i00 = (sy * w + sx) * 4;
            let i10 = (sy * w + sx2) * 4;
            let i01 = (sy2 * w + sx) * 4;
            let i11 = (sy2 * w + sx2) * 4;
            let dst = (y * (nw as usize) + x) * 4;
            for c in 0..4 {
                let sum = u16::from(rgba[i00 + c])
                    + u16::from(rgba[i10 + c])
                    + u16::from(rgba[i01 + c])
                    + u16::from(rgba[i11 + c]);
                out[dst + c] = (sum / 4) as u8;
            }
        }
    }
    (out, nw, nh)
}

fn encode_rgba_png(rgba: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
    let pixels = (width as usize).checked_mul(height as usize).ok_or("Image too large")?;
    if pixels == 0 || rgba.len() < pixels * 4 {
        return Err("Invalid clipboard image dimensions".into());
    }
    let mut cur_w = width;
    let mut cur_h = height;
    let mut owned: Option<Vec<u8>> = None;
    // Downscale oversized Retina / multi-monitor screenshots into the pixel budget first.
    while (cur_w as usize).saturating_mul(cur_h as usize) > MAC_CLIPBOARD_IMAGE_MAX_PIXELS && cur_w > 1 && cur_h > 1 {
        let src = owned.as_deref().unwrap_or(rgba);
        let (next, nw, nh) = downscale_rgba_half(src, cur_w, cur_h);
        owned = Some(next);
        cur_w = nw;
        cur_h = nh;
    }
    for attempt in 0..3 {
        let src = owned.as_deref().unwrap_or(rgba);
        let cur_pixels = (cur_w as usize) * (cur_h as usize);
        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, cur_w, cur_h);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            enc.set_compression(png::Compression::default());
            let mut writer = enc.write_header().map_err(|e| e.to_string())?;
            writer.write_image_data(&src[..cur_pixels * 4]).map_err(|e| e.to_string())?;
        }
        if out.len() <= MAC_CLIPBOARD_IMAGE_LIMIT {
            return Ok(out);
        }
        if attempt == 2 || cur_w <= 640 || cur_h <= 360 {
            return Err("Clipboard image exceeds 8 MiB".into());
        }
        let (next, nw, nh) = downscale_rgba_half(src, cur_w, cur_h);
        owned = Some(next);
        cur_w = nw;
        cur_h = nh;
    }
    Err("Clipboard image exceeds 8 MiB".into())
}

fn decode_png_rgba(data: &[u8]) -> Result<(Vec<u8>, u32, u32), String> {
    let mut dec = png::Decoder::new(std::io::Cursor::new(data));
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = dec.read_info().map_err(|e| e.to_string())?;
    let info = reader.info();
    let pixels = (info.width as usize).checked_mul(info.height as usize).ok_or("Image too large")?;
    if pixels == 0 || pixels > MAC_CLIPBOARD_IMAGE_MAX_PIXELS {
        return Err("Clipboard image dimensions out of range".into());
    }
    let buf_size = reader.output_buffer_size().ok_or("Invalid PNG buffer size")?;
    let mut buf = vec![0u8; buf_size];
    let frame = reader.next_frame(&mut buf).map_err(|e| e.to_string())?;
    let src = &buf[..frame.buffer_size()];
    let rgba = match frame.color_type {
        png::ColorType::Rgba => src.to_vec(),
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity(pixels * 4);
            for p in src.chunks_exact(3) {
                out.extend_from_slice(&[p[0], p[1], p[2], 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity(pixels * 4);
            for p in src.chunks_exact(2) {
                out.extend_from_slice(&[p[0], p[0], p[0], p[1]]);
            }
            out
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity(pixels * 4);
            for &g in src {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        _ => return Err("Unsupported PNG color type".into()),
    };
    Ok((rgba, frame.width, frame.height))
}

/// Only the Mac session in front of a focused workspace window touches the clipboard.
fn mac_clipboard_allowed(window: &WebviewWindow, id: &str) -> Result<(), String> {
    if native_peer(window.app_handle(), id).is_none() {
        return Err("Unknown remote session".into());
    }
    if !active(window, id) || !window.is_focused().unwrap_or(false) {
        return Err("Clipboard requires the focused remote session".into());
    }
    Ok(())
}

fn workspace_origin(window: &WebviewWindow) -> Result<reqwest::Url, String> {
    if window.label() != LABEL {
        return Err("Untrusted remote workspace".into());
    }
    // Tauri resolves this getter on the native event loop. macOS can deliver
    // resize/focus callbacks there during a full-screen transition, and those
    // callbacks also need workspace state.
    window.url().map_err(|error| error.to_string())
}

fn authorize(origin: &reqwest::Url, state: &WorkspaceState) -> Result<(), String> {
    if state.url.as_ref() != Some(origin) {
        return Err("Untrusted remote workspace".into());
    }
    Ok(())
}

#[tauri::command]
pub async fn remote_workspace(
    window: WebviewWindow,
    workspace: State<'_, Workspace>,
    agent: State<'_, std::sync::Arc<crate::files::FileAgent>>,
    request: Request,
) -> Result<Value, String> {
    let origin = workspace_origin(&window)?;
    // The sign-in dialog waits for the person to type: these must not hold the workspace lock.
    if matches!(
        request,
        Request::MacLoginOpen { .. } | Request::MacLoginNext | Request::MacLoginReply { .. }
    ) {
        authorize(&origin, &workspace.state.lock().unwrap())?;
        return mac_login_request(&window, request).await;
    }
    let _opening = workspace.opening.lock().await;
    authorize(&origin, &workspace.state.lock().unwrap())?;
    match request {
        Request::Snapshot => {
            let fullscreen = window.is_fullscreen().unwrap_or(false);
            // WebView2's devicePixelRatio also includes accessibility text scaling.
            // Read this workspace's OS scale before taking the session lock.
            let monitor_scale = window.scale_factor().ok().filter(|s| s.is_finite() && *s > 0.0);
            let fullscreen_pixels = if cfg!(windows) && fullscreen {
                window.inner_size().ok().filter(|s| s.width > 0 && s.height > 0)
            } else {
                None
            };
            let state = workspace.state.lock().unwrap();
            authorize(&origin, &state)?;
            Ok(json!({
                "active": state.active,
                "closeRequested": state.close_requested.map(|_| state.generation),
                "fullscreen": fullscreen,
                "monitorScale": monitor_scale,
                "fullscreenPixels": fullscreen_pixels.map(|s| [s.width, s.height]),
                "nativeRdp": state.native_rdp(),
                "rdpCompare": true,
                "frameWait": cfg!(windows),
                "canMinimize": cfg!(any(windows, target_os = "macos")),
                "sessions": state.sessions.iter().map(|entry| json!({
                    "id":entry.id, "name":entry.name, "protocol": entry.protocol(), "peer": entry.native_peer(),
                    "resolution": entry.resolution.map(|(w, h)| [w, h]),
                    "scale": entry.scale
                })).collect::<Vec<_>>(),
            }))
        }
        Request::Select { id } => {
            select(&window, &id)?;
            Ok(Value::Null)
        }
        Request::Fullscreen { enabled } => {
            let enabled = match enabled {
                Some(enabled) => enabled,
                None => !window.is_fullscreen().map_err(|error| error.to_string())?,
            };
            window
                .set_fullscreen(enabled)
                .map_err(|error| error.to_string())?;
            #[cfg(any(windows, target_os = "macos"))]
            sync_rdp_viewport(&window);
            Ok(Value::Null)
        }
        Request::AspectLock { id, width, height } => {
            {
                let mut state = workspace.state.lock().unwrap();
                if let Some(entry) = state.sessions.iter_mut().find(|entry| entry.id == id) {
                    entry.aspect = width.zip(height);
                }
            }
            apply_aspect(&window);
            Ok(Value::Null)
        }
        Request::Minimize => {
            #[cfg(target_os = "macos")]
            {
                drop(_opening);
                let win = window.clone();
                window
                    .run_on_main_thread(move || {
                        if let Ok(ns) = win.ns_window() {
                            unsafe { calabi_macos_minimize_window(ns) };
                        }
                    })
                    .map_err(|error| error.to_string())?;
                return Ok(Value::Null);
            }
            #[cfg(not(target_os = "macos"))]
            {
                window.minimize().map_err(|error| error.to_string())?;
                Ok(Value::Null)
            }
        }
        Request::FinishClose { generation } => {
            {
                let state = workspace.state.lock().unwrap();
                if state.generation != generation || state.close_requested.is_none() {
                    return Err("Workspace close request expired".into());
                }
            }
            window.destroy().map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        Request::Close { id } => {
            remove_inner(window.app_handle(), &workspace, &id)?;
            Ok(Value::Null)
        }
        Request::RdpInput {
            id,
            kind,
            a,
            b,
            delta,
        } => {
            let state = workspace.state.lock().unwrap();
            if state.active.as_deref() == Some(&id) {
                let bridge = state
                    .sessions
                    .iter()
                    .find(|entry| entry.id == id)
                    .and_then(|entry| entry.rdp.as_ref())
                    .ok_or("Unknown remote desktop")?;
                bridge.input(kind, a, b, delta)?;
            }
            Ok(Value::Null)
        }
        Request::RdpCanvasStats {
            id,
            width,
            height,
            elapsed_ms,
            received,
            submitted,
            max_gap_ms,
        } => {
            let state = workspace.state.lock().unwrap();
            if state.active.as_deref() == Some(&id) && !state.native_rdp()
            {
                log::info!("rdp_render mode=canvas size={width}x{height} elapsed_ms={elapsed_ms} received={received} submitted={submitted} max_gap_ms={max_gap_ms}");
            }
            Ok(Value::Null)
        }
        Request::MacLoginOpen { .. } | Request::MacLoginNext | Request::MacLoginReply { .. } => {
            Err("Unexpected request".into())
        }
        Request::MacRecord { id, name, account } => {
            let peer = native_peer(window.app_handle(), &id).ok_or("Unknown remote session")?;
            let name: String = name.unwrap_or_default().chars().filter(|c| !c.is_control()).take(120).collect();
            let result = agent.call(json!({"action":"mac_record","peer":peer,"rdp_name":name,"rdp_account":account})).await;
            if let Err(error) = &result {
                log::warn!("mac remote: could not remember this Mac in the remote list: {error}");
            }
            result
        }
        Request::MacPreview { id, account, pixels } => {
            let peer = native_peer(window.app_handle(), &id).ok_or("Unknown remote session")?;
            agent.call(json!({"action":"mac_preview","peer":peer,"rdp_account":account,"ssh_preview":pixels})).await
        }
        Request::MacClipboardRead { id } => {
            mac_clipboard_allowed(&window, &id)?;
            // An empty or non-text clipboard reads as nothing to send.
            let revision = crate::mac_files::shareable_revision();
            if revision.is_none() { return Ok(json!("")); }
            let text = window.clipboard().read_text().unwrap_or_default();
            if !crate::mac_files::revision_matches(revision, crate::mac_files::shareable_revision()) {
                return Ok(json!(""));
            }
            if text.len() > MAC_CLIPBOARD_LIMIT {
                return Ok(json!(""));
            }
            Ok(json!(text))
        }
        Request::MacFilesOffer { id } => {
            mac_clipboard_allowed(&window, &id)?;
            Ok(crate::mac_files::offer_clipboard(&id))
        }
        Request::MacFilesRead { id, offer, index, offset, count } => {
            // Reading goes on while the window is in the back; the session must still be open.
            if native_peer(window.app_handle(), &id).is_none() {
                return Err("Unknown remote session".into());
            }
            let job = tokio::task::spawn_blocking(move || crate::mac_files::read(&id, &offer, index, offset, count));
            job.await.map_err(|error| error.to_string())?
        }
        Request::MacPasteOffer { id, offer, files } => {
            if !cfg!(any(windows, target_os = "macos")) {
                return Err("Pasting files from a remote host is not supported on this platform".into());
            }
            if files.is_empty() {
                // Withdrawing needs no focus: the session may be ending.
                if native_peer(window.app_handle(), &id).is_none() {
                    return Err("Unknown remote session".into());
                }
                crate::mac_files::take_paste(&id);
                #[cfg(target_os = "macos")]
                {
                    let job = tokio::task::spawn_blocking(move || crate::mac_paste_macos::clear(&offer));
                    return job.await.map_err(|error| error.to_string())?;
                }
                #[cfg(not(target_os = "macos"))]
                {
                    return agent.call(json!({"action":"mac_paste","mac_paste":{"op":"clear","offer":offer}})).await;
                }
            }
            // Like the clipboard text: only the Mac session in front, where the copy was made.
            mac_clipboard_allowed(&window, &id)?;
            if !crate::mac_files::paste_offer_ok(&offer, &files) {
                return Err("Invalid file list".into());
            }
            #[cfg(target_os = "macos")]
            let result = {
                let offer_clone = offer.clone();
                let job = tokio::task::spawn_blocking(move || crate::mac_paste_macos::offer(&offer_clone, files));
                job.await.map_err(|error| error.to_string())?
            };
            #[cfg(not(target_os = "macos"))]
            let result = agent.call(json!({"action":"mac_paste","mac_paste":{"op":"offer","offer":offer,"files":files}})).await;
            if result.as_ref().map(|v| v["error"].is_null()).unwrap_or(false) {
                crate::mac_files::note_paste(&id, &offer);
            }
            result
        }
        Request::MacPasteWants { id, offer } => {
            if native_peer(window.app_handle(), &id).is_none() {
                return Err("Unknown remote session".into());
            }
            #[cfg(target_os = "macos")]
            {
                let job = tokio::task::spawn_blocking(move || crate::mac_paste_macos::wants(&offer));
                job.await.map_err(|error| error.to_string())
            }
            #[cfg(not(target_os = "macos"))]
            {
                agent.call(json!({"action":"mac_paste","mac_paste":{"op":"wants","offer":offer}})).await
            }
        }
        Request::MacPasteData { id, offer, index, offset, status, data } => {
            if native_peer(window.app_handle(), &id).is_none() {
                return Err("Unknown remote session".into());
            }
            if data.len() > crate::mac_files::PASTE_DATA_LIMIT || index >= 32 {
                return Err("Invalid file data".into());
            }
            #[cfg(target_os = "macos")]
            {
                let job = tokio::task::spawn_blocking(move || crate::mac_paste_macos::data(&offer, index, offset, status, &data));
                job.await.map_err(|error| error.to_string())?
            }
            #[cfg(not(target_os = "macos"))]
            {
                agent.call(json!({"action":"mac_paste","mac_paste":{"op":"data","offer":offer,"index":index,"offset":offset,"status":status,"data":data}})).await
            }
        }
        Request::MacClipboardWrite { id, text } => {
            mac_clipboard_allowed(&window, &id)?;
            if text.is_empty() || text.len() > MAC_CLIPBOARD_LIMIT {
                return Err("Clipboard text is too large".into());
            }
            window
                .clipboard()
                .write_text(text)
                .map_err(|_| "Clipboard unavailable")?;
            Ok(Value::Null)
        }
        Request::MacClipboardReadImage { id } => {
            mac_clipboard_allowed(&window, &id)?;
            let Some(rev) = crate::mac_files::shareable_revision() else {
                return Ok(json!(""));
            };
            static IMAGE_CACHE: std::sync::OnceLock<Mutex<Option<(i64, String)>>> = std::sync::OnceLock::new();
            let cache = IMAGE_CACHE.get_or_init(|| Mutex::new(None));
            if let Ok(guard) = cache.lock() {
                if let Some((cached_rev, cached_b64)) = guard.as_ref() {
                    if *cached_rev == rev {
                        return Ok(json!(cached_b64));
                    }
                }
            }
            let img = match window.clipboard().read_image() {
                Ok(img) => img,
                Err(_) => {
                    if let Ok(mut guard) = cache.lock() {
                        *guard = Some((rev, String::new()));
                    }
                    return Ok(json!(""));
                }
            };
            if !crate::mac_files::revision_matches(Some(rev), crate::mac_files::shareable_revision()) {
                return Ok(json!(""));
            }
            let (width, height) = (img.width(), img.height());
            let rgba = img.rgba().to_vec();
            let job = tokio::task::spawn_blocking(move || encode_rgba_png(&rgba, width, height).map(|p| encode_b64(&p)));
            match job.await.map_err(|e| e.to_string())? {
                Ok(b64) => {
                    if let Ok(mut guard) = cache.lock() {
                        *guard = Some((rev, b64.clone()));
                    }
                    Ok(json!(b64))
                }
                Err(_) => Ok(json!("")),
            }
        }
        Request::MacClipboardWriteImage { id, data } => {
            mac_clipboard_allowed(&window, &id)?;
            if data.is_empty() || data.len() > MAC_CLIPBOARD_IMAGE_LIMIT * 2 {
                return Err("Clipboard image is too large".into());
            }
            let job = tokio::task::spawn_blocking(move || {
                let raw = decode_b64(&data).ok_or_else(|| "Invalid base64 image".to_string())?;
                if raw.len() > MAC_CLIPBOARD_IMAGE_LIMIT {
                    return Err("Clipboard image exceeds 8 MiB".into());
                }
                decode_png_rgba(&raw)
            });
            let (rgba, width, height) = job.await.map_err(|e| e.to_string())??;
            let image = tauri::image::Image::new(&rgba, width, height);
            window
                .clipboard()
                .write_image(&image)
                .map_err(|_| "Clipboard unavailable")?;
            Ok(Value::Null)
        }
        Request::MacReady { id } => {
            if native_peer(window.app_handle(), &id).is_none() {
                return Err("Unknown remote session".into());
            }
            select(&window, &id)?;
            let was_visible = window.is_visible().unwrap_or(false);
            if !was_visible {
                let display = workspace.state.lock().unwrap().pending_mac_display.take();
                if let Some(display) = display {
                    move_to_login_display(&window, display).await;
                }
            }
            let enter_fullscreen = !was_visible && !window.is_fullscreen().unwrap_or(false);
            show_and_activate(&window, enter_fullscreen)?;
            Ok(Value::Null)
        }
        Request::RdpResolution { id, width, height } => {
            let chosen = match (width, height) {
                (Some(w), Some(h)) if resolution_ok(w, h) => Some((w, h)),
                (None, None) => None,
                _ => return Err("Unsupported resolution".into()),
            };
            let rdp = {
                let mut state = workspace.state.lock().unwrap();
                let entry = state
                    .sessions
                    .iter_mut()
                    .find(|entry| entry.id == id)
                    .ok_or("Unknown remote desktop")?;
                let rdp = entry.rdp.clone().ok_or("Unknown remote desktop")?;
                entry.resolution = chosen;
                rdp
            };
            #[cfg(any(windows, target_os = "macos"))]
            {
                let scale = workspace.state.lock().unwrap().active_display().1;
                apply_display(&rdp, &window, chosen, scale);
            }
            #[cfg(not(any(windows, target_os = "macos")))]
            let _ = rdp;
            Ok(Value::Null)
        }
        Request::RdpScale { id, scale } => {
            let chosen = match scale {
                Some(s) if SCALES.contains(&s) => Some(s as i16),
                None => None,
                _ => return Err("Unsupported scale".into()),
            };
            let (rdp, resolution) = {
                let mut state = workspace.state.lock().unwrap();
                let entry = state
                    .sessions
                    .iter_mut()
                    .find(|entry| entry.id == id)
                    .ok_or("Unknown remote desktop")?;
                let rdp = entry.rdp.clone().ok_or("Unknown remote desktop")?;
                entry.scale = chosen;
                (rdp, entry.resolution)
            };
            #[cfg(any(windows, target_os = "macos"))]
            apply_display(&rdp, &window, resolution, chosen);
            #[cfg(not(any(windows, target_os = "macos")))]
            let _ = (rdp, resolution);
            Ok(Value::Null)
        }
        Request::RdpStats { id } => {
            let state = workspace.state.lock().unwrap();
            let bridge = state
                .sessions
                .iter()
                .find(|entry| entry.id == id)
                .and_then(|entry| entry.rdp.as_ref())
                .ok_or("Unknown remote desktop")?;
            let stats = bridge.stats();
            Ok(json!({
                "width": stats.width,
                "height": stats.height,
                "frames": stats.frames,
                "received_bytes": stats.received_bytes,
                "connected_ms": stats.connected_ms,
                "sample_ms": stats.sample_ms,
                "graphics_mode": stats.graphics_mode,
                "codecs_seen": stats.codecs_seen,
                "has_helper_stats": stats.has_helper_stats,
                "native_rdp": state.native_rdp(),
            }))
        }
    }
}

#[tauri::command]
pub async fn remote_frame(
    window: WebviewWindow,
    workspace: State<'_, Workspace>,
    id: String,
    revision: u32,
    cursor_revision: Option<u32>,
    thumbnail: Option<bool>,
    wait_for_update: Option<bool>,
) -> Result<Response, String> {
    let origin = workspace_origin(&window)?;
    let (bridge, native) = {
        let state = workspace.state.lock().unwrap();
        authorize(&origin, &state)?;
        if state.active.as_deref() != Some(&id) {
            return Ok(Response::new(Vec::<u8>::new()));
        }
        (
            state.active_rdp().ok_or("Unknown remote desktop")?,
            state.native_rdp(),
        )
    };
    #[cfg(windows)]
    if wait_for_update == Some(true) {
        bridge.wait_for_update(revision, cursor_revision).await;
        let state = workspace.state.lock().unwrap();
        authorize(&origin, &state)?;
        if state.active.as_deref() != Some(&id)
            || !state.active_rdp().is_some_and(|active| Arc::ptr_eq(&active, &bridge))
        {
            return Ok(Response::new(Vec::<u8>::new()));
        }
    }
    if let Some(bytes) = cursor_revision.and_then(|revision| bridge.cursor(revision)) {
        return Ok(Response::new(bytes));
    }
    #[cfg(any(windows, all(target_os = "macos", feature = "rdp-native-macos")))]
    if native {
        let frame = bridge.latest_frame();
        return Ok(Response::new(crate::rdp_workspace::frame_metadata(
            &frame,
            revision,
            thumbnail.unwrap_or(false),
        )));
    }
    let _ = (native, thumbnail, wait_for_update);
    Ok(Response::new(bridge.frame(revision)))
}

#[cfg(test)]
mod tests {
    use super::LoginDisplay;

    #[test]
    fn login_display_accepts_secondary_screen_coordinates() {
        assert!(matches!(
            LoginDisplay::parse("-960 -540"),
            Some(LoginDisplay(-960, -540))
        ));
        for value in ["none", "-960", "-960 -540 2", "2147483648 0"] {
            assert!(LoginDisplay::parse(value).is_none());
        }
    }
}

/// Whether a hidden window's page keeps running: WebKit takes `background_throttling` from macOS 14 on.
#[cfg(target_os = "macos")]
fn hidden_pages_run() -> bool {
    static RUN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *RUN.get_or_init(|| {
        std::process::Command::new("/usr/bin/sw_vers")
            .arg("-productVersion")
            .output()
            .ok()
            .and_then(|out| String::from_utf8(out.stdout).ok())
            .and_then(|version| version.trim().split('.').next()?.parse::<u32>().ok())
            .is_some_and(|major| major >= 14)
    })
}

/// The Mac sign-in dialog. On a system without the native dialog the page gets an error and shows its
/// own form instead.
async fn mac_login_request(window: &WebviewWindow, request: Request) -> Result<Value, String> {
    #[cfg(any(windows, target_os = "macos"))]
    {
        use crate::mac_login::{self, Event};
        let (mac_id, event) = match request {
            Request::MacLoginReply { reply } => {
                mac_login::reply(&reply).await?;
                return Ok(Value::Null);
            }
            Request::MacLoginNext => (None, mac_login::next().await?),
            Request::MacLoginOpen { id, name, account } => {
                let peer = native_peer(window.app_handle(), &id).ok_or("Unknown remote session")?;
                let windows = mac_peer(window.app_handle(), &id).is_none();
                let clean = |text: Option<String>, limit: usize| -> String {
                    text.unwrap_or_default()
                        .chars()
                        .filter(|c| !c.is_control())
                        .take(limit)
                        .collect()
                };
                let name = match clean(name, 120) {
                    name if name.is_empty() => peer.clone(),
                    name => name,
                };
                let ev = mac_login::open(window.app_handle(), &peer, &name, &clean(account, 256), windows).await?;
                (Some(id), ev)
            }
            _ => return Err("Unexpected request".into()),
        };
        if let Event::Creds { login_display, .. } = &event {
            let workspace = window.state::<Workspace>();
            workspace.state.lock().unwrap().pending_mac_display = *login_display;
        }
        // The password is checked first: the workspace comes up once it has been (`mac_ready`), and
        // runs hidden meanwhile (see `background_throttling`).
        #[cfg(not(target_os = "macos"))]
        let shown = false;
        #[cfg(target_os = "macos")]
        let shown = matches!(event, Event::Creds { .. })
            && !mac_login::for_windows().await
            && !hidden_pages_run();
        #[cfg(target_os = "macos")]
        if shown {
            // Before macOS 14 a hidden page can be suspended while the separate sign-in window is
            // in front, whatever the throttling policy says: bring the window up right away.
            if let Some(id) = mac_id.as_deref() {
                let _ = select(window, id);
            }
            let was_visible = window.is_visible().unwrap_or(false);
            if !was_visible {
                let display = window.state::<Workspace>().state.lock().unwrap().pending_mac_display.take();
                if let Some(display) = display {
                    move_to_login_display(window, display).await;
                }
            }
            let enter_fullscreen = !was_visible && !window.is_fullscreen().unwrap_or(false);
            let _ = show_and_activate(window, enter_fullscreen);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = mac_id;
        return Ok(match event {
            Event::Creds { account, password, audio, files, .. } => {
                json!({"account": account, "password": password.as_str(), "audio": audio, "files": files, "shown": shown})
            }
            Event::Closed => json!({"cancelled": true}),
        });
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (window, request);
        Err("Native sign-in window unavailable".into())
    }
}
