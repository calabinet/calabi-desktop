//! Files copied on a remote Mac, pasted into local Finder on macOS.
//!
//! Mirror of Windows' `calabi-paste` + `mesh_files_macpaste.go`, reusing the bundled
//! `CalabiRemoteFiles.app` Finder Sync menu ("Paste Files"). When the remote Mac offers files:
//! 1. We mark `NSPasteboard.generalPasteboard` with `net.calabi.mesh-file-offer = <offer>`.
//! 2. We run `CalabiRemoteFiles.app/Contents/MacOS/RemoteFiles` connected to a per-offer
//!    loopback TCP bridge (`CALABI_FP_PORT` + 64-char `CALABI_FP_TOKEN`).
//! 3. When the user right-clicks a Finder folder and chooses "Paste Files", the host sends
//!    `{"token":"...","op":"paste","offer":"...","destination":"/path"}`. We verify the folder,
//!    start a streaming receive job, and return `{"ok":true}`.
//! 4. `MacSession.tsx` polls `wants` and streams 64 KiB chunks via `data`, which we write into
//!    a unique temp file inside the destination and atomically link/rename to a non-colliding name.

use crate::mac_files::{PasteFile, CHUNK};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

const PASTE_WINDOW: usize = 8;
const PASTE_TIMEOUT: Duration = Duration::from_secs(20);

extern "C" {
    fn calabi_macos_pasteboard_mark_offer(offer_utf8: *const std::ffi::c_char) -> i64;
    fn calabi_macos_pasteboard_clear_offer(expected_change_count: i64);
    #[cfg(not(test))]
    fn calabi_macos_paste_progress_show(
        display_id: u32,
        json_utf8: *const std::ffi::c_char,
        on_cancel: extern "C" fn(),
    );
    #[cfg(not(test))]
    fn calabi_macos_paste_progress_update(json_utf8: *const std::ffi::c_char);
}

#[cfg(not(test))]
extern "C" fn on_progress_cancel() {
    cancel_active_job();
}

#[cfg(not(test))]
fn progress_show(display_id: u32, snap: &str) {
    if let Ok(c) = CString::new(snap) {
        unsafe { calabi_macos_paste_progress_show(display_id, c.as_ptr(), on_progress_cancel) };
    }
}

#[cfg(test)]
fn progress_show(_display_id: u32, _snap: &str) {}

#[cfg(not(test))]
fn progress_update(snap: &str) {
    if let Ok(c) = CString::new(snap) {
        unsafe { calabi_macos_paste_progress_update(c.as_ptr()) };
    }
}

#[cfg(test)]
fn progress_update(_snap: &str) {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Piece {
    index: usize,
    n: u64,
}

struct PasteJob {
    dest: PathBuf,
    file_idx: usize,
    next_write_offset: u64,
    current_tmp: Option<(PathBuf, File)>,
    queued: VecDeque<Piece>,
    inflight: HashSet<Piece>,
    buffered: BTreeMap<Piece, Vec<u8>>,
    next_schedule: Piece,
    last_activity: Instant,
    received: Vec<u64>,
    touched: Vec<usize>,
    last_ui_push: Instant,
}

impl PasteJob {
    fn new(dest: PathBuf, file_count: usize) -> Self {
        Self {
            dest,
            file_idx: 0,
            next_write_offset: 0,
            current_tmp: None,
            queued: VecDeque::new(),
            inflight: HashSet::new(),
            buffered: BTreeMap::new(),
            next_schedule: Piece { index: 0, n: 0 },
            last_activity: Instant::now(),
            received: vec![0; file_count],
            touched: Vec::new(),
            last_ui_push: Instant::now() - Duration::from_secs(1),
        }
    }

    fn mark_touched(&mut self, idx: usize) {
        if !self.touched.contains(&idx) {
            self.touched.push(idx);
        }
    }

    fn cleanup_tmp(&mut self) {
        if let Some((path, file)) = self.current_tmp.take() {
            drop(file);
            let _ = std::fs::remove_file(path);
        }
    }
}

fn progress_snapshot(
    files: &[PasteFile],
    received: &[u64],
    touched: &[usize],
    current: usize,
    finished: bool,
    cancelled: bool,
    failure: Option<&str>,
) -> String {
    json!({
        "names": files.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(),
        "sizes": files.iter().map(|f| f.size).collect::<Vec<_>>(),
        "received": received,
        "touched": touched,
        "current": current.min(files.len().saturating_sub(1)),
        "finished": finished,
        "cancelled": cancelled,
        "failure": failure,
    })
    .to_string()
}

#[cfg(not(test))]
fn cancel_active_job() {
    let state = global();
    let snap = {
        let mut inner = state.inner.lock().unwrap();
        let Some(mut job) = inner.job.take() else {
            return;
        };
        let current = job.file_idx;
        let received = job.received.clone();
        let touched = job.touched.clone();
        job.cleanup_tmp();
        progress_snapshot(&inner.files, &received, &touched, current, false, true, None)
    };
    progress_update(&snap);
}

impl Drop for PasteJob {
    fn drop(&mut self) {
        self.cleanup_tmp();
    }
}

struct HostBridge {
    stop: Arc<AtomicBool>,
    addr: SocketAddr,
    child: Option<Child>,
}

impl HostBridge {
    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Poke the listener so accept() wakes up and observes `stop`.
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(100));
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for HostBridge {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct Inner {
    offer: String,
    files: Vec<PasteFile>,
    pasteboard_change_count: i64,
    job: Option<PasteJob>,
    bridge: Option<HostBridge>,
}

impl Default for Inner {
    fn default() -> Self {
        Self {
            offer: String::new(),
            files: Vec::new(),
            pasteboard_change_count: -1,
            job: None,
            bridge: None,
        }
    }
}

struct MacPasteMacos {
    inner: Mutex<Inner>,
}

fn global() -> &'static Arc<MacPasteMacos> {
    static INSTANCE: OnceLock<Arc<MacPasteMacos>> = OnceLock::new();
    INSTANCE.get_or_init(|| {
        Arc::new(MacPasteMacos {
            inner: Mutex::new(Inner::default()),
        })
    })
}

/// Registers the remote Mac's file offer, marks the local pasteboard, and starts the Finder menu host.
pub fn offer(offer_id: &str, files: Vec<PasteFile>) -> Result<Value, String> {
    let state = global();
    let sanitized: Vec<PasteFile> = files
        .into_iter()
        .map(|f| PasteFile {
            name: sanitize_filename(&f.name),
            size: f.size,
        })
        .collect();

    let c_offer = CString::new(offer_id).map_err(|_| "Invalid offer id".to_string())?;
    let change_count = unsafe { calabi_macos_pasteboard_mark_offer(c_offer.as_ptr()) };
    if change_count < 0 {
        return Err("Clipboard unavailable".into());
    }

    let mut need_bridge = false;
    {
        let mut inner = state.inner.lock().unwrap();
        if let Some(mut old_job) = inner.job.take() {
            old_job.cleanup_tmp();
        }
        inner.offer = offer_id.to_owned();
        inner.files = sanitized;
        inner.pasteboard_change_count = change_count;
        // Re-check if existing host child is still alive.
        if let Some(bridge) = inner.bridge.as_mut() {
            let dead = match bridge.child.as_mut() {
                Some(child) => matches!(child.try_wait(), Ok(Some(_)) | Err(_)),
                None => true,
            };
            if dead {
                inner.bridge = None;
                need_bridge = true;
            }
        } else {
            need_bridge = true;
        }
    }

    if need_bridge {
        match start_bridge(Arc::clone(state)) {
            Ok(bridge) => {
                let mut inner = state.inner.lock().unwrap();
                if inner.offer == offer_id {
                    inner.bridge = Some(bridge);
                }
            }
            Err(err) => {
                log::warn!("mac_paste_macos: Finder menu bridge unavailable: {}", err);
            }
        }
    }

    Ok(json!({ "ok": true }))
}

/// Withdraws the current offer (if matching `offer_id`, or unconditionally when empty),
/// removes any partial temp file, clears the pasteboard if still ours, and stops the Finder host.
pub fn clear(offer_id: &str) -> Result<Value, String> {
    let state = global();
    let (change_count, bridge, interrupted_snap) = {
        let mut inner = state.inner.lock().unwrap();
        if !offer_id.is_empty() && inner.offer != offer_id {
            return Ok(json!({ "ok": true }));
        }
        let mut snap = None;
        if let Some(mut job) = inner.job.take() {
            snap = Some(progress_snapshot(
                &inner.files,
                &job.received,
                &job.touched,
                job.file_idx,
                false,
                false,
                Some("session"),
            ));
            job.cleanup_tmp();
        }
        inner.offer.clear();
        inner.files.clear();
        let cc = inner.pasteboard_change_count;
        inner.pasteboard_change_count = -1;
        (cc, inner.bridge.take(), snap)
    };
    if let Some(snap) = interrupted_snap {
        progress_update(&snap);
    }
    if change_count >= 0 {
        unsafe { calabi_macos_pasteboard_clear_offer(change_count) };
    }
    drop(bridge);
    Ok(json!({ "ok": true }))
}

/// Returns the next batch of 64 KiB reads the active paste job is waiting for.
pub fn wants(offer_id: &str) -> Value {
    let state = global();
    let mut inner = state.inner.lock().unwrap();
    collect_reads(&mut inner, offer_id)
}

/// Accepts one 64 KiB chunk (base64-encoded) from the remote Mac and returns the next reads.
pub fn data(
    offer_id: &str,
    index: usize,
    offset: u64,
    status: u8,
    data_b64: &str,
) -> Result<Value, String> {
    let bytes = if status == 0 {
        decode_base64(data_b64).ok_or_else(|| "Invalid base64 data".to_string())?
    } else {
        Vec::new()
    };
    if bytes.len() as u64 > CHUNK {
        return Err("Invalid file data".into());
    }

    let state = global();
    let mut clear_change_count = -1i64;
    let mut drop_bridge = None;
    let mut ui_snap: Option<String> = None;
    let reply = {
        let mut inner = state.inner.lock().unwrap();
        if offer_id.is_empty() || inner.offer != offer_id {
            return Ok(json!({ "reads": [], "live": false }));
        }
        if status == 2 {
            // Remote offer is gone.
            if let Some(mut job) = inner.job.take() {
                ui_snap = Some(progress_snapshot(
                    &inner.files,
                    &job.received,
                    &job.touched,
                    job.file_idx,
                    false,
                    false,
                    Some("offer"),
                ));
                job.cleanup_tmp();
            }
            inner.offer.clear();
            inner.files.clear();
            clear_change_count = inner.pasteboard_change_count;
            inner.pasteboard_change_count = -1;
            drop_bridge = inner.bridge.take();
            json!({ "reads": [], "live": false })
        } else {
            ui_snap = apply_chunk(&mut inner, index, offset, status, bytes);
            collect_reads(&mut inner, offer_id)
        }
    };

    if let Some(snap) = ui_snap {
        progress_update(&snap);
    }
    if clear_change_count >= 0 {
        unsafe { calabi_macos_pasteboard_clear_offer(clear_change_count) };
    }
    drop(drop_bridge);
    Ok(reply)
}

fn piece_count(files: &[PasteFile], piece: Piece) -> Option<u64> {
    let file = files.get(piece.index)?;
    let start = piece.n.checked_mul(CHUNK)?;
    if start >= file.size {
        return None;
    }
    Some((file.size - start).min(CHUNK))
}

fn fill_queue(files: &[PasteFile], job: &mut PasteJob) {
    while job.queued.len() + job.inflight.len() < PASTE_WINDOW && job.next_schedule.index < files.len() {
        let piece = job.next_schedule;
        let size = files[piece.index].size;
        if piece.n.saturating_mul(CHUNK) >= size {
            job.next_schedule = Piece {
                index: piece.index + 1,
                n: 0,
            };
            continue;
        }
        if !job.inflight.contains(&piece) && !job.buffered.contains_key(&piece) {
            job.queued.push_back(piece);
        }
        job.next_schedule.n += 1;
    }
}

fn advance_zero_byte_files(files: &[PasteFile], job: &mut PasteJob) -> Result<(), String> {
    while job.file_idx < files.len() && files[job.file_idx].size == 0 {
        let idx = job.file_idx;
        job.mark_touched(idx);
        let (tmp_path, tmp_file) = create_temp_file(&job.dest)?;
        drop(tmp_file);
        commit_temp_file(&tmp_path, &job.dest, &files[idx].name)?;
        job.file_idx += 1;
        job.next_write_offset = 0;
    }
    Ok(())
}

fn flush_contiguous(files: &[PasteFile], job: &mut PasteJob) -> Result<bool, String> {
    loop {
        advance_zero_byte_files(files, job)?;
        if job.file_idx >= files.len() {
            return Ok(true);
        }
        let idx = job.file_idx;
        let needed = Piece {
            index: idx,
            n: job.next_write_offset / CHUNK,
        };
        let Some(chunk) = job.buffered.remove(&needed) else {
            return Ok(false);
        };
        job.mark_touched(idx);
        if job.current_tmp.is_none() {
            job.current_tmp = Some(create_temp_file(&job.dest)?);
        }
        if let Some((_, file)) = job.current_tmp.as_mut() {
            file.write_all(&chunk)
                .map_err(|e| format!("write paste chunk: {}", e))?;
        }
        job.next_write_offset += chunk.len() as u64;
        if idx < job.received.len() {
            job.received[idx] = job.next_write_offset.min(files[idx].size);
        }
        if job.next_write_offset >= files[idx].size {
            if let Some((tmp_path, tmp_file)) = job.current_tmp.take() {
                drop(tmp_file);
                commit_temp_file(&tmp_path, &job.dest, &files[idx].name)?;
            }
            job.file_idx += 1;
            job.next_write_offset = 0;
        }
    }
}

fn apply_chunk(
    inner: &mut Inner,
    index: usize,
    offset: u64,
    status: u8,
    bytes: Vec<u8>,
) -> Option<String> {
    let mut job = inner.job.take()?;
    if offset % CHUNK != 0 || index >= inner.files.len() {
        inner.job = Some(job);
        return None;
    }
    let piece = Piece {
        index,
        n: offset / CHUNK,
    };
    if !job.inflight.remove(&piece) {
        inner.job = Some(job);
        return None;
    }
    let expected = piece_count(&inner.files, piece).unwrap_or(0);
    if status != 0 || bytes.len() as u64 != expected {
        log::warn!(
            "mac_paste_macos: aborting paste job (status={}, got={}, expected={})",
            status,
            bytes.len(),
            expected
        );
        let snap = progress_snapshot(
            &inner.files,
            &job.received,
            &job.touched,
            job.file_idx,
            false,
            false,
            Some("source"),
        );
        job.cleanup_tmp();
        return Some(snap);
    }
    job.last_activity = Instant::now();
    job.buffered.insert(piece, bytes);
    let prev_file_idx = job.file_idx;
    match flush_contiguous(&inner.files, &mut job) {
        Ok(true) => {
            log::info!("mac_paste_macos: pasted {} file(s)", inner.files.len());
            let snap = progress_snapshot(
                &inner.files,
                &job.received,
                &job.touched,
                inner.files.len().saturating_sub(1),
                true,
                false,
                None,
            );
            Some(snap)
        }
        Ok(false) => {
            fill_queue(&inner.files, &mut job);
            let should_push =
                job.file_idx != prev_file_idx || job.last_ui_push.elapsed() >= Duration::from_millis(80);
            let snap = if should_push {
                job.last_ui_push = Instant::now();
                Some(progress_snapshot(
                    &inner.files,
                    &job.received,
                    &job.touched,
                    job.file_idx,
                    false,
                    false,
                    None,
                ))
            } else {
                None
            };
            inner.job = Some(job);
            snap
        }
        Err(err) => {
            log::warn!("mac_paste_macos: write failed: {}", err);
            let snap = progress_snapshot(
                &inner.files,
                &job.received,
                &job.touched,
                job.file_idx,
                false,
                false,
                Some("target"),
            );
            job.cleanup_tmp();
            Some(snap)
        }
    }
}

fn collect_reads(inner: &mut Inner, offer_id: &str) -> Value {
    let live = !offer_id.is_empty() && inner.offer == offer_id;
    if !live {
        return json!({ "reads": [], "live": false });
    }
    let Some(job) = inner.job.as_mut() else {
        return json!({ "reads": [], "live": true });
    };
    if !job.inflight.is_empty() && job.last_activity.elapsed() > PASTE_TIMEOUT {
        log::warn!("mac_paste_macos: paste job timed out");
        if let Some(mut stale) = inner.job.take() {
            let snap = progress_snapshot(
                &inner.files,
                &stale.received,
                &stale.touched,
                stale.file_idx,
                false,
                false,
                Some("timeout"),
            );
            stale.cleanup_tmp();
            progress_update(&snap);
        }
        return json!({ "reads": [], "live": true });
    }
    fill_queue(&inner.files, job);
    let mut reads = Vec::new();
    while job.inflight.len() < PASTE_WINDOW {
        let Some(piece) = job.queued.pop_front() else {
            break;
        };
        let Some(count) = piece_count(&inner.files, piece) else {
            continue;
        };
        job.inflight.insert(piece);
        reads.push(json!({
            "index": piece.index,
            "offset": piece.n * CHUNK,
            "count": count,
        }));
    }
    if !reads.is_empty() {
        job.last_activity = Instant::now();
    }
    json!({ "reads": reads, "live": true })
}

fn start_paste_job(state: &MacPasteMacos, offer_id: &str, dest_str: &str, display_id: u32) -> bool {
    let Some(dest) = validate_destination(dest_str) else {
        return false;
    };
    // Reading the directory triggers macOS folder-access authorization if needed.
    if std::fs::read_dir(&dest).is_err() {
        return false;
    }

    let snap = {
        let mut inner = state.inner.lock().unwrap();
        if inner.offer.is_empty() || inner.offer != offer_id || inner.files.is_empty() {
            return false;
        }
        if let Some(existing) = inner.job.as_ref() {
            if existing.last_activity.elapsed() <= PASTE_TIMEOUT {
                return false;
            }
            if let Some(mut stale) = inner.job.take() {
                stale.cleanup_tmp();
            }
        }

        let mut job = PasteJob::new(dest, inner.files.len());
        if let Err(err) = advance_zero_byte_files(&inner.files, &mut job) {
            log::warn!("mac_paste_macos: zero-byte commit failed: {}", err);
            job.cleanup_tmp();
            return false;
        }
        if job.file_idx >= inner.files.len() {
            // Every offered file was 0 bytes and has already been created.
            progress_snapshot(
                &inner.files,
                &job.received,
                &job.touched,
                inner.files.len().saturating_sub(1),
                true,
                false,
                None,
            )
        } else {
            // Verify we can create a temp file in the destination before acknowledging.
            match create_temp_file(&job.dest) {
                Ok(tmp) => job.current_tmp = Some(tmp),
                Err(err) => {
                    log::warn!("mac_paste_macos: cannot write in destination: {}", err);
                    return false;
                }
            }
            job.mark_touched(job.file_idx);
            fill_queue(&inner.files, &mut job);
            let s = progress_snapshot(
                &inner.files,
                &job.received,
                &job.touched,
                job.file_idx,
                false,
                false,
                None,
            );
            inner.job = Some(job);
            s
        }
    };
    progress_show(display_id, &snap);
    true
}

fn validate_destination(path_str: &str) -> Option<PathBuf> {
    if path_str.is_empty() || path_str.len() > 4096 || path_str.contains('\0') {
        return None;
    }
    let path = PathBuf::from(path_str);
    if !path.is_absolute() {
        return None;
    }
    for comp in path.components() {
        if matches!(comp, Component::ParentDir) {
            return None;
        }
    }
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.is_dir() {
        return None;
    }
    Some(path)
}

fn create_temp_file(dest: &Path) -> Result<(PathBuf, File), String> {
    for _ in 0..8 {
        let name = format!(".calabi-paste-{}.tmp", uuid::Uuid::new_v4().simple());
        let path = dest.join(name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
    Err("Could not allocate temp file".into())
}

fn commit_temp_file(tmp: &Path, dest: &Path, raw_name: &str) -> Result<PathBuf, String> {
    let base = sanitize_filename(raw_name);
    let (stem, ext) = split_ext(&base);
    for attempt in 1..=1000u32 {
        let candidate = if attempt == 1 {
            base.clone()
        } else {
            fit_utf8_name(&format!("{} ({})", stem, attempt), ext)
        };
        let target = dest.join(&candidate);
        match std::fs::hard_link(tmp, &target) {
            Ok(()) => {
                let _ = std::fs::remove_file(tmp);
                return Ok(target);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) if e.kind() == std::io::ErrorKind::Unsupported => {
                if std::fs::symlink_metadata(&target).is_ok() {
                    continue;
                }
                std::fs::rename(tmp, &target).map_err(|err| err.to_string())?;
                return Ok(target);
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    Err("Too many duplicate files in destination".into())
}

fn sanitize_filename(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c < ' ' || c == '\x7f' || c == '/' || c == '\\' || c == ':' {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim();
    let safe = if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "_"
    } else if trimmed.starts_with('.') {
        // Avoid accidentally hiding pasted files or creating dotfiles from crafted names.
        return fit_utf8_name(&format!("_{}", &trimmed[1..]), "");
    } else {
        trimmed
    };
    let (stem, ext) = split_ext(safe);
    fit_utf8_name(stem, ext)
}

fn split_ext(name: &str) -> (&str, &str) {
    if let Some(i) = name.rfind('.') {
        if i > 0 && name.len() - i <= 16 {
            return (&name[..i], &name[i..]);
        }
    }
    (name, "")
}

fn fit_utf8_name(stem: &str, ext: &str) -> String {
    let max_bytes = 255usize;
    if stem.len() + ext.len() <= max_bytes {
        return format!("{}{}", stem, ext);
    }
    let budget = max_bytes.saturating_sub(ext.len()).max(1);
    let mut end = 0;
    for (idx, ch) in stem.char_indices() {
        let next = idx + ch.len_utf8();
        if next > budget {
            break;
        }
        end = next;
    }
    let truncated = if end == 0 { "_" } else { &stem[..end] };
    format!("{}{}", truncated, ext)
}

fn locate_remote_files_app() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let bundled = dir.join("CalabiRemoteFiles.app");
            if bundled.join("Contents/MacOS/RemoteFiles").is_file() {
                return Some(bundled);
            }
        }
    }
    let installed = PathBuf::from("/Applications/Calabi.app/Contents/MacOS/CalabiRemoteFiles.app");
    if installed.join("Contents/MacOS/RemoteFiles").is_file() {
        return Some(installed);
    }
    None
}

fn register_finder_extension_once(app: &Path) {
    static REGISTERED: Once = Once::new();
    let app = app.to_path_buf();
    REGISTERED.call_once(move || {
        let appex = app.join("Contents/PlugIns/RemoteMenu.appex");
        if appex.is_dir() {
            let _ = Command::new("/usr/bin/pluginkit")
                .arg("-a")
                .arg(&appex)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let _ = Command::new("/usr/bin/pluginkit")
                .args(["-e", "use", "-i", "net.calabi.rdp-finder-menu.extension"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let lsregister = "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";
        if Path::new(lsregister).is_file() {
            let _ = Command::new(lsregister)
                .arg("-f")
                .arg(&app)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    });
}

fn start_bridge(state: Arc<MacPasteMacos>) -> Result<HostBridge, String> {
    let app = locate_remote_files_app()
        .ok_or_else(|| "CalabiRemoteFiles.app not found".to_string())?;
    let host_bin = app.join("Contents/MacOS/RemoteFiles");
    register_finder_extension_once(&app);

    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    let token = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );

    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let token_clone = token.clone();
    std::thread::Builder::new()
        .name("calabi-mac-paste-bridge".into())
        .spawn(move || {
            for stream in listener.incoming() {
                if stop_flag.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(stream) = stream else {
                    continue;
                };
                let st = Arc::clone(&state);
                let tok = token_clone.clone();
                std::thread::spawn(move || serve_bridge_conn(stream, &tok, &st));
            }
        })
        .map_err(|e| e.to_string())?;

    let child = Command::new(&host_bin)
        .env("CALABI_FP_PORT", addr.port().to_string())
        .env("CALABI_FP_TOKEN", &token)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("spawn CalabiRemoteFiles: {}", e))?;

    Ok(HostBridge {
        stop,
        addr,
        child: Some(child),
    })
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn serve_bridge_conn(mut stream: TcpStream, expected_token: &str, state: &MacPasteMacos) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));

    let mut line = String::new();
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });
    let Ok(n) = reader.read_line(&mut line) else {
        return;
    };
    if n == 0 || line.len() > 16384 || !line.ends_with('\n') {
        return;
    }

    let reply = match serde_json::from_str::<Value>(&line) {
        Ok(req) => {
            let given = req["token"].as_str().unwrap_or("");
            if !constant_time_eq(given.as_bytes(), expected_token.as_bytes()) {
                json!({ "ok": false })
            } else {
                match req["op"].as_str() {
                    Some("catalog") => {
                        let active = !state.inner.lock().unwrap().offer.is_empty();
                        if active {
                            json!({ "ok": true, "files": [] })
                        } else {
                            json!({ "ok": false })
                        }
                    }
                    Some("paste") => {
                        let offer = req["offer"].as_str().unwrap_or("");
                        let dest = req["destination"].as_str().unwrap_or("");
                        let display_id = req["screen"]
                            .as_str()
                            .and_then(|s| s.parse::<u32>().ok())
                            .unwrap_or(0);
                        let accepted = start_paste_job(state, offer, dest, display_id);
                        json!({ "ok": accepted })
                    }
                    _ => json!({ "ok": false }),
                }
            }
        }
        Err(_) => json!({ "ok": false }),
    };

    let mut out = serde_json::to_vec(&reply).unwrap_or_else(|_| b"{}".to_vec());
    out.push(b'\n');
    let _ = stream.write_all(&out);
}

fn decode_base64(input: &str) -> Option<Vec<u8>> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes = input.as_bytes();
    if bytes.is_empty() {
        return Some(Vec::new());
    }
    if bytes.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for (idx, chunk) in bytes.chunks_exact(4).enumerate() {
        let last = idx * 4 + 4 == bytes.len();
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] == b'=' {
            if !last || chunk[3] != b'=' {
                return None;
            }
        } else {
            let c = val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if chunk[3] == b'=' {
                if !last {
                    return None;
                }
            } else {
                let d = val(chunk[3])?;
                out.push((c << 6) | d);
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_filename_strips_paths_and_controls() {
        assert_eq!(sanitize_filename("report.pdf"), "report.pdf");
        assert_eq!(sanitize_filename("../etc/passwd"), "_._etc_passwd");
        assert_eq!(sanitize_filename("a/b:c\\d"), "a_b_c_d");
        assert_eq!(sanitize_filename(".."), "_");
        assert_eq!(sanitize_filename(".hidden"), "_hidden");
        let long = format!("{}.txt", "a".repeat(300));
        let fitted = sanitize_filename(&long);
        assert!(fitted.len() <= 255);
        assert!(fitted.ends_with(".txt"));
    }

    #[test]
    fn decode_base64_roundtrips_and_rejects_bad_input() {
        assert_eq!(decode_base64("").unwrap(), b"");
        assert_eq!(decode_base64("SGVsbG8=").unwrap(), b"Hello");
        assert_eq!(decode_base64("YWJj").unwrap(), b"abc");
        assert!(decode_base64("abc").is_none());
        assert!(decode_base64("ab=c").is_none());
    }

    #[test]
    fn paste_job_writes_chunks_and_avoids_overwriting() {
        let dir = tempfile::tempdir().unwrap();
        // Pre-create an existing file with the same name to verify non-overwriting.
        std::fs::write(dir.path().join("hello.txt"), b"original").unwrap();

        let state = MacPasteMacos {
            inner: Mutex::new(Inner {
                offer: "off1".into(),
                files: vec![
                    PasteFile { name: "hello.txt".into(), size: 11 },
                    PasteFile { name: "empty.txt".into(), size: 0 },
                ],
                ..Inner::default()
            }),
        };
        assert!(start_paste_job(&state, "off1", dir.path().to_str().unwrap(), 0));

        let reply = {
            let mut inner = state.inner.lock().unwrap();
            collect_reads(&mut inner, "off1")
        };
        assert_eq!(reply["live"], true);
        let reads = reply["reads"].as_array().unwrap();
        assert_eq!(reads.len(), 1);
        assert_eq!(reads[0]["index"], 0);
        assert_eq!(reads[0]["offset"], 0);
        assert_eq!(reads[0]["count"], 11);

        {
            let mut inner = state.inner.lock().unwrap();
            apply_chunk(&mut inner, 0, 0, 0, b"hello world".to_vec());
            assert!(inner.job.is_none());
        }

        assert_eq!(std::fs::read(dir.path().join("hello.txt")).unwrap(), b"original");
        assert_eq!(std::fs::read(dir.path().join("hello (2).txt")).unwrap(), b"hello world");
        assert_eq!(std::fs::read(dir.path().join("empty.txt")).unwrap(), b"");
    }

    #[test]
    fn validate_destination_rejects_symlinks_and_parent_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        assert!(validate_destination(real.to_str().unwrap()).is_some());
        assert!(validate_destination(link.to_str().unwrap()).is_none());
        assert!(validate_destination("/tmp/../etc").is_none());
        assert!(validate_destination("relative/path").is_none());
    }
}
