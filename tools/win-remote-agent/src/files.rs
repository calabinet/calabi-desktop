//! Ordinary-user-session bidirectional file copy for Windows remote control (3).
//!
//! Security boundary:
//! - Runs ONLY inside the ordinary-user `--user-helper` process (NEVER SYSTEM).
//! - Host -> Controller (`OutgoingFileOffer`): inspects `CF_HDROP` via `symlink_metadata` (never
//!   follows symlinks), enforces <= 32 ordinary files & <= 100 MiB, exposes basenames only (never
//!   local paths), and re-verifies size + mtime on every 64 KiB read.
//! - Controller -> Host (`IncomingPasteBridge`): sanitizes remote filenames for Windows Explorer,
//!   packs `FILEDESCRIPTORW` manifests, and drives `calabi-paste.exe --bridge` in the same
//!   ordinary-user logon session with 64 KiB x 8 windowed prefetching and native progress UI.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::hash::{Hash, Hasher};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

use crate::pipe::OutboundQueue;
use crate::protocol::{
    Frame, FILE_CHUNK, TYPE_FILE_READ, TYPE_FILE_STATE, TYPE_HOST_FILE_DATA, TYPE_HOST_FILE_OFFER,
};

pub const MAX_FILES: usize = 32;
pub const MAX_TOTAL_BYTES: u64 = 100 << 20;
const PASTE_WINDOW: usize = 8;
const PASTE_TIMEOUT: Duration = Duration::from_secs(20);
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

// --- Direction A: Host Windows -> Controller (CF_HDROP -> TypeHostFileOffer / TypeHostFileData) ---

#[derive(Debug, Clone)]
struct OutgoingEntry {
    path: PathBuf,
    name: String,
    size: u64,
    modified: Option<SystemTime>,
}

#[derive(Debug, Clone)]
pub struct OutgoingFileOffer {
    pub id: String,
    entries: Vec<OutgoingEntry>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct WireFileMeta {
    pub name: String,
    pub size: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct HostFileReadReq {
    pub offer: String,
    pub seq: u32,
    pub index: usize,
    pub offset: u64,
    pub count: u64,
}

impl OutgoingFileOffer {
    /// Builds an outgoing offer from local `CF_HDROP` paths, strictly rejecting folders, symlinks,
    /// >32 files, >100 MiB total, or unreadable entries.
    pub fn from_paths(paths: &[PathBuf]) -> Result<Option<Self>, &'static str> {
        if paths.is_empty() {
            return Ok(None);
        }
        if paths.len() > MAX_FILES {
            return Err("too_many");
        }
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        let mut entries = Vec::with_capacity(paths.len());
        let mut total = 0u64;
        for path in paths {
            let meta = std::fs::symlink_metadata(path).map_err(|_| "unreadable")?;
            if meta.file_type().is_symlink() {
                return Err("unreadable");
            }
            if meta.is_dir() {
                return Err("folder");
            }
            if !meta.is_file() {
                return Err("unreadable");
            }
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .filter(|n| !n.is_empty())
                .ok_or("unreadable")?;
            let size = meta.len();
            total = total.checked_add(size).ok_or("too_large")?;
            if total > MAX_TOTAL_BYTES {
                return Err("too_large");
            }
            let modified = meta.modified().ok();
            path.hash(&mut hasher);
            size.hash(&mut hasher);
            modified.hash(&mut hasher);
            entries.push(OutgoingEntry {
                path: path.clone(),
                name,
                size,
                modified,
            });
        }
        Ok(Some(Self {
            id: format!("{:016x}", hasher.finish()),
            entries,
        }))
    }

    pub fn offer_frame(&self) -> Frame {
        let files: Vec<WireFileMeta> = self
            .entries
            .iter()
            .map(|e| WireFileMeta {
                name: e.name.clone(),
                size: e.size,
            })
            .collect();
        Frame::json(
            TYPE_HOST_FILE_OFFER,
            &serde_json::json!({
                "offer": self.id,
                "files": files,
            }),
        )
    }

    /// Reads one requested chunk, re-verifying file size & mtime before returning bytes.
    pub fn read_frame(&self, req: &HostFileReadReq) -> Frame {
        if req.offer != self.id {
            return encode_file_data_frame(TYPE_HOST_FILE_DATA, req.seq, 2, &[]);
        }
        let Some(entry) = self.entries.get(req.index) else {
            return encode_file_data_frame(TYPE_HOST_FILE_DATA, req.seq, 1, &[]);
        };
        if req.count == 0
            || req.count > FILE_CHUNK as u64
            || req
                .offset
                .checked_add(req.count)
                .map_or(true, |end| end > entry.size)
        {
            return encode_file_data_frame(TYPE_HOST_FILE_DATA, req.seq, 1, &[]);
        }
        match read_verified_slice(entry, req.offset, req.count as usize) {
            Ok(bytes) => encode_file_data_frame(TYPE_HOST_FILE_DATA, req.seq, 0, &bytes),
            Err(()) => encode_file_data_frame(TYPE_HOST_FILE_DATA, req.seq, 1, &[]),
        }
    }
}

pub fn refused_offer_frame(reason: &'static str) -> Frame {
    Frame::json(
        TYPE_HOST_FILE_OFFER,
        &serde_json::json!({ "refused": reason }),
    )
}

pub fn clear_offer_frame() -> Frame {
    Frame::json(TYPE_HOST_FILE_OFFER, &serde_json::json!({ "clear": true }))
}

pub fn encode_file_data_frame(frame_type: u8, seq: u32, status: u8, data: &[u8]) -> Frame {
    let mut payload = Vec::with_capacity(5 + data.len());
    payload.extend_from_slice(&seq.to_be_bytes());
    payload.push(status);
    payload.extend_from_slice(data);
    Frame {
        frame_type,
        payload,
    }
}

fn read_verified_slice(entry: &OutgoingEntry, offset: u64, count: usize) -> Result<Vec<u8>, ()> {
    let meta_link = std::fs::symlink_metadata(&entry.path).map_err(|_| ())?;
    if meta_link.file_type().is_symlink() || !meta_link.is_file() {
        return Err(());
    }
    let mut f = File::open(&entry.path).map_err(|_| ())?;
    let meta = f.metadata().map_err(|_| ())?;
    if !meta.is_file() || meta.len() != entry.size || meta.modified().ok() != entry.modified {
        return Err(());
    }
    f.seek(SeekFrom::Start(offset)).map_err(|_| ())?;
    let mut buf = vec![0u8; count];
    f.read_exact(&mut buf).map_err(|_| ())?;
    Ok(buf)
}

// --- Direction B: Controller -> Host Windows (TypeFileOffer -> calabi-paste.exe --bridge) ---

#[derive(Debug, Clone, Deserialize)]
pub struct IncomingFileOfferReq {
    pub offer: String,
    pub files: Vec<WireFileMeta>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct FileCancelReq {
    pub offer: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct PieceKey {
    index: usize,
    piece: u64,
}

#[derive(Debug, Clone)]
struct InflightRead {
    offer: String,
    key: PieceKey,
    count: usize,
}

pub struct IncomingPasteState {
    offer: String,
    files: Vec<WireFileMeta>,
    total_bytes: u64,
    manifest_hex: String,
    queued: VecDeque<PieceKey>,
    inflight_keys: HashSet<PieceKey>,
    inflight_seqs: HashMap<u32, InflightRead>,
    have: HashMap<PieceKey, Vec<u8>>,
    delivered_bytes: u64,
    covered: HashMap<usize, Vec<(u64, u64)>>,
    next_seq: u32,
    failed: Option<&'static str>,
    since: Instant,
    receiving_notified: bool,
}

impl Default for IncomingPasteState {
    fn default() -> Self {
        Self {
            offer: String::new(),
            files: Vec::new(),
            total_bytes: 0,
            manifest_hex: String::new(),
            queued: VecDeque::new(),
            inflight_keys: HashSet::new(),
            inflight_seqs: HashMap::new(),
            have: HashMap::new(),
            delivered_bytes: 0,
            covered: HashMap::new(),
            next_seq: 0,
            failed: None,
            since: Instant::now(),
            receiving_notified: false,
        }
    }
}

impl IncomingPasteState {
    fn reset_transfer(&mut self) {
        self.queued.clear();
        self.inflight_keys.clear();
        self.inflight_seqs.clear();
        self.have.clear();
        self.delivered_bytes = 0;
        self.covered.clear();
        self.failed = None;
        self.receiving_notified = false;
    }

    pub fn take_offer(&mut self, req: IncomingFileOfferReq) -> Result<(), &'static str> {
        if req.offer.is_empty()
            || req.offer.len() > 64
            || !req
                .offer
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            || req.files.is_empty()
            || req.files.len() > MAX_FILES
        {
            return Err("invalid_offer");
        }
        let mut total = 0u64;
        for f in &req.files {
            total = total.checked_add(f.size).ok_or("too_large")?;
            if total > MAX_TOTAL_BYTES {
                return Err("too_large");
            }
        }
        let raw_names: Vec<String> = req.files.iter().map(|f| f.name.clone()).collect();
        let safe_names = sanitize_windows_names(&raw_names);
        let sanitized: Vec<WireFileMeta> = req
            .files
            .into_iter()
            .zip(safe_names)
            .map(|(f, name)| WireFileMeta { name, size: f.size })
            .collect();
        let manifest = build_copy_manifest(&sanitized);
        self.offer = req.offer;
        self.files = sanitized;
        self.total_bytes = total;
        self.manifest_hex = encode_hex(&manifest);
        self.reset_transfer();
        Ok(())
    }

    pub fn clear_offer(&mut self, offer_id: &str) -> Option<Frame> {
        if self.offer.is_empty() || (!offer_id.is_empty() && offer_id != self.offer) {
            return None;
        }
        let frame = if self.receiving_notified {
            Some(self.state_frame("cancelled", None))
        } else {
            None
        };
        self.offer.clear();
        self.files.clear();
        self.total_bytes = 0;
        self.manifest_hex.clear();
        self.reset_transfer();
        frame
    }

    pub fn state_line(&self) -> String {
        if self.offer.is_empty() {
            "none".to_string()
        } else {
            format!("state {} {}", self.offer, self.manifest_hex)
        }
    }

    fn piece_count(&self, key: PieceKey) -> usize {
        let off = key.piece.saturating_mul(FILE_CHUNK as u64);
        let rem = self.files[key.index].size.saturating_sub(off);
        rem.min(FILE_CHUNK as u64) as usize
    }

    fn want_from(&mut self, from: PieceKey) -> Vec<Frame> {
        if self.queued.is_empty() && self.inflight_keys.is_empty() {
            self.since = Instant::now();
        }
        let mut at = from;
        let mut k = 0usize;
        while k < PASTE_WINDOW && at.index < self.files.len() {
            if at.piece.saturating_mul(FILE_CHUNK as u64) >= self.files[at.index].size {
                at = PieceKey {
                    index: at.index + 1,
                    piece: 0,
                };
                continue;
            }
            if !self.queued.contains(&at)
                && !self.inflight_keys.contains(&at)
                && !self.have.contains_key(&at)
            {
                self.queued.push_back(at);
            }
            at.piece += 1;
            k += 1;
        }
        self.issue_queued_reads()
    }

    fn issue_queued_reads(&mut self) -> Vec<Frame> {
        let mut out = Vec::new();
        while !self.queued.is_empty() && self.inflight_keys.len() < PASTE_WINDOW {
            let key = self.queued.pop_front().unwrap();
            let count = self.piece_count(key);
            if count == 0 {
                continue;
            }
            self.next_seq = self.next_seq.wrapping_add(1).max(1);
            let seq = self.next_seq;
            self.inflight_keys.insert(key);
            self.inflight_seqs.insert(
                seq,
                InflightRead {
                    offer: self.offer.clone(),
                    key,
                    count,
                },
            );
            if !self.receiving_notified {
                self.receiving_notified = true;
                out.push(self.state_frame("receiving", None));
            }
            out.push(Frame::json(
                TYPE_FILE_READ,
                &serde_json::json!({
                    "offer": self.offer,
                    "seq": seq,
                    "index": key.index,
                    "offset": key.piece * (FILE_CHUNK as u64),
                    "count": count,
                }),
            ));
        }
        out
    }

    fn drop_before(&mut self, at: PieceKey) {
        self.have.retain(|&k, _| k >= at);
        self.queued.retain(|&k| k >= at);
    }

    fn state_frame(&self, state: &'static str, reason: Option<&'static str>) -> Frame {
        let mut obj = serde_json::json!({
            "offer": self.offer,
            "state": state,
            "done": self.delivered_bytes.min(self.total_bytes),
            "total": self.total_bytes,
        });
        if let Some(r) = reason {
            obj["reason"] = serde_json::Value::String(r.to_string());
        }
        Frame::json(TYPE_FILE_STATE, &obj)
    }

    /// Processes one line from `calabi-paste.exe --bridge` and returns `(reply_line, outbound_frames)`.
    pub fn handle_bridge_line(&mut self, line: &str) -> (String, Vec<Frame>) {
        let parts: Vec<&str> = line.split_whitespace().collect();
        let Some(&cmd) = parts.first() else {
            return ("error".into(), Vec::new());
        };
        match cmd {
            "mac_state" if parts.len() == 1 => (self.state_line(), Vec::new()),
            "mac_read" if parts.len() == 5 => {
                let offer = parts[1];
                let Ok(index) = parts[2].parse::<usize>() else {
                    return ("error".into(), Vec::new());
                };
                let Ok(offset) = parts[3].parse::<u64>() else {
                    return ("error".into(), Vec::new());
                };
                let Ok(count) = parts[4].parse::<usize>() else {
                    return ("error".into(), Vec::new());
                };
                self.handle_read(offer, index, offset, count)
            }
            "mac_cancel" if parts.len() == 2 => {
                if parts[1] == self.offer && !self.offer.is_empty() {
                    let mut frames = Vec::new();
                    if self.receiving_notified {
                        frames.push(self.state_frame("cancelled", None));
                    }
                    self.reset_transfer();
                    return ("ok".into(), frames);
                }
                ("ok".into(), Vec::new())
            }
            "mesh_state" | "mesh_delivery" => ("none".into(), Vec::new()),
            _ => ("none".into(), Vec::new()),
        }
    }

    // Explorer can seek, overlap and retry reads. Track the union per file.
    fn record_delivery(&mut self, index: usize, offset: u64, count: u64) -> bool {
        let ranges = self.covered.entry(index).or_default();
        let (mut start, mut end) = (offset, offset + count);
        let before = self.delivered_bytes;
        let first = ranges.partition_point(|&(_, b)| b < start);
        let mut last = first;
        while last < ranges.len() && ranges[last].0 <= end {
            let (a, b) = ranges[last];
            start = start.min(a);
            end = end.max(b);
            self.delivered_bytes -= b - a;
            last += 1;
        }
        ranges.splice(first..last, [(start, end)]);
        self.delivered_bytes += end - start;
        before < self.total_bytes && self.delivered_bytes == self.total_bytes
    }

    pub fn fail_offer(&mut self, reason: &'static str) -> Option<Frame> {
        if self.offer.is_empty() {
            return None;
        }
        let f = self.state_frame("failed", Some(reason));
        self.clear_offer("");
        Some(f)
    }

    fn handle_read(
        &mut self,
        offer: &str,
        index: usize,
        offset: u64,
        count: usize,
    ) -> (String, Vec<Frame>) {
        if offer.is_empty() || offer != self.offer {
            return ("error offer".into(), Vec::new());
        }
        let Some(file) = self.files.get(index) else {
            return ("error".into(), Vec::new());
        };
        if count == 0
            || count > FILE_CHUNK
            || offset
                .checked_add(count as u64)
                .map_or(true, |end| end > file.size)
        {
            return ("error".into(), Vec::new());
        }
        if let Some(reason) = self.failed.take() {
            let f = self.state_frame("failed", Some(reason));
            self.reset_transfer();
            return (format!("error {reason}"), vec![f]);
        }

        let first = PieceKey {
            index,
            piece: offset / (FILE_CHUNK as u64),
        };
        let last = PieceKey {
            index,
            piece: (offset + count as u64 - 1) / (FILE_CHUNK as u64),
        };
        self.drop_before(first);

        let mut out = Vec::with_capacity(count);
        let mut p = first.piece;
        while p <= last.piece {
            let at = PieceKey { index, piece: p };
            let Some(chunk) = self.have.get(&at) else {
                let mut frames = self.want_from(first);
                if (!self.queued.is_empty() || !self.inflight_keys.is_empty())
                    && self.since.elapsed() > PASTE_TIMEOUT
                {
                    let f = self.state_frame("failed", Some("timeout"));
                    self.reset_transfer();
                    frames.push(f);
                    return ("error timeout".into(), frames);
                }
                return ("wait".into(), frames);
            };
            let chunk_start = p * (FILE_CHUNK as u64);
            let start = offset.saturating_sub(chunk_start) as usize;
            let end = ((offset + count as u64) - chunk_start).min(chunk.len() as u64) as usize;
            out.extend_from_slice(&chunk[start..end]);
            p += 1;
        }

        let complete = self.record_delivery(index, offset, out.len() as u64);
        let mut frames = self.want_from(first);
        if complete {
            frames.push(self.state_frame("done", None));
        }
        (format!("data {}", encode_hex(&out)), frames)
    }

    /// Feeds one `TypeFileData(15)` payload (`[seq u32 BE][status u8][bytes]`) into the bridge cache.
    pub fn on_file_data(&mut self, payload: &[u8]) -> Vec<Frame> {
        if payload.len() < 5 {
            return Vec::new();
        }
        let seq = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
        let status = payload[4];
        let bytes = &payload[5..];

        let Some(req) = self.inflight_seqs.remove(&seq) else {
            return Vec::new();
        };
        if req.offer != self.offer {
            return Vec::new();
        }
        self.inflight_keys.remove(&req.key);

        if status == 0 && bytes.len() == req.count {
            self.have.insert(req.key, bytes.to_vec());
            self.since = Instant::now();
            self.issue_queued_reads()
        } else {
            let reason = if status == 2 { "offer" } else { "source" };
            self.failed = Some(reason);
            vec![self.state_frame("failed", Some(reason))]
        }
    }
}

// --- calabi-paste.exe --bridge child manager (ordinary user session) ---

pub struct PasteBridgeProcess {
    state: Arc<Mutex<IncomingPasteState>>,
    child: Option<Child>,
    reader_thread: Option<JoinHandle<()>>,
}

impl PasteBridgeProcess {
    pub fn new(state: Arc<Mutex<IncomingPasteState>>) -> Self {
        Self {
            state,
            child: None,
            reader_thread: None,
        }
    }

    pub fn failed(&mut self) -> bool {
        self.child
            .as_mut()
            .is_some_and(|c| !matches!(c.try_wait(), Ok(None)))
            || self.reader_thread.as_ref().is_some_and(|h| h.is_finished())
    }

    pub fn ensure_started(&mut self, outgoing: &OutboundQueue) -> Result<(), &'static str> {
        if let Some(child) = self.child.as_mut() {
            if matches!(child.try_wait(), Ok(None)) {
                return Ok(());
            }
            self.stop();
        }
        let Some(helper_exe) = discover_paste_exe() else {
            return Err("bridge_missing");
        };
        let mut command = Command::new(helper_exe);
        // The language chosen in the desktop client, as the other file panels use. Without the
        // file the helper follows Windows' display language.
        if std::env::var_os("CALABI_UI_LOCALE_FILE").is_none() {
            if let Some(dir) = std::env::var_os("LOCALAPPDATA") {
                command.env(
                    "CALABI_UI_LOCALE_FILE",
                    PathBuf::from(dir)
                        .join("com.calabi.desktop")
                        .join("native-ui-language"),
                );
            }
        }
        let Ok(mut child) = command
            .arg("--bridge")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
        else {
            return Err("bridge_start");
        };
        let Some(mut stdin) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("bridge_pipe");
        };
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("bridge_pipe");
        };
        let state = Arc::clone(&self.state);
        let out_q = outgoing.clone();
        let handle = thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                let (reply, frames) = {
                    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                    st.handle_bridge_line(&line)
                };
                for f in frames {
                    if out_q.send(f).is_err() {
                        return;
                    }
                }
                if writeln!(stdin, "{reply}").is_err() || stdin.flush().is_err() {
                    return;
                }
            }
        });
        self.child = Some(child);
        self.reader_thread = Some(handle);
        Ok(())
    }

    pub fn stop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        if let Some(h) = self.reader_thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for PasteBridgeProcess {
    fn drop(&mut self) {
        self.stop();
    }
}

fn discover_paste_exe() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("CALABI_PASTE_EXE") {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    for rel in [
        Path::new("rdp").join("calabi-paste.exe"),
        PathBuf::from("calabi-paste.exe"),
    ] {
        let cand = dir.join(rel);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

// --- Windows Filename Sanitization & FILEDESCRIPTORW Manifest ---

pub fn sanitize_windows_names(raw: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(raw.len());
    let mut seen: HashSet<String> = HashSet::new();
    for item in raw {
        let base = sanitize_windows_name(item);
        let (stem, ext) = split_ext(&base);
        let mut name = base.clone();
        let mut k = 2u32;
        while seen.contains(&name.to_lowercase()) {
            name = fit_name(&format!("{stem} ({k})"), ext);
            k += 1;
        }
        seen.insert(name.to_lowercase());
        out.push(name);
    }
    out
}

fn sanitize_windows_name(raw: &str) -> String {
    let mut s = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if (ch as u32) < 32
            || ch as u32 == 127
            || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
        {
            s.push('_');
        } else {
            s.push(ch);
        }
    }
    let mut name = trim_name(&s);
    if name.is_empty() {
        name = "_".to_string();
    }
    let stem_upper = name.split('.').next().unwrap_or("").to_ascii_uppercase();
    if is_reserved_dos_name(&stem_upper) {
        name.insert(0, '_');
    }
    let (stem, ext) = split_ext(&name);
    fit_name(stem, ext)
}

fn is_reserved_dos_name(stem: &str) -> bool {
    if matches!(stem, "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") {
        return true;
    }
    if let Some(rest) = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
    {
        return rest.len() == 1 || matches!(rest, "\u{00b9}" | "\u{00b2}" | "\u{00b3}");
    }
    false
}

fn trim_name(s: &str) -> String {
    let mut cur = s.to_string();
    loop {
        let next = cur
            .trim()
            .trim_end_matches(|c: char| c == '.' || c == ' ')
            .to_string();
        if next == cur {
            return cur;
        }
        cur = next;
    }
}

fn split_ext(name: &str) -> (&str, &str) {
    if let Some(idx) = name.rfind('.') {
        if idx > 0 && name.len() - idx <= 16 {
            return (&name[..idx], &name[idx..]);
        }
    }
    (name, "")
}

fn fit_name(stem: &str, ext: &str) -> String {
    let mut chars: Vec<char> = stem.chars().collect();
    let ext_utf16 = ext.encode_utf16().count();
    while chars.len() > 1 {
        let cur: String = chars.iter().collect();
        if cur.len() + ext.len() <= 255 && cur.encode_utf16().count() + ext_utf16 < 200 {
            break;
        }
        chars.pop();
    }
    let kept: String = chars.iter().collect();
    let trimmed = trim_name(&kept);
    let candidate = format!("{trimmed}{ext}");
    if trim_name(&candidate) != candidate || candidate.is_empty() || candidate == ext {
        format!("_{ext}")
    } else {
        candidate
    }
}

/// Encodes `count` + N x 592-byte `FILEDESCRIPTORW` structs matching `filetransfer.CopyManifest`
/// and `calabi-paste.exe` (`shell-mac-copy.h`).
pub fn build_copy_manifest(files: &[WireFileMeta]) -> Vec<u8> {
    let mut data = vec![0u8; 4 + 592 * files.len()];
    data[0..4].copy_from_slice(&(files.len() as u32).to_le_bytes());
    for (i, f) in files.iter().enumerate() {
        let d = &mut data[4 + 592 * i..4 + 592 * (i + 1)];
        d[0..4].copy_from_slice(&0x8000_0044u32.to_le_bytes());
        d[36..40].copy_from_slice(&0x80u32.to_le_bytes());
        d[64..68].copy_from_slice(&((f.size >> 32) as u32).to_le_bytes());
        d[68..72].copy_from_slice(&((f.size & 0xFFFF_FFFF) as u32).to_le_bytes());
        for (j, u) in f.name.encode_utf16().take(259).enumerate() {
            d[72 + j * 2..74 + j * 2].copy_from_slice(&u.to_le_bytes());
        }
    }
    data
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_windows_names_handles_reserved_invalid_and_case_duplicates() {
        let names = sanitize_windows_names(&[
            "CON.txt".into(),
            "a:b*c?.txt".into(),
            "Report.pdf".into(),
            "report.pdf".into(),
            "trailing. ".into(),
        ]);
        assert_eq!(
            names,
            vec![
                "_CON.txt",
                "a_b_c_.txt",
                "Report.pdf",
                "report (2).pdf",
                "trailing",
            ]
        );
    }

    #[test]
    fn copy_manifest_matches_filedescriptorw_binary_layout() {
        let files = vec![WireFileMeta {
            name: "hi.txt".into(),
            size: 0x0000_0001_0000_0005,
        }];
        let m = build_copy_manifest(&files);
        assert_eq!(m.len(), 4 + 592);
        assert_eq!(u32::from_le_bytes(m[0..4].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(m[4..8].try_into().unwrap()), 0x8000_0044);
        assert_eq!(u32::from_le_bytes(m[40..44].try_into().unwrap()), 0x80);
        assert_eq!(u32::from_le_bytes(m[68..72].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(m[72..76].try_into().unwrap()), 5);
        // UTF-16LE "hi.txt" at offset 4+72 = 76
        assert_eq!(
            u16::from_le_bytes(m[76..78].try_into().unwrap()),
            b'h' as u16
        );
        assert_eq!(
            u16::from_le_bytes(m[78..80].try_into().unwrap()),
            b'i' as u16
        );
    }

    #[test]
    fn outgoing_file_offer_reads_chunks_and_rejects_folders_and_modifications() {
        let tmp = std::env::temp_dir().join(format!("calabi-p3-out-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let file_path = tmp.join("note.txt");
        std::fs::write(&file_path, b"hello calabi files").unwrap();

        // Directory is refused with "folder"
        assert_eq!(
            OutgoingFileOffer::from_paths(&[tmp.clone()]).unwrap_err(),
            "folder"
        );

        // Regular file produces offer with basename only (no directory path)
        let offer = OutgoingFileOffer::from_paths(&[file_path.clone()])
            .unwrap()
            .unwrap();
        let wire = offer.offer_frame();
        assert_eq!(wire.frame_type, TYPE_HOST_FILE_OFFER);
        let val: serde_json::Value = serde_json::from_slice(&wire.payload).unwrap();
        assert_eq!(val["files"][0]["name"], "note.txt");
        assert_eq!(val["files"][0]["size"], 18);

        // Valid chunk read returns status=0 and exact bytes
        let resp = offer.read_frame(&HostFileReadReq {
            offer: offer.id.clone(),
            seq: 7,
            index: 0,
            offset: 6,
            count: 6,
        });
        assert_eq!(resp.frame_type, TYPE_HOST_FILE_DATA);
        assert_eq!(
            u32::from_be_bytes(resp.payload[0..4].try_into().unwrap()),
            7
        );
        assert_eq!(resp.payload[4], 0);
        assert_eq!(&resp.payload[5..], b"calabi");

        // Wrong offer ID returns status=2
        let wrong = offer.read_frame(&HostFileReadReq {
            offer: "other".into(),
            seq: 8,
            index: 0,
            offset: 0,
            count: 4,
        });
        assert_eq!(wrong.payload[4], 2);

        // Mutating file size after offer returns status=1
        std::fs::write(&file_path, b"changed content length").unwrap();
        let changed = offer.read_frame(&HostFileReadReq {
            offer: offer.id.clone(),
            seq: 9,
            index: 0,
            offset: 0,
            count: 4,
        });
        assert_eq!(changed.payload[4], 1);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn progress_counts_unique_ranges_and_completes_once() {
        let mut st = IncomingPasteState {
            total_bytes: 12,
            ..Default::default()
        };
        for (i, offset, len) in [(0, 3, 5), (0, 3, 5), (0, 0, 4), (1, 0, 2)] {
            assert!(!st.record_delivery(i, offset, len));
        }
        assert_eq!(st.delivered_bytes, 10);
        assert!(st.record_delivery(1, 2, 2));
        assert!(!st.record_delivery(1, 0, 4));
        st.reset_transfer();
        assert_eq!(st.delivered_bytes, 0);
        assert!(st.covered.is_empty());
    }

    #[test]
    fn bridge_failure_revokes_listing_and_reports_once() {
        let mut st = IncomingPasteState::default();
        st.take_offer(IncomingFileOfferReq {
            offer: "abc".into(),
            files: vec![WireFileMeta {
                name: "x".into(),
                size: 1,
            }],
        })
        .unwrap();
        let frame = st.fail_offer("bridge_missing").unwrap();
        let body: serde_json::Value = serde_json::from_slice(&frame.payload).unwrap();
        assert_eq!(body["state"], "failed");
        assert_eq!(body["offer"], "abc");
        assert_eq!(st.state_line(), "none");
        assert!(st.fail_offer("bridge_missing").is_none());
    }

    #[test]
    fn incoming_paste_state_prefetches_and_delivers_data_via_bridge_protocol() {
        let mut st = IncomingPasteState::default();
        assert_eq!(st.handle_bridge_line("mac_state").0, "none");

        st.take_offer(IncomingFileOfferReq {
            offer: "offer42".into(),
            files: vec![WireFileMeta {
                name: "hello.txt".into(),
                size: 5,
            }],
        })
        .unwrap();

        let (line, _) = st.handle_bridge_line("mac_state");
        assert!(line.starts_with("state offer42 "));

        // First mac_read triggers wait + TypeFileState(receiving) + TypeFileRead(seq=1)
        let (reply, frames) = st.handle_bridge_line("mac_read offer42 0 0 5");
        assert_eq!(reply, "wait");
        assert!(frames.iter().any(|f| f.frame_type == TYPE_FILE_STATE));
        let read_f = frames
            .iter()
            .find(|f| f.frame_type == TYPE_FILE_READ)
            .unwrap();
        let req: serde_json::Value = serde_json::from_slice(&read_f.payload).unwrap();
        let seq = req["seq"].as_u64().unwrap() as u32;
        assert_eq!(req["offer"], "offer42");
        assert_eq!(req["count"], 5);

        // Controller answers with TypeFileData(seq, status=0, "world")
        let data_frame = encode_file_data_frame(crate::protocol::TYPE_FILE_DATA, seq, 0, b"world");
        let _ = st.on_file_data(&data_frame.payload);

        // Next mac_read immediately returns hex("world") and emits TypeFileState(done)
        let (reply2, frames2) = st.handle_bridge_line("mac_read offer42 0 0 5");
        assert_eq!(reply2, "data 776f726c64");
        let done_f = frames2
            .iter()
            .find(|f| f.frame_type == TYPE_FILE_STATE)
            .unwrap();
        let done_val: serde_json::Value = serde_json::from_slice(&done_f.payload).unwrap();
        assert_eq!(done_val["state"], "done");
        assert_eq!(done_val["done"], 5);
    }
}
