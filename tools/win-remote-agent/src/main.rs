//! calabi-win-remote-host: Windows Console Session capture, hardware video encoding (H.264/HEVC),
//! input injection, and privacy shield agent for Calabi native Windows remote control.

mod badge;
mod audio;
mod capture;
mod clipboard;
mod cover;
mod encoder;
mod files;
mod gamma;
mod homing;
mod lid;
mod input;
mod logic;
mod logon;
mod physical;
mod pipe;
mod mute;
mod privacy;
mod shell;
mod protocol;
mod user_helper;
mod vdd;
mod worker;
use std::sync::Arc;
use worker::{Event, Failure, Job, Worker};

use std::sync::mpsc::TryRecvError;
use std::time::{Duration, Instant};

use windows::Win32::Media::MediaFoundation::{MFShutdown, MFStartup, MFSTARTUP_FULL, MF_VERSION};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};

use audio::AudioWorker;
use capture::{CaptureStep, CapturedFrame, DxgiCapturer, FrameSource, SyntheticCapturer};
use encoder::probe_hardware_encoders;
use input::{lock_workstation_now, send_harmless_wake_nudge, InputInjector, PhysicalInputBlocker};
use logic::{parse_input_event, scaled_even_dimensions, GenerationTracker};
use pipe::IpcTransport;
use privacy::PrivacyShield;
use protocol::{
    encode_v1_video_frame, encode_v2_video_frame, AudioOn, CaptureHello, ConfigUpdate,
    DisplaysWirePayload, Frame, PrivacyControl, SelectDisplay, StatsPayload, SystemAction,
    VideoConfig, VideoSelect, VirtualDisplayReq, DisplayModeReq, TYPE_DISPLAY_MODE, TYPE_AUDIO_ON, TYPE_BYE, TYPE_CAPTURE_HELLO,
    TYPE_CONFIG, TYPE_CURSOR, TYPE_DISPLAYS, TYPE_ERROR, TYPE_FILES_ON, TYPE_INPUT, TYPE_KEYFRAME,
    TYPE_PING, TYPE_PONG, TYPE_PRIVACY_CONTROL, TYPE_SELECT_DISPLAY, TYPE_STATS,
    TYPE_SYSTEM_ACTION, TYPE_UNLOCK, TYPE_UNLOCK_RESULT, TYPE_VIDEO_CONFIG, TYPE_VIDEO_SELECT,
    TYPE_VIDEO_V1, TYPE_VIDEO_V2, TYPE_VIRTUAL_DISPLAY,
};
use vdd::VddSession;

struct CliArgs {
    pipe: Option<String>,
    tcp: Option<String>,
    user_helper: bool,
    files: bool,
    privacy: bool,
    /// The remote user has just signed in at the logon screen (see `AgentStartOptions.SignedIn`).
    signed_in: bool,
    /// Windows has yet to read the setting that allows a black gamma ramp (see `GammaRestartPending`).
    gamma_restart_pending: bool,
    /// The size the controller is going to ask for, for the virtual monitor's first plug-in.
    display_size: Option<(u32, u32)>,
    display_hz: u32,
    display_scale: u32,
    synthetic: bool,
    static_after: u32,
    tiny_every_ms: u32,
    width: u32,
    height: u32,
}

fn parse_cli() -> Result<CliArgs, String> {
    parse_args(std::env::args().skip(1).collect())
}

fn parse_args(args: Vec<String>) -> Result<CliArgs, String> {
    let mut out = CliArgs {
        pipe: None,
        tcp: None,
        user_helper: false,
        files: false,
        privacy: false,
        signed_in: false,
        gamma_restart_pending: false,
        display_size: None,
        display_hz: 60,
        display_scale: 0,
        synthetic: false,
        static_after: 0,
        tiny_every_ms: 0,
        width: 1280,
        height: 720,
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--pipe" => {
                i += 1;
                out.pipe = args.get(i).cloned();
            }
            "--tcp" => {
                i += 1;
                out.tcp = args.get(i).cloned();
            }
            "--user-helper" => out.user_helper = true,
            "--files" => out.files = true,
            "--privacy" => out.privacy = true,
            "--signed-in" => out.signed_in = true,
            "--gamma-restart-pending" => out.gamma_restart_pending = true,
            "--display-size" => {
                i += 1;
                out.display_size = args.get(i).and_then(|s| {
                    let (w, h) = s.split_once('x')?;
                    Some((w.parse().ok()?, h.parse().ok()?))
                });
            }
            "--display-hz" => {
                i += 1;
                out.display_hz = args.get(i).and_then(|s| s.parse().ok())
                    .filter(|h| matches!(*h, 30 | 60 | 120)).unwrap_or(60);
            }
            "--display-scale" => {
                i += 1;
                out.display_scale = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(0);
            }
            "--audio" => {}
            "--synthetic" => out.synthetic = true,
            "--static-after" => {
                i += 1;
                out.static_after = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(0);
            }
            "--tiny-every" => {
                i += 1;
                out.tiny_every_ms = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(0);
            }
            "--width" => {
                i += 1;
                out.width = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(1280);
            }
            "--height" => {
                i += 1;
                out.height = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(720);
            }
            other => return Err(format!("unknown arg: {other}")),
        }
        i += 1;
    }
    if out.pipe.is_none() && out.tcp.is_none() {
        return Err("missing --pipe <path> or --tcp <host:port>".into());
    }
    Ok(out)
}

/// A still desktop delivers no new frames, so the last one, encoded while the page was moving and
/// with only a moving picture's bit budget, would stay blurred on screen. Encoding it again for
/// a second lets the encoder sharpen it; once it has, these frames cost next to nothing.
fn refine_frames(fps: u32) -> u32 {
    fps
}

/// The lock screen's first page is still on the default desktop, so the name alone is not enough.
fn reported_locked(desktop: &str, session_locked: bool) -> bool {
    session_locked || desktop != "default"
}

/// How long the daemon has to choose another encoder after one failed.
const RESELECT_WAIT: Duration = Duration::from_secs(8);

fn log_fatal_error(msg: &str) {
    log_agent_line(&format!("fatal: {msg}"));
}

/// Appends one line to the agent log in ProgramData.
fn log_agent_line(msg: &str) {
    use std::io::Write;
    let base = std::env::var_os("ProgramData")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(r"C:\ProgramData"));
    let path = base.join("Calabi").join("win-remote-agent.log");
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = writeln!(f, "[{secs}] {msg}");
    }
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("--watch-mute") {
        mute::watch_parent();
        return;
    }
    if std::env::args().nth(1).as_deref() == Some("--finish-restore") {
        vdd::finish_restore();
        return;
    }
    if std::env::args().nth(1).as_deref() == Some("--watch-vdd") {
        if let Err(e) = vdd::watch_parent() {
            eprintln!("display recovery failed: {e}");
            std::process::exit(1);
        }
        return;
    }
    if std::env::args().nth(1).as_deref() == Some("--cover-session") {
        let mut args = std::env::args().skip(2);
        let name = args.next();
        let daemon = args.next().and_then(|pid| pid.parse().ok());
        let (Some(name), Some(daemon)) = (name, daemon) else {
            std::process::exit(2);
        };
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
        if let Err(e) = cover::run(&name, daemon) {
            eprintln!("session cover: {e}");
            std::process::exit(1);
        }
        return;
    }
    let cli = match parse_cli() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("calabi-win-remote-host: {e}");
            std::process::exit(2);
        }
    };

    if cli.user_helper {
        let code = match user_helper::run_user_helper(cli.pipe, cli.tcp, cli.files, cli.synthetic) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("calabi-win-remote-host user-helper error: {e}");
                1
            }
        };
        std::process::exit(code);
    }

    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        if let Err(e) = CoInitializeEx(None, COINIT_MULTITHREADED).ok() {
            eprintln!("CoInitializeEx failed: {e}");
            std::process::exit(1);
        }
        if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_FULL) {
            eprintln!("MFStartup failed: {e}");
            CoUninitialize();
            std::process::exit(1);
        }
    }

    let exit_code = match run_agent(cli) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("calabi-win-remote-host error: {e}");
            log_fatal_error(&e);
            1
        }
    };

    unsafe {
        if worker::wait_for_shutdown() {
            let _ = MFShutdown();
        }
        CoUninitialize();
    }
    std::process::exit(exit_code);
}

/// Blacked-out screens stay connected but are not offered to the controller.
fn display_payload(
    vdd: &VddSession,
    active_display_id: u32,
    displays: Vec<protocol::DisplayInfo>,
    is_virtual: bool,
    status_only: bool,
    fps: u32,
) -> DisplaysWirePayload {
    let ((refresh_hz, requested_hz), (actual_scale, requested_scale)) = if vdd.physical.enabled() {
        vdd.physical.shortfall(active_display_id, fps)
    } else {
        (vdd.refresh(), vdd.scale_report())
    };
    DisplaysWirePayload {
        active_display_id,
        displays: offered(vdd, displays)
            .into_iter()
            .map(|info| {
                let (sizes, scales) = vdd.physical.choices(info.id);
                protocol::OfferedDisplay { info, sizes, scales }
            })
            .collect(),
        is_virtual,
        refresh_hz,
        requested_hz,
        actual_scale,
        requested_scale,
        status_only,
    }
}

fn offered(vdd: &VddSession, mut displays: Vec<protocol::DisplayInfo>) -> Vec<protocol::DisplayInfo> {
    if let Some(id) = vdd.exclusive_display() {
        if displays.iter().any(|d| d.id == id) {
            displays.retain(|d| d.id == id);
        }
    }
    displays
}

fn video_size(w: u32, h: u32, edge: u32, sel: Option<&VideoSelect>) -> (u32, u32) {
    let mut limit = edge;
    if let Some(s) = sel {
        for (src, cap) in [(w, s.max_width), (h, s.max_height)] {
            if cap > 0 && src > cap {
                limit = limit.min(((w.max(h) as u64 * cap as u64) / src as u64) as u32);
            }
        }
    }
    scaled_even_dimensions(w, h, limit)
}

fn report_failure(
    transport: &IpcTransport,
    cfg: &VideoConfig,
    ready: bool,
    reason: Failure,
    selection_id: u64,
) -> Result<(), String> {
    let detail = format!("{reason:?}");
    transport.outgoing.send(Frame::json(TYPE_ERROR, &serde_json::json!({
        "selection_id":selection_id, "code":reason.code(ready), "codec":cfg.codec, "generation":cfg.generation, "detail":detail
    }))).map_err(|_|"IPC error reporting failed".into())
}

// Start only when acquisition is attempted. Repeated access loss must not
// extend the deadline, and a static desktop with a cached frame is healthy.
#[derive(Default)]
struct FirstPicture(Option<Instant>);

impl FirstPicture {
    fn overdue(&mut self, now: Instant, has_picture: bool) -> bool {
        if has_picture {
            self.0 = None;
            return false;
        }
        now.duration_since(*self.0.get_or_insert(now)) >= Duration::from_secs(4)
    }
}

const UNLOCK_MIN_WAIT: Duration = Duration::from_millis(1200);
const UNLOCK_MAX_WAIT: Duration = Duration::from_millis(2200);
const UNLOCK_STABLE_QUIET: Duration = Duration::from_millis(250);
const UNLOCK_OBSERVE_TIMEOUT: Duration = Duration::from_millis(5000);
/// Lets the new scale settle first.
const SEARCH_RESTART_AFTER_SCALE: Duration = Duration::from_secs(2);
/// The shell starts its search box a few seconds after the desktop appears.
const SEARCH_RESTART_AFTER_SIGN_IN: Duration = Duration::from_secs(8);
/// The lock screen's first page may need Ctrl+Alt+Del more than once (the service repeats it).
const UNLOCK_CURTAIN_TIMEOUT: Duration = Duration::from_millis(8000);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnlockPhase {
    WaitingLogonUI,
    WaitingUnlock,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnlockAction {
    Wait,
    TypeNow,
    DoneOk,
    DoneFailed(&'static str),
}

struct PendingUnlock {
    password: Vec<u8>,
    phase: UnlockPhase,
    started_at: Instant,
    last_frame_at: Instant,
    typed_at: Option<Instant>,
}

impl PendingUnlock {
    fn new(password: Vec<u8>, now: Instant) -> Self {
        Self {
            password,
            phase: UnlockPhase::WaitingLogonUI,
            started_at: now,
            last_frame_at: now,
            typed_at: None,
        }
    }

    fn note_frame(&mut self, now: Instant) {
        self.last_frame_at = now;
    }

    fn clear_secret(&mut self) {
        self.password.fill(0);
        self.password.clear();
    }

    fn take_password(&mut self, now: Instant) -> Option<String> {
        let raw = std::mem::take(&mut self.password);
        let s = String::from_utf8(raw).ok();
        self.phase = UnlockPhase::WaitingUnlock;
        self.typed_at = Some(now);
        s
    }

    /// `locked` matters on the Default desktop only: the lock screen's first page is
    /// there, and stays until Ctrl+Alt+Del has taken it to the password box.
    fn poll(&self, now: Instant, desktop: &str, locked: bool) -> UnlockAction {
        if desktop == "default" && !locked {
            return UnlockAction::DoneOk;
        }
        if desktop == "default" || desktop == "unknown" {
            let since = self.typed_at.unwrap_or(self.started_at);
            let limit = if self.typed_at.is_some() { UNLOCK_OBSERVE_TIMEOUT } else { UNLOCK_CURTAIN_TIMEOUT };
            return if now.saturating_duration_since(since) >= limit {
                UnlockAction::DoneFailed("still-locked")
            } else {
                UnlockAction::Wait
            };
        }
        if desktop != "winlogon" {
            return UnlockAction::DoneFailed("still-locked");
        }
        match self.phase {
            UnlockPhase::WaitingLogonUI => {
                let elapsed = now.saturating_duration_since(self.started_at);
                let quiet = now.saturating_duration_since(self.last_frame_at);
                if elapsed >= UNLOCK_MIN_WAIT
                    && (quiet >= UNLOCK_STABLE_QUIET || elapsed >= UNLOCK_MAX_WAIT)
                {
                    UnlockAction::TypeNow
                } else {
                    UnlockAction::Wait
                }
            }
            UnlockPhase::WaitingUnlock => {
                let waited = self
                    .typed_at
                    .map_or(Duration::ZERO, |t| now.saturating_duration_since(t));
                if waited >= UNLOCK_OBSERVE_TIMEOUT {
                    UnlockAction::DoneFailed("still-locked")
                } else {
                    UnlockAction::Wait
                }
            }
        }
    }
}

impl Drop for PendingUnlock {
    fn drop(&mut self) {
        self.clear_secret();
    }
}

/// Privacy without a virtual monitor: the physical screens are the ones being controlled. Black
/// them at the video card, below the Start menu, consent prompts and the pointer; a plain black
/// window, which is under all three, is only for screens that refuse that. Returns why part of
/// the desktop can then be seen there, for both ends to be told; "" when nothing can.
fn cover_controlled_screens(
    shield: &mut PrivacyShield,
    vdd: &mut VddSession,
    restart_pending: bool,
) -> &'static str {
    let covered = gamma::supported()
        .and_then(|()| vdd.watch_blackout())
        .and_then(|()| shield.engage_cover(true));
    match covered {
        Ok(()) => {
            log_agent_line("physical screens blacked out while being controlled");
            ""
        }
        Err(e) => {
            log_agent_line(&format!(
                "physical screens only covered by a window, menus, prompts and the pointer show: {e}"
            ));
            shield.set_enabled(true);
            exposure(vdd::hdr_active().unwrap_or(false), restart_pending)
        }
    }
}

/// HDR first: restarting does not help while it is on.
fn exposure(hdr: bool, restart_pending: bool) -> &'static str {
    match (hdr, restart_pending) {
        (true, _) => "hdr",
        (_, true) => "restart",
        _ => "unsupported",
    }
}

fn run_agent(cli: CliArgs) -> Result<(), String> {
    let transport = if let Some(ref p) = cli.pipe {
        IpcTransport::connect_pipe(p)?
    } else {
        IpcTransport::connect_tcp(cli.tcp.as_deref().unwrap())?
    };

    // Reverse drop order keeps the overlay and input hooks alive throughout
    // lock confirmation and display restoration, including early returns.
    // Declared first so this computer stays silent until the session is locked.
    let local_mute = (!cli.synthetic && audio::process_loopback_available())
        .then(mute::LocalMute::engage);
    // Right after a sign-in the unlocked desktop is on the physical screens: black them
    // before display recovery and the encoder probe, which take seconds.
    let mut hold = (!cli.synthetic && cli.signed_in && cli.privacy).then(|| {
        log_agent_line("privacy: physical screens held black after sign-in");
        gamma::Hold::start()
    });
    let mut shield = PrivacyShield::new();
    let mut blocker = PhysicalInputBlocker::new();
    // Privacy is engaged again just below, and failing that still locks.
    let mut vdd = VddSession::new(cli.synthetic, !(cli.signed_in && cli.privacy))?;
    vdd.prefer_size(cli.display_size, cli.display_hz, cli.display_scale);
    let virtual_ok = vdd.is_available();

    let mut source: Box<dyn FrameSource> = if cli.synthetic {
        Box::new(SyntheticCapturer::new(
            cli.width,
            cli.height,
            cli.static_after,
            cli.tiny_every_ms,
        ))
    } else {
        Box::new(DxgiCapturer::new()?)
    };

    let encoders = probe_hardware_encoders();
    let mut exposed = "";
    if cli.privacy && !cli.synthetic {
        blocker.set_enabled(true);
        if blocker.ready() {
            vdd.arm_privacy();
            // Prefer leaving the physical screens connected and black, with the
            // icon shown now and then; disconnect them where gamma cannot do it.
            let mut covered = false;
            if virtual_ok {
                let beside = gamma::supported()
                    .and_then(|()| shield.engage_cover(false))
                    .and_then(|()| vdd.start_beside_physical(source.as_mut()));
                match beside {
                    Ok(()) => covered = true,
                    Err(e) => {
                        log_agent_line(&format!("physical screen cover not used: {e}"));
                        shield.set_enabled(false);
                    }
                }
            }
            if covered {
                if let Some(hold) = hold.take() {
                    hold.hand_over();
                }
                log_agent_line("physical screens kept connected and blacked out");
            } else if virtual_ok {
                if let Err(e) = vdd.start(source.as_mut(), true) {
                    log_fatal_error(&format!(
                        "vdd privacy start failed, falling back to overlay: {e} ({})",
                        vdd.debug_topology()
                    ));
                    // start() already removed the virtual monitor. Privacy stays
                    // required, so later resizes try to isolate, never to extend.
                    exposed = cover_controlled_screens(&mut shield, &mut vdd, cli.gamma_restart_pending);
                    covered = exposed.is_empty();
                }
            } else {
                exposed = cover_controlled_screens(&mut shield, &mut vdd, cli.gamma_restart_pending);
                covered = exposed.is_empty();
            }
            if covered {
                if let Some(hold) = hold.take() {
                    hold.hand_over();
                }
            }
        }
        // Where the gamma cover was not used, the screens are protected the other way now.
        drop(hold.take());
    } else if virtual_ok {
        if let Err(e) = vdd.start(source.as_mut(), false) {
            log_fatal_error(&format!(
                "vdd headless start failed: {e} ({})",
                vdd.debug_topology()
            ));
            vdd.abort_privacy();
        }
    }
    let mut injector = InputInjector::new();
    injector.set_displays(source.displays(), source.active_display_id());

    // 1. Send CaptureHello (101) with real probed hardware encoders + actual privacy & capabilities.
    let privacy_state = |shield: &PrivacyShield, blocker: &PhysicalInputBlocker, vdd: &VddSession| {
        if cli.privacy && !blocker.ready() {
            "failed"
        } else if vdd.private() {
            if vdd.isolated() { "idd_off" } else { "failed" }
        } else {
            shield.mode_label()
        }
    };
    let mut reported = privacy_state(&shield, &blocker, &vdd);
    let hello = CaptureHello {
        os: "windows",
        video_protocol: vec![1, 2],
        video_encoders: encoders,
        privacy: reported.to_owned(),
        privacy_exposed: exposed,
        local_privacy_recovery: true,
        clipboard: false,
        clipboard_image: false,
        audio: true,
        files: false,
    };
    transport
        .outgoing
        .send(Frame::json(TYPE_CAPTURE_HELLO, &hello))
        .map_err(|_| "IPC closed before CaptureHello")?;

    let mut announced_display = source.active_display_id();
    let displays = display_payload(&vdd, announced_display, source.displays(), virtual_ok, false, cli.display_hz);
    transport
        .outgoing
        .send(Frame::json(TYPE_DISPLAYS, &displays))
        .map_err(|_| "IPC closed before Displays")?;

    // 2. Main loop: wait for TypeVideoSelect (V2) or legacy TypeConfig (V1) before encoding!
    const MAX_CONSECUTIVE_ENCODE_ERRORS: u32 = 3;
    let mut gen_tracker = GenerationTracker::default();
    let mut encoder: Option<Worker> = None;
    let mut audio_worker: Option<AudioWorker> = None;
    let mut stopping = false;
    let mut privacy_checked = Instant::now();
    let mut privacy_retry_since: Option<Instant> = None;
    let mut arrangement_checked = Instant::now();
    let mut v2_seen = false;
    let mut no_output_since: Option<Instant> = None;
    // Set when an encoder failed and was reported: the daemon is to choose another.
    let mut awaiting_reselect: Option<Instant> = None;
    let mut active_select: Option<VideoSelect> = None;
    let mut legacy_v1_mode = false;
    let mut force_next_keyframe = false;
    let mut last_frame: Option<Arc<CapturedFrame>> = None;
    // Re-encodes of the cached frame still owed after the picture stopped changing.
    let mut refine_left: u32 = 0;
    // Slows an almost still picture down; `unsent` is a change not encoded yet because of it.
    let mut quiet = logic::Quiet::default();
    let mut unsent = false;
    // When to restart the search box so that it picks up the remote screen's scale.
    let mut search_restart_at: Option<Instant> = None;
    let mut consecutive_encode_errors: u32 = 0;
    let mut seq: u32 = 0;
    let session_start = Instant::now();
    let mut last_forced: Option<Instant> = None;
    let mut last_encode_at: Option<Instant> = None;
    let mut last_nudge_at: Option<Instant> = None;
    let mut last_unavail_at: Option<Instant> = None;
    let mut first_picture = FirstPicture::default();
    let mut input_ready = false;
    let mut selection_id = 0;
    let mut last_stats = Instant::now();
    let mut encoded_in_window: u32 = 0;
    let mut encode_ms_sum: f64 = 0.0;
    let mut target_fps: u32 = cli.display_hz;
    // The frame rate a physical screen was last checked against.
    let mut checked_fps = target_fps;
    let mut cap_fps: u32 = 60;
    let mut max_edge: u32 = 2560;
    let mut cap_max_edge: u32 = 8192;
    let mut bitrate: u32 = 6_000_000;
    let mut kf_sec: f64 = 10.0;

    // Independent of video selection, encoder stalls and idle desktops.
    let mut desktop = String::new();
    let mut desktop_checked = Instant::now();
    let mut locked = false;
    let mut pending_unlock: Option<PendingUnlock> = None;
    'session: loop {
        if desktop.is_empty() || desktop_checked.elapsed() >= Duration::from_millis(100) {
            desktop_checked = Instant::now();
            let current = if cli.synthetic { source.current_desktop() } else { capture::input_desktop() };
            let now_locked = !cli.synthetic && privacy::session_locked();
            if desktop != current || locked != now_locked {
                desktop = current;
                locked = now_locked;
                if !reported_locked(&desktop, locked) {
                    vdd.on_unlock();
                    vdd.physical.on_unlock(source.as_mut());
                }
                transport.outgoing.send(Frame::json(protocol::TYPE_USER_STATE,
                    &serde_json::json!({"desktop": desktop, "locked": reported_locked(&desktop, locked)})))
                    .map_err(|_| "desktop state delivery failed")?;
            }
        }
        if vdd.poll_scale(Instant::now(), reported_locked(&desktop, locked)) {
            if vdd.scaled() != 0 {
                search_restart_at = Some(Instant::now() + SEARCH_RESTART_AFTER_SIGN_IN);
            }
            // Deliver the result even when capture is paused or the desktop is static.
            let report = display_payload(
                &vdd, source.active_display_id(), source.displays(), virtual_ok, true, target_fps,
            );
            transport.outgoing.send(Frame::json(TYPE_DISPLAYS, &report))
                .map_err(|_| "DPI report delivery failed")?;
        }
        if vdd.physical.poll(source.as_mut()) {
            search_restart_at = Some(Instant::now() + SEARCH_RESTART_AFTER_SCALE);
            let report = display_payload(
                &vdd, source.active_display_id(), source.displays(), virtual_ok, false, target_fps,
            );
            transport.outgoing.send(Frame::json(TYPE_DISPLAYS, &report))
                .map_err(|_| "scale report delivery failed")?;
        }
        if vdd.physical.take_news() || (vdd.physical.enabled() && target_fps != checked_fps) {
            checked_fps = target_fps;
            let report = display_payload(
                &vdd, source.active_display_id(), source.displays(), virtual_ok, true, target_fps,
            );
            transport.outgoing.send(Frame::json(TYPE_DISPLAYS, &report))
                .map_err(|_| "display report delivery failed")?;
        }
        if search_restart_at.is_some_and(|at| Instant::now() >= at) {
            search_restart_at = None;
            shell::restart_search();
        }
        // Check local physical emergency exit combo (Ctrl+Alt+Shift+Esc) first so a local user
        // can always terminate a privacy session cleanly (lock workstation first, then let daemon end).
        if !cli.synthetic && blocker.take_emergency_exit() {
            stopping = true;
            encoder = None;
            audio_worker = None;
            injector.release_all_pressed();
            lock_workstation_now();
            let _ = transport.outgoing.send(Frame::json(
                TYPE_ERROR,
                &serde_json::json!({
                    "code": "local_emergency_exit",
                    "detail": "local user triggered emergency exit hotkey (Ctrl+Alt+Shift+Esc)",
                }),
            ));
        }

        if cli.privacy && !stopping && (!vdd.private() || !blocker.ready()
            || privacy_checked.elapsed() >= Duration::from_millis(100)) {
            privacy_checked = Instant::now();
            if vdd.private() && blocker.ready() && !vdd.isolated() {
                // During Winlogon -> Default login, Windows may transiently reload the user's
                // display profile or return ACCESS_DENIED from QueryDisplayConfig. Immediately
                // re-enforce single-path private isolation before declaring privacy lost.
                let _ = vdd.reisolate();
            }
            let state = privacy_state(&shield, &blocker, &vdd);
            if state == "idd_off" || state == "overlay" {
                privacy_retry_since = None;
            }
            let transient_retry = state == "failed" && vdd.private() && blocker.ready() && {
                let since = *privacy_retry_since.get_or_insert_with(Instant::now);
                since.elapsed() < Duration::from_millis(800)
            };
            if !transient_retry && (state != reported || state == "failed") {
                reported = state;
                if state != "overlay" && state != "idd_off" {
                    log_fatal_error(&format!(
                        "privacy state failed (blocker_ready={}, vdd_private={}, desktop={}, {})",
                        blocker.ready(),
                        vdd.private(),
                        desktop,
                        vdd.debug_topology()
                    ));
                    stopping = true;
                    encoder = None;
                    audio_worker = None;
                    injector.release_all_pressed();
                    if !cli.synthetic {
                        lock_workstation_now();
                    }
                }
                transport
                    .outgoing
                    .send(Frame::json(
                        TYPE_STATS,
                        &serde_json::json!({"privacy":state}),
                    ))
                    .map_err(|_| "privacy status delivery failed")?;
            }
        }

        // Signing in can make Windows reload a profile with a physical screen primary.
        if !stopping && shield.covering() && vdd.exclusive_display().is_some()
            && arrangement_checked.elapsed() >= Duration::from_millis(500) {
            arrangement_checked = Instant::now();
            if let Err(e) = vdd.reisolate() {
                eprintln!("virtual display could not be made primary: {e}");
            } else if desktop == "default" && vdd.arranged() {
                homing::gather();
            }
        }

        // Drain all pending control frames from daemon without blocking capture.
        for _ in 0..64 {
            match transport.incoming.try_recv() {
                Ok(frame) => match frame.frame_type {
                    TYPE_PING => {
                        let _ = transport.outgoing.send(Frame::empty(TYPE_PONG));
                    }
                    TYPE_BYE => {
                        // Leaving waits for the encoder thread, so say if it is not answering.
                        if let Some(since) = encoder.as_ref().and_then(|e| e.pending) {
                            log_agent_line(&format!(
                                "asked to stop with a frame in the encoder for {} ms",
                                since.elapsed().as_millis()
                            ));
                        }
                        return Ok(());
                    }
                    _ if stopping => {}
                    TYPE_INPUT | TYPE_SYSTEM_ACTION if cli.privacy && reported != "overlay" && reported != "idd_off" => {}
                    TYPE_KEYFRAME => {
                        force_next_keyframe = true;
                    }
                    TYPE_INPUT if !input_ready => {}
                    TYPE_INPUT => {
                        if let Some(mut u) = pending_unlock.take() {
                            // User manually interacted with the lock screen: yield control immediately.
                            u.clear_secret();
                        }
                        quiet.input(Instant::now());
                        gamma::note_input();
                        if let Some(ev) = parse_input_event(&frame.payload) {
                            if !cli.synthetic {
                                injector.dispatch(ev);
                            }
                        }
                    }
                    TYPE_UNLOCK => {
                        if let Some(mut prev) = pending_unlock.take() {
                            prev.clear_secret();
                        }
                        let cur_desk = if cli.synthetic {
                            source.current_desktop()
                        } else {
                            capture::input_desktop()
                        };
                        let at_lock = cur_desk == "winlogon"
                            || (cur_desk == "default" && !cli.synthetic && privacy::session_locked());
                        if !at_lock {
                            let mut secret = frame.payload;
                            secret.fill(0);
                            let _ = transport.outgoing.send(Frame::json(
                                TYPE_UNLOCK_RESULT,
                                &serde_json::json!({"ok": false, "reason": "not-locked"}),
                            ));
                        } else if frame.payload.is_empty()
                            || frame.payload.len() > 256
                            || std::str::from_utf8(&frame.payload).is_err()
                        {
                            let mut secret = frame.payload;
                            secret.fill(0);
                            let _ = transport.outgoing.send(Frame::json(
                                TYPE_UNLOCK_RESULT,
                                &serde_json::json!({"ok": false, "reason": "unsupported_characters"}),
                            ));
                        } else {
                            pending_unlock = Some(PendingUnlock::new(frame.payload, Instant::now()));
                        }
                    }
                    TYPE_SYSTEM_ACTION => {
                        if let Ok(act) = serde_json::from_slice::<SystemAction>(&frame.payload) {
                            gamma::note_input();
                            if !cli.synthetic {
                                injector.dispatch_system_action(&act.action);
                            }
                        }
                    }
                    TYPE_PRIVACY_CONTROL => {
                        if let Ok(pc) = serde_json::from_slice::<PrivacyControl>(&frame.payload) {
                            if pc.lock_now && !cli.synthetic {
                                stopping = true;
                                encoder = None;
                                audio_worker = None;
                                injector.release_all_pressed();
                                lock_workstation_now();
                            }
                            // Privacy is fixed at process launch. The daemon replays
                            // its initial value during every handshake, including off.
                            if pc.on != cli.privacy && !cli.synthetic {
                                return Err("privacy change requires a new session".into());
                            }
                        }
                    }
                    TYPE_VIDEO_SELECT => {
                        if let Ok(sel) = serde_json::from_slice::<VideoSelect>(&frame.payload) {
                            legacy_v1_mode = false;
                            v2_seen = true;
                            no_output_since = None;
                            cap_fps = if sel.cap_fps > 0 {
                                sel.cap_fps.clamp(1, 120)
                            } else {
                                sel.fps.clamp(1, 120)
                            };
                            target_fps = sel.fps.clamp(1, cap_fps);
                            bitrate = sel.bitrate.clamp(200_000, 50_000_000);
                            cap_max_edge = if sel.cap_max_edge > 0 {
                                sel.cap_max_edge.clamp(320, 7680)
                            } else {
                                sel.max_edge.clamp(320, 7680)
                            };
                            max_edge = sel.max_edge.clamp(320, cap_max_edge);
                            kf_sec = sel.keyframe_seconds.clamp(0.5, 30.0);
                            selection_id = sel.selection_id;
                            active_select = Some(sel);
                            consecutive_encode_errors = 0;
                            if encoder.take().is_some_and(|e| e.pending.is_some()) {
                                source.retire_snapshot(&mut last_frame);
                            }
                            force_next_keyframe = true;
                        }
                    }
                    TYPE_CONFIG => {
                        if let Ok(cfg) = serde_json::from_slice::<ConfigUpdate>(&frame.payload) {
                            if let Some(br) = cfg.bitrate {
                                let next = br.clamp(200_000, 50_000_000);
                                if next > bitrate {
                                    // What a still screen shows was made with fewer bits.
                                    refine_left = refine_frames(target_fps);
                                    quiet.restart();
                                }
                                bitrate = next;
                            }
                            if let Some(fps) = cfg.fps {
                                target_fps = fps.clamp(1, cap_fps);
                            }
                            if let Some(me) = cfg.max_edge {
                                max_edge = me.clamp(320, cap_max_edge);
                            }
                            if let Some(kf) = cfg.keyframe_seconds {
                                kf_sec = kf.clamp(0.5, 30.0);
                            }
                            // Only enter V1 legacy mode if V2 select has never been received.
                            if !v2_seen {
                                legacy_v1_mode = true;
                            }
                        }
                    }
                    TYPE_SELECT_DISPLAY => {
                        if let Ok(sel) = serde_json::from_slice::<SelectDisplay>(&frame.payload) {
                            if sel.id != 0
                                && sel.id == source.active_display_id()
                                && last_frame.is_some()
                            {
                                // Already capturing this display with a valid cached frame:
                                // emit a fresh keyframe without tearing down the encoder or stalling a static desktop.
                                force_next_keyframe = true;
                            } else {
                                injector.release_all_pressed();
                                input_ready = false;
                                if encoder.take().is_some_and(|e| e.pending.is_some()) {
                                    source.retire_snapshot(&mut last_frame);
                                }
                                last_frame = None;
                                no_output_since = None;
                                force_next_keyframe = true;
                                if let Err(detail) = source.select_display(sel.id) {
                                    let _ = transport.outgoing.send(Frame::json(
                                        TYPE_ERROR,
                                        &serde_json::json!({
                                            "code": "display_switch_failed",
                                            "display_id": sel.id,
                                            "request_id": sel.request_id,
                                            "detail": detail,
                                        }),
                                    ));
                                }
                                injector.set_displays(source.displays(), source.active_display_id());
                            }
                        }
                    }
                    TYPE_VIRTUAL_DISPLAY => {
                        if !cli.synthetic && virtual_ok {
                            if let Ok(req) = serde_json::from_slice::<VirtualDisplayReq>(&frame.payload) {
                                injector.release_all_pressed();
                                input_ready = false;
                                if encoder.take().is_some_and(|e| e.pending.is_some()) {
                                    source.retire_snapshot(&mut last_frame);
                                }
                                last_frame = None;
                                no_output_since = None;
                                force_next_keyframe = true;
                                let scale_before = vdd.scaled();
                                let change = if req.off {
                                    vdd.off(source.as_mut())
                                } else {
                                    vdd.resize(source.as_mut(), req.w, req.h, target_fps, req.scale)
                                };
                                log_agent_line(&format!(
                                    "virtual display request {}x{}@{} off={}: {change:?} ({})",
                                    req.w,
                                    req.h,
                                    req.scale,
                                    req.off,
                                    vdd.debug_topology()
                                ));
                                if vdd.private() && !vdd.isolated() {
                                    return Err(format!(
                                        "virtual display privacy lost (change={change:?}, req={}x{}@{}, {})",
                                        req.w,
                                        req.h,
                                        req.scale,
                                        vdd.debug_topology()
                                    ));
                                }
                                if req.off && scale_before != 0 {
                                    search_restart_at = Some(Instant::now() + SEARCH_RESTART_AFTER_SCALE);
                                }
                                if let Err(detail) = change {
                                    let _ = transport.outgoing.send(Frame::json(
                                        TYPE_ERROR,
                                        &serde_json::json!({"code":"virtual_display_failed","detail":detail}),
                                    ));
                                }
                                announced_display = source.active_display_id();
                                let updated = source.displays();
                                injector.set_displays(updated.clone(), announced_display);
                                let _ = transport.outgoing.send(Frame::json(
                                    TYPE_DISPLAYS,
                                    &display_payload(&vdd, announced_display, updated, virtual_ok, false, target_fps),
                                ));
                            }
                        }
                    }
                    // Only without a virtual monitor: the physical screen itself is set.
                    TYPE_DISPLAY_MODE if vdd.physical.enabled() => {
                        if let Ok(req) = serde_json::from_slice::<DisplayModeReq>(&frame.payload) {
                            injector.release_all_pressed();
                            input_ready = false;
                            if encoder.take().is_some_and(|e| e.pending.is_some()) {
                                source.retire_snapshot(&mut last_frame);
                            }
                            last_frame = None;
                            no_output_since = None;
                            force_next_keyframe = true;
                            let layout = |s: &dyn FrameSource| -> Vec<_> {
                                s.displays().iter().map(|d| (d.x, d.y, d.w, d.h)).collect()
                            };
                            let before = layout(source.as_ref());
                            // Without the watchdog a crash would leave the screen changed.
                            let change = vdd.watch_blackout().and_then(|()| {
                                vdd.physical.request(source.as_mut(), req.id, (req.w, req.h), req.scale)
                            });
                            log_agent_line(&format!(
                                "display mode request {}x{}@{}: {change:?}",
                                req.w, req.h, req.scale
                            ));
                            if shield.active() && !shield.covering() && layout(source.as_ref()) != before {
                                // The plain black window was sized for the old layout.
                                shield.reattach_desktop();
                            }
                            if vdd.physical.scale_touched() {
                                search_restart_at = Some(Instant::now() + SEARCH_RESTART_AFTER_SCALE);
                            }
                            if let Err(detail) = change {
                                let _ = transport.outgoing.send(Frame::json(
                                    TYPE_ERROR,
                                    &serde_json::json!({"code":"display_mode_failed","detail":detail}),
                                ));
                            }
                            announced_display = source.active_display_id();
                            let updated = source.displays();
                            injector.set_displays(updated.clone(), announced_display);
                            let _ = transport.outgoing.send(Frame::json(
                                TYPE_DISPLAYS,
                                &display_payload(&vdd, announced_display, updated, virtual_ok, false, target_fps),
                            ));
                        }
                    }
                    TYPE_AUDIO_ON => {
                        if let Ok(req) = serde_json::from_slice::<AudioOn>(&frame.payload) {
                            if req.on {
                                if audio_worker.is_none() {
                                    audio_worker = Some(AudioWorker::start(
                                        transport.outgoing.clone(),
                                        session_start,
                                        cli.synthetic,
                                        local_mute.is_some(),
                                    ));
                                }
                            } else {
                                audio_worker = None;
                            }
                        }
                    }
                    TYPE_FILES_ON => {}
                    _ => {}
                },
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break 'session,
            }
        }

        if transport.outgoing.closed() {
            break 'session;
        }
        if stopping {
            if let Some(mut u) = pending_unlock.take() {
                u.clear_secret();
            }
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        if let Some(action) = pending_unlock
            .as_ref()
            .map(|u| u.poll(Instant::now(), &desktop, locked))
        {
            match action {
                UnlockAction::Wait => {}
                UnlockAction::TypeNow => {
                    let live_desk = if cli.synthetic {
                        source.current_desktop()
                    } else {
                        capture::input_desktop()
                    };
                    if live_desk != "winlogon" {
                        if let Some(mut u) = pending_unlock.take() {
                            u.clear_secret();
                        }
                        let _ = transport.outgoing.send(Frame::json(
                            TYPE_UNLOCK_RESULT,
                            &serde_json::json!({"ok": live_desk == "default", "reason": if live_desk == "default" { "" } else { "still-locked" }}),
                        ));
                    } else if let Some(u) = pending_unlock.as_mut() {
                        if let Some(mut pw) = u.take_password(Instant::now()) {
                            if !cli.synthetic {
                                // The box can be on screen without the keyboard (logon.rs).
                                // The lock screen's first page has no box. Typing there only lifts
                                // it, and what follows is lost in the animation: lift it with a
                                // click and look again.
                                let mut found = logon::password_box();
                                for _ in 0..2 {
                                    if found.is_some() {
                                        break;
                                    }
                                    log_agent_line("unlock: no password box yet, clicking the screen");
                                    injector.click_screen_center();
                                    std::thread::sleep(Duration::from_millis(900));
                                    found = logon::password_box();
                                }
                                match found {
                                    Some(at) => {
                                        log_agent_line("unlock: clicking the password box");
                                        let ready = logon::click_until_ready(at, |(x, y)| {
                                            injector.click_screen_point(x, y);
                                        });
                                        if !ready {
                                            log_agent_line("unlock: password box never took the keyboard, typing anyway");
                                        }
                                    }
                                    None => log_agent_line("unlock: typing without a password box"),
                                }
                                injector.inject_unlock_password(&pw);
                            }
                            unsafe {
                                pw.as_bytes_mut().fill(0);
                            }
                        }
                    }
                }
                UnlockAction::DoneOk => {
                    if let Some(mut u) = pending_unlock.take() {
                        u.clear_secret();
                    }
                    let _ = transport.outgoing.send(Frame::json(
                        TYPE_UNLOCK_RESULT,
                        &serde_json::json!({"ok": true}),
                    ));
                }
                UnlockAction::DoneFailed(reason) => {
                    if let Some(mut u) = pending_unlock.take() {
                        u.clear_secret();
                    }
                    let _ = transport.outgoing.send(Frame::json(
                        TYPE_UNLOCK_RESULT,
                        &serde_json::json!({"ok": false, "reason": reason}),
                    ));
                }
            }
        }
        if let Some(enc) = encoder.as_mut().filter(|enc| enc.pending.is_some()) {
            let started = enc.pending.unwrap();
            let failure = match enc.poll() {
                None => {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                Some(Event::Ready(cfg)) => {
                    last_encode_at = enc.pending;
                    gen_tracker.allocate_next(cfg.generation);
                    if active_select.is_some() {
                        #[derive(serde::Serialize)]
                        struct SelectedConfig<'a> {
                            selection_id: u64,
                            #[serde(flatten)]
                            config: &'a VideoConfig,
                        }
                        let selected = SelectedConfig { selection_id, config: &cfg };
                        transport
                            .outgoing
                            .send(Frame::json(TYPE_VIDEO_CONFIG, &selected))
                            .map_err(|_| "IPC config failed")?;
                    }
                    continue;
                }
                Some(Event::Failed(err)) => Some(err),
                Some(Event::Output(pkt)) => {
                    if let Some(pkt) = pkt.filter(|p| !force_next_keyframe || p.keyframe) {
                        seq = seq.wrapping_add(1);
                        quiet.output(pkt.data.len(), pkt.keyframe, enc.config.width, enc.config.height);
                        encoded_in_window += 1;
                        encode_ms_sum += started.elapsed().as_secs_f64() * 1000.0;
                        let active_disp = source.active_display_id();
                        let frame = if active_select.is_some() {
                            Frame {
                                frame_type: TYPE_VIDEO_V2,
                                payload: encode_v2_video_frame(
                                    active_disp,
                                    seq,
                                    pkt.pts_us,
                                    pkt.keyframe,
                                    enc.config.codec_id,
                                    enc.config.generation,
                                    &pkt.data,
                                ),
                            }
                        } else {
                            Frame {
                                frame_type: TYPE_VIDEO_V1,
                                payload: encode_v1_video_frame(
                                    active_disp,
                                    seq,
                                    pkt.pts_us,
                                    pkt.keyframe,
                                    &pkt.data,
                                ),
                            }
                        };
                        let sent = transport.outgoing.send(frame).is_ok();
                        input_ready |= sent && pkt.keyframe;
                        force_next_keyframe = !sent;
                        no_output_since = None;
                        consecutive_encode_errors = 0;
                        None
                    } else {
                        // No output or still waiting for a clean point. Resubmit even on an idle desktop.
                        force_next_keyframe = true;
                        if enc.awaiting_first_frame() {
                            enc.first_frame_timeout()
                        } else {
                            (no_output_since.get_or_insert(started).elapsed()
                                >= Duration::from_millis(1200))
                            .then_some(Failure::NoOutput)
                        }
                    }
                }
            };
            if let Some(err) = failure {
                consecutive_encode_errors += 1;
                log_agent_line(&format!(
                    "encoder: {err:?} after {} ms ({} {}x{}@{}, desktop {desktop})",
                    started.elapsed().as_millis(),
                    enc.config.codec,
                    enc.config.width,
                    enc.config.height,
                    enc.config.fps
                ));
                if !enc.ready
                    || !matches!(err, Failure::Encode(_))
                    || consecutive_encode_errors >= MAX_CONSECUTIVE_ENCODE_ERRORS
                {
                    report_failure(&transport, &enc.config, enc.ready, err, selection_id)?;
                    active_select = None;
                    legacy_v1_mode = false;
                    awaiting_reselect = Some(Instant::now());
                }
                encoder = None;
                source.retire_snapshot(&mut last_frame);
                force_next_keyframe = true;
                no_output_since = None;
            }
            continue;
        }

        // Wait gently until daemon instructs V2 TypeVideoSelect (or legacy V1 TypeConfig).
        if active_select.is_none() && !legacy_v1_mode {
            // Heartbeats still pass while no picture does, so nothing else would end this.
            if awaiting_reselect.is_some_and(|t| t.elapsed() >= RESELECT_WAIT) {
                return Err("no encoder was chosen after the last one failed".into());
            }
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        awaiting_reselect = None;

        // If our bounded IPC queue evicted a video frame under backpressure, force keyframe recovery.
        if transport.outgoing.take_media_evicted() {
            force_next_keyframe = true;
        }

        if force_next_keyframe
            && last_forced.is_some_and(|t| t.elapsed() < Duration::from_millis(80))
        {
            std::thread::sleep(Duration::from_millis(3));
            continue;
        }
        let need_refresh = encoder.is_none()
            || force_next_keyframe
            || last_frame.as_ref().is_some_and(|lf| {
                let (ew, eh) = video_size(lf.width, lf.height, max_edge, active_select.as_ref());
                encoder.as_ref().is_some_and(|e| {
                    e.src != (lf.width, lf.height)
                        || (e.config.width, e.config.height, e.config.fps) != (ew, eh, target_fps)
                })
            });

        // Real target FPS pacing (applies to both high-refresh 144Hz/240Hz real desktops and synthetic mode).
        // Sleep in <=5ms slices so control/input/emergency-exit frames stay ultra-responsive.
        let target_period = Duration::from_micros(1_000_000 / (target_fps.max(1) as u64));
        if let Some(prev) = last_encode_at {
            let elapsed = prev.elapsed();
            if elapsed < target_period {
                let rem = target_period - elapsed;
                std::thread::sleep(rem.min(Duration::from_millis(5)));
                continue;
            }
        }

        let frame_interval_ms = if need_refresh {
            1
        } else {
            (1000 / target_fps.max(1)).clamp(8, 100)
        };
        let step = source.acquire(frame_interval_ms)?;
        let active = source.active_display_id();
        let changed = source.take_displays_changed();
        if vdd.private() && (changed.is_some() || active != announced_display) && !vdd.isolated() {
            let _ = vdd.reisolate();
            if !vdd.isolated() {
                return Err(format!(
                    "privacy lost during display change ({})",
                    vdd.debug_topology()
                ));
            }
        }
        if changed.is_some() || active != announced_display {
            announced_display = active;
            let updated_displays = changed.unwrap_or_else(|| source.displays());
            injector.set_displays(updated_displays.clone(), active);
            let _ = transport.outgoing.send(Frame::json(
                TYPE_DISPLAYS,
                &display_payload(&vdd, active, updated_displays, virtual_ok, false, target_fps),
            ));
        }
        if let Some(cursor_payload) = source.take_cursor() {
            let _ = transport.outgoing.send(Frame {
                frame_type: TYPE_CURSOR,
                payload: cursor_payload,
            });
        }
        let has_picture = match &step {
            CaptureStep::Frame(_) => true,
            CaptureStep::Idle => last_frame.is_some(),
            _ => false,
        };
        if !has_picture && input_ready {
            input_ready = false;
            injector.release_all_pressed();
        }
        if first_picture.overdue(Instant::now(), has_picture)
            && !matches!(&step, CaptureStep::Unavailable { .. })
            && last_unavail_at.map_or(true, |t| t.elapsed() >= Duration::from_secs(3))
        {
            last_unavail_at = Some(Instant::now());
            let _ = transport.outgoing.send(Frame::json(
                TYPE_ERROR,
                &serde_json::json!({
                    "code": if source.displays().is_empty() { "no_display" } else { "capture_unavailable" },
                    "detail": "no usable desktop frame within four seconds",
                }),
            ));
        }
        let encode_now = match step {
            CaptureStep::Reset => {
                // A lost duplication surface is not an idle desktop or a desktop switch.
                if encoder.take().is_some_and(|e| e.pending.is_some()) {
                    source.retire_snapshot(&mut last_frame);
                }
                last_frame = None;
                no_output_since = None;
                force_next_keyframe = true;
                injector.release_all_pressed();
                injector.set_displays(source.displays(), source.active_display_id());
                continue;
            }
            CaptureStep::Unavailable { code, detail } => {
                if encoder.take().is_some_and(|e| e.pending.is_some()) {
                    source.retire_snapshot(&mut last_frame);
                }
                last_frame = None;
                no_output_since = None;
                injector.release_all_pressed();
                if last_unavail_at.map_or(true, |t| t.elapsed() >= Duration::from_secs(3)) {
                    last_unavail_at = Some(Instant::now());
                    let _ = transport.outgoing.send(Frame::json(
                        TYPE_ERROR,
                        &serde_json::json!({
                            "code": code,
                            "detail": detail,
                        }),
                    ));
                }
                continue;
            }
            CaptureStep::DesktopSwitched(_new_desk) => {
                desktop.clear();
                // Never reuse a cached frame across desktop switches (Default <-> Winlogon)!
                if encoder.take().is_some_and(|e| e.pending.is_some()) {
                    source.retire_snapshot(&mut last_frame);
                }
                last_frame = None;
                no_output_since = None;
                injector.release_all_pressed();
                injector.set_displays(source.displays(), source.active_display_id());
                if !cli.synthetic {
                    blocker.reattach_desktop();
                    shield.reattach_desktop();
                }
                force_next_keyframe = true;
                continue;
            }
            CaptureStep::Idle => {
                if need_refresh {
                    if last_frame.is_some() {
                        // Static desktop instant recovery: re-encode cached frame from current desktop.
                        true
                    } else {
                        if !cli.synthetic
                            && !source.displays().is_empty()
                            && last_nudge_at
                                .map_or(true, |t| t.elapsed() >= Duration::from_millis(500))
                        {
                            send_harmless_wake_nudge();
                            last_nudge_at = Some(Instant::now());
                        }
                        false
                    }
                } else if refine_left > 0
                    && !quiet.slowed(Instant::now())
                    && encoder.is_some()
                    && last_frame.is_some()
                {
                    true
                } else if unsent && quiet.due(Instant::now(), last_encode_at) {
                    // The last small change must reach the screen even if nothing follows it.
                    last_frame.is_some()
                } else {
                    // Static desktop with healthy stream: zero encode, zero bandwidth.
                    false
                }
            }
            CaptureStep::Frame(frame) => {
                if let Some(u) = pending_unlock.as_mut() {
                    u.note_frame(Instant::now());
                }
                last_unavail_at = None;
                last_frame = Some(Arc::new(frame));
                unsent = true;
                quiet.picture(Instant::now());
                need_refresh || quiet.due(Instant::now(), last_encode_at)
            }
        };

        if encode_now {
            if let Some(frame) = last_frame.as_ref() {
                let (width, height) =
                    video_size(frame.width, frame.height, max_edge, active_select.as_ref());
                let recreate = encoder.as_ref().is_none_or(|e| {
                    e.src != (frame.width, frame.height)
                        || (e.config.width, e.config.height, e.config.fps)
                            != (width, height, target_fps)
                });
                force_next_keyframe |= recreate;
                last_encode_at = Some(Instant::now());
                let (w, h) = (frame.width, frame.height);
                let enough = if quiet.calm(Instant::now()) {
                    logic::sent_at_once(w, h, bitrate, target_fps)
                } else {
                    0
                };
                let changed = if unsent { source.take_changed_pixels(enough) } else { 0 };
                if need_refresh || logic::needs_sharpening(changed, w, h, bitrate, target_fps) {
                    refine_left = refine_frames(target_fps);
                }
                // While an earlier change is being sharpened, this is one of the repeats that do so.
                quiet.encoding(unsent && refine_left == 0 && logic::tiny_change(changed, w, h));
                refine_left = refine_left.saturating_sub(1);
                unsent = false;
                if force_next_keyframe {
                    last_forced = last_encode_at;
                    quiet.restart();
                }
                let job = Job {
                    frame: Arc::clone(frame),
                    pts: session_start.elapsed().as_micros() as u64,
                    key: force_next_keyframe,
                    bitrate,
                };
                if recreate {
                    let (codec, profile, min_gen) = if let Some(sel) = &active_select {
                        (sel.codec.clone(), sel.profile.clone(), sel.min_generation)
                    } else {
                        ("h264".to_owned(), "main".to_owned(), 1)
                    };
                    let generation = gen_tracker.current().saturating_add(1).max(min_gen);
                    let cfg = VideoConfig {
                        generation,
                        codec_id: protocol::codec_id_for_name(&codec),
                        codec,
                        profile,
                        width,
                        height,
                        fps: target_fps,
                        bitrate,
                        bit_depth: 8,
                        chroma: "420".to_owned(),
                        low_latency: true,
                    };
                    encoder = match Worker::start(cfg.clone(), job, kf_sec) {
                        Ok(worker) => Some(worker),
                        Err(reason) => {
                            report_failure(&transport, &cfg, false, reason, selection_id)?;
                            active_select = None;
                            legacy_v1_mode = false;
                            None
                        }
                    };
                } else if let Some(enc) = encoder.as_mut() {
                    enc.submit(job);
                }
            }
        }

        if last_stats.elapsed() >= Duration::from_secs(1) {
            let secs = last_stats.elapsed().as_secs_f64();
            let avg_enc = if encoded_in_window > 0 {
                encode_ms_sum / (encoded_in_window as f64)
            } else {
                0.0
            };
            let st = StatsPayload {
                desktop: desktop.clone(),
                // Must agree with the state message above: this one repeats every second.
                locked: reported_locked(&desktop, locked),
                privacy: privacy_state(&shield, &blocker, &vdd).to_string(),
                // A later resize can still leave the virtual monitor as the only one.
                privacy_exposed: if vdd.private() { "" } else { exposed },
                fps: ((encoded_in_window as f64 / secs) * 10.0).round() / 10.0,
                encode_ms: (avg_enc * 100.0).round() / 100.0,
                generation: gen_tracker.current(),
                codec: encoder
                    .as_ref()
                    .map(|e| e.config.codec.clone())
                    .unwrap_or_default(),
            };
            let _ = transport.outgoing.send(Frame::json(TYPE_STATS, &st));
            last_stats = Instant::now();
            encoded_in_window = 0;
            encode_ms_sum = 0.0;
        }
    }
    // VddSession owns the release barrier on every exit path.
    injector.release_all_pressed();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_restart_is_only_asked_for_where_it_helps() {
        let pending = |args: &str| parse_args(vec!["--pipe".into(), "x".into(), args.into()]).unwrap().gamma_restart_pending;
        assert!(pending("--gamma-restart-pending") && !pending("--privacy"));
        assert_eq!(exposure(false, true), "restart");
        assert_eq!(exposure(true, true), "hdr");
        assert_eq!(exposure(false, false), "unsupported");
    }
    #[test]
    fn first_picture_timeout_ignores_static_desktops_and_rearms_after_loss() {
        let mut watch = FirstPicture::default();
        let t = Instant::now();
        assert!(!watch.overdue(t, false));
        assert!(!watch.overdue(t + Duration::from_secs(3), false));
        assert!(watch.overdue(t + Duration::from_secs(4), false));
        assert!(!watch.overdue(t + Duration::from_secs(5), true));
        assert!(!watch.overdue(t + Duration::from_secs(65), true));
        assert!(!watch.overdue(t + Duration::from_secs(66), false));
        assert!(watch.overdue(t + Duration::from_secs(70), false));
    }

    #[test]
    fn video_limits_apply_after_portrait_rotation() {
        let sel: VideoSelect=serde_json::from_str(r#"{"codec":"hevc","profile":"main","min_generation":1,"bitrate":4000000,"fps":30,"max_edge":1920,"max_width":1920,"max_height":1080}"#).unwrap();
        assert_eq!(video_size(3840, 2160, 1920, Some(&sel)), (1920, 1080));
        assert_eq!(video_size(2160, 3840, 1920, Some(&sel)), (606, 1080));
    }

    #[test]
    fn pending_unlock_waits_for_logon_ui_and_never_types_on_default_desktop() {
        let t0 = Instant::now();
        let mut u = PendingUnlock::new(b"secret".to_vec(), t0);
        // Never types before 1200ms floor.
        assert_eq!(u.poll(t0 + Duration::from_millis(800), "winlogon", false), UnlockAction::Wait);
        // If frames are still animating at 1300ms, waits for frame quietness up to 2200ms.
        u.note_frame(t0 + Duration::from_millis(1250));
        assert_eq!(u.poll(t0 + Duration::from_millis(1350), "winlogon", false), UnlockAction::Wait);
        // Once quiet >= 250ms after 1200ms floor -> TypeNow!
        assert_eq!(u.poll(t0 + Duration::from_millis(1550), "winlogon", false), UnlockAction::TypeNow);
        // Taking password transitions to WaitingUnlock and clears secret.
        let pw = u.take_password(t0 + Duration::from_millis(1550));
        assert_eq!(pw.as_deref(), Some("secret"));
        assert!(u.password.is_empty());
        // Desktop switching to default completes Ok.
        assert_eq!(u.poll(t0 + Duration::from_millis(2000), "default", false), UnlockAction::DoneOk);
        // Staying on winlogon past 5s completes DoneFailed("still-locked").
        assert_eq!(
            u.poll(t0 + Duration::from_millis(6600), "winlogon", false),
            UnlockAction::DoneFailed("still-locked")
        );
    }

    #[test]
    fn display_hello_reaches_initial_mode_with_legacy_defaults() {
        let parse = |args: &str| parse_args(args.split_whitespace().map(String::from).collect()).unwrap();
        let old = parse("--pipe test --display-size 1920x1080");
        assert_eq!((old.display_hz, old.display_scale), (60, 0));
        let new = parse("--pipe test --display-size 2560x1440 --display-hz 120 --display-scale 150");
        assert_eq!((new.display_size, new.display_hz, new.display_scale), (Some((2560, 1440)), 120, 150));
    }

    #[test]
    fn lock_screen_first_page_is_reported_locked() {
        assert!(reported_locked("default", true));
        assert!(reported_locked("winlogon", false));
        assert!(!reported_locked("default", false));
    }

    #[test]
    fn pending_unlock_waits_for_the_lock_screen_first_page_to_go() {
        let t0 = Instant::now();
        let u = PendingUnlock::new(b"secret".to_vec(), t0);
        let at = |ms| t0 + Duration::from_millis(ms);
        assert_eq!(u.poll(at(500), "default", true), UnlockAction::Wait);
        assert_eq!(u.poll(at(1500), "winlogon", true), UnlockAction::TypeNow);
        assert_eq!(u.poll(at(6000), "default", true), UnlockAction::Wait);
        assert_eq!(u.poll(at(8000), "default", true), UnlockAction::DoneFailed("still-locked"));
    }
}
