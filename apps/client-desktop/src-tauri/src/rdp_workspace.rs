use std::{
    fs::OpenOptions,
    io::Write,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    process::Command,
    sync::{mpsc, watch},
};

const MAX_SIDE: u32 = 4096;
const MAX_CURSOR_SIDE: usize = 128;
const SHM_SLOT_BYTES: usize = 4096 * 2160 * 4;
const SHM_TOTAL_BYTES: usize = 2 * SHM_SLOT_BYTES;

struct SharedFrameBuffer {
    ptr: *const u8,
    len: usize,
    #[cfg(windows)]
    mapping: windows_sys::Win32::Foundation::HANDLE,
}

// The mapped memory is read-only from the parent and lives until Drop.
unsafe impl Send for SharedFrameBuffer {}
unsafe impl Sync for SharedFrameBuffer {}

impl SharedFrameBuffer {
    fn create(path: &std::path::Path) -> Option<Arc<Self>> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .ok()?;
        file.set_len(SHM_TOTAL_BYTES as u64).ok()?;
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::{
                Foundation::CloseHandle,
                System::Memory::{
                    CreateFileMappingW, MapViewOfFile, FILE_MAP_READ, PAGE_READWRITE,
                },
            };
            let mapping = unsafe {
                CreateFileMappingW(
                    file.as_raw_handle(),
                    std::ptr::null(),
                    PAGE_READWRITE,
                    0,
                    SHM_TOTAL_BYTES as u32,
                    std::ptr::null(),
                )
            };
            if mapping.is_null() {
                return None;
            }
            let view = unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, SHM_TOTAL_BYTES) };
            if view.Value.is_null() {
                unsafe { CloseHandle(mapping) };
                return None;
            }
            Some(Arc::new(Self {
                ptr: view.Value.cast::<u8>(),
                len: SHM_TOTAL_BYTES,
                mapping,
            }))
        }
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            extern "C" {
                fn mmap(
                    addr: *mut std::ffi::c_void,
                    length: usize,
                    prot: i32,
                    flags: i32,
                    fd: i32,
                    offset: i64,
                ) -> *mut std::ffi::c_void;
            }
            const PROT_READ: i32 = 1;
            const MAP_SHARED: i32 = 1;
            let ptr = unsafe {
                mmap(
                    std::ptr::null_mut(),
                    SHM_TOTAL_BYTES,
                    PROT_READ,
                    MAP_SHARED,
                    file.as_raw_fd(),
                    0,
                )
            };
            if ptr == usize::MAX as *mut std::ffi::c_void {
                return None;
            }
            Some(Arc::new(Self {
                ptr: ptr.cast::<u8>(),
                len: SHM_TOTAL_BYTES,
            }))
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = file;
            None
        }
    }

    fn slice(&self, offset: usize, len: usize) -> Option<&[u8]> {
        let end = offset.checked_add(len)?;
        if end > self.len {
            return None;
        }
        Some(unsafe { std::slice::from_raw_parts(self.ptr.add(offset), len) })
    }
}

impl Drop for SharedFrameBuffer {
    fn drop(&mut self) {
        #[cfg(windows)]
        unsafe {
            use windows_sys::Win32::{
                Foundation::CloseHandle,
                System::Memory::{UnmapViewOfFile, MEMORY_MAPPED_VIEW_ADDRESS},
            };
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                Value: self.ptr as *mut std::ffi::c_void,
            });
            CloseHandle(self.mapping);
        }
        #[cfg(unix)]
        unsafe {
            extern "C" {
                fn munmap(addr: *mut std::ffi::c_void, length: usize) -> i32;
            }
            munmap(self.ptr as *mut std::ffi::c_void, self.len);
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Selection {
    Inactive,
    Active,
    Closed,
}

#[derive(Default)]
struct Frame {
    revision: u32,
    bytes: Vec<u8>,
}

#[derive(Clone, Copy, Default)]
struct HelperStats {
    received_bytes: u64,
    connected_ms: u64,
    graphics_mode: u32,
    codecs_seen: u32,
    desktop_width: u32,
    desktop_height: u32,
    has_stats: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RdpStats {
    pub width: u32,
    pub height: u32,
    pub frames: u64,
    pub received_bytes: u64,
    pub connected_ms: u64,
    pub sample_ms: u64,
    pub graphics_mode: u32,
    pub codecs_seen: u32,
    pub has_helper_stats: bool,
}

pub struct Bridge {
    directory: tempfile::TempDir,
    selection: watch::Sender<Selection>,
    connected: Arc<AtomicBool>,
    started_at: Instant,
    connected_at: Arc<Mutex<Option<Instant>>>,
    input: mpsc::Sender<[u8; 8]>,
    input_queued: Arc<AtomicU64>,
    viewport: watch::Sender<Option<[u8; 8]>>,
    frame: Arc<Mutex<Arc<Vec<u8>>>>,
    frames_received: Arc<AtomicU64>,
    cursor: Arc<Mutex<Frame>>,
    stats: Arc<Mutex<HelperStats>>,
    #[cfg(windows)]
    updates: watch::Sender<()>,
}

impl Bridge {
    pub async fn prepare(command: &mut Command) -> Result<Arc<Self>, String> {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|error| error.to_string())?;
        let port = listener
            .local_addr()
            .map_err(|error| error.to_string())?
            .port();
        let token = uuid::Uuid::new_v4().simple().to_string();
        let directory = tempfile::tempdir().map_err(|error| error.to_string())?;
        let active = directory.path().join("active");
        std::fs::write(&active, b"0").map_err(|error| error.to_string())?;
        let shm_path = directory.path().join("frame.shm");
        let shm = SharedFrameBuffer::create(&shm_path);
        command
            .env("CALABI_RDP_WORKSPACE_PORT", port.to_string())
            .env("CALABI_RDP_WORKSPACE_TOKEN", &token)
            .env("CALABI_RDP_WORKSPACE_CURSOR", "1")
            .env("CALABI_RDP_WORKSPACE_ACTIVE", &active);
        if shm.is_some() {
            command.env("CALABI_RDP_WORKSPACE_SHM", &shm_path);
        }

        {
            let classic = std::env::args_os().any(|arg| arg == "--rdp-classic");
            command
                .env("CALABI_RDP_WORKSPACE_FAST", "1")
                .env("CALABI_RDP_WORKSPACE_GFX", if classic { "0" } else { "1" });
            log::info!("rdp_bridge requested_active_interval_ms=16 gfx={}", !classic);
        }

        let (selection, mut selected) = watch::channel(Selection::Inactive);
        let connected = Arc::new(AtomicBool::new(false));
        let authenticated = connected.clone();
        let started_at = Instant::now();
        let connected_at = Arc::new(Mutex::new(None));
        let authenticated_at = connected_at.clone();
        let (input, mut input_rx) = mpsc::channel::<[u8; 8]>(128);
        let (viewport, mut size) = watch::channel::<Option<[u8; 8]>>(None);
        let frame = Arc::new(Mutex::new(Arc::new(Vec::new())));
        let latest = frame.clone();
        let frames_received = Arc::new(AtomicU64::new(0));
        let frame_counter = frames_received.clone();
        let cursor = Arc::new(Mutex::new(Frame::default()));
        let latest_cursor = cursor.clone();
        let stats = Arc::new(Mutex::new(HelperStats::default()));
        let latest_stats = stats.clone();
        #[cfg(windows)]
        let (updates, _) = watch::channel(());
        #[cfg(windows)]
        let notify_update = updates.clone();
        let input_queued = Arc::new(AtomicU64::new(0));
        let queued = input_queued.clone();
        let written = Arc::new(AtomicU64::new(0));
        let sent = written.clone();
        let diagnostic_frame = frame.clone();
        let diagnostic_selection = selection.subscribe();
        log::info!("rdp_bridge diagnostic_start port={port}");
        tauri::async_runtime::spawn(async move {
            let mut stream = loop {
                let stream = tokio::select! {
                    value = listener.accept() => value,
                    _ = selected.changed() => {
                        if *selected.borrow() == Selection::Closed || selected.has_changed().is_err() { return; }
                        continue;
                    }
                };
                let Ok((mut stream, _)) = stream else { return };
                let mut received = [0u8; 32];
                if matches!(
                    tokio::time::timeout(Duration::from_secs(2), stream.read_exact(&mut received))
                        .await,
                    Ok(Ok(_))
                ) && received.as_slice() == token.as_bytes()
                {
                    *authenticated_at.lock().unwrap() = Some(Instant::now());
                    authenticated.store(true, Ordering::Release);
                    break stream;
                }
            };
            let _ = stream.set_nodelay(true);
            let (mut reader, mut writer) = stream.split();
            let read_frames = async {
                let mut revision = 0u32;
                loop {
                    let mut header = [0u8; 12];
                    reader.read_exact(&mut header).await?;
                    let width = u32::from_le_bytes(header[..4].try_into().unwrap());
                    let height = u32::from_le_bytes(header[4..8].try_into().unwrap());
                    let len = u32::from_le_bytes(header[8..].try_into().unwrap());
                    if width == 0 && height == 0 {
                        if !(8..=8 + 4 * MAX_CURSOR_SIDE * MAX_CURSOR_SIDE).contains(&(len as usize)) {
                            return Err(std::io::ErrorKind::InvalidData.into());
                        }
                        let mut bytes = vec![0; 12 + len as usize];
                        reader.read_exact(&mut bytes[12..]).await?;
                        if valid_cursor(&bytes[12..]) {
                            let mut cursor = latest_cursor.lock().unwrap();
                            if cursor.bytes.get(12..) != Some(&bytes[12..]) {
                                cursor.revision = cursor.revision.wrapping_add(1);
                                bytes[..4].copy_from_slice(&cursor.revision.to_le_bytes());
                                cursor.bytes = bytes;
                                #[cfg(windows)]
                                notify_update.send_replace(());
                            }
                        }
                        continue;
                    }
                    if width == 0 && height == 1 {
                        if len != 32 {
                            return Err(std::io::ErrorKind::InvalidData.into());
                        }
                        let mut payload = [0u8; 32];
                        reader.read_exact(&mut payload).await?;
                        let mut stats = latest_stats.lock().unwrap();
                        stats.received_bytes = u64::from_le_bytes(payload[0..8].try_into().unwrap());
                        stats.connected_ms = u64::from_le_bytes(payload[8..16].try_into().unwrap());
                        stats.graphics_mode = u32::from_le_bytes(payload[16..20].try_into().unwrap());
                        stats.codecs_seen = u32::from_le_bytes(payload[20..24].try_into().unwrap());
                        stats.desktop_width = u32::from_le_bytes(payload[24..28].try_into().unwrap());
                        stats.desktop_height = u32::from_le_bytes(payload[28..32].try_into().unwrap());
                        stats.has_stats = true;
                        continue;
                    }
                    if width == 0 && height == 2 {
                        if len != 20 {
                            return Err(std::io::ErrorKind::InvalidData.into());
                        }
                        let mut payload = [0u8; 20];
                        reader.read_exact(&mut payload).await?;
                        let fw = u32::from_le_bytes(payload[0..4].try_into().unwrap());
                        let fh = u32::from_le_bytes(payload[4..8].try_into().unwrap());
                        let slot = u32::from_le_bytes(payload[8..12].try_into().unwrap());
                        let offset = u32::from_le_bytes(payload[12..16].try_into().unwrap()) as usize;
                        let byte_len = u32::from_le_bytes(payload[16..20].try_into().unwrap()) as usize;
                        let Some(buffer) = shm.as_ref() else {
                            return Err(std::io::ErrorKind::InvalidData.into());
                        };
                        if !(1..=MAX_SIDE).contains(&fw)
                            || !(1..=MAX_SIDE).contains(&fh)
                            || slot > 1
                            || offset != (slot as usize) * SHM_SLOT_BYTES
                            || byte_len != (fw as usize) * (fh as usize) * 4
                        {
                            return Err(std::io::ErrorKind::InvalidData.into());
                        }
                        std::sync::atomic::fence(Ordering::Acquire);
                        let Some(pixels) = buffer.slice(offset, byte_len) else {
                            return Err(std::io::ErrorKind::InvalidData.into());
                        };
                        let mut bytes = Vec::with_capacity(12 + byte_len);
                        revision = revision.wrapping_add(1).max(1);
                        bytes.extend_from_slice(&revision.to_le_bytes());
                        bytes.extend_from_slice(&fw.to_le_bytes());
                        bytes.extend_from_slice(&fh.to_le_bytes());
                        bytes.extend_from_slice(pixels);
                        *latest.lock().unwrap() = Arc::new(bytes);
                        frame_counter.fetch_add(1, Ordering::Relaxed);
                        #[cfg(windows)]
                        notify_update.send_replace(());
                        continue;
                    }
                    if !(1..=MAX_SIDE).contains(&width)
                        || !(1..=MAX_SIDE).contains(&height)
                        || len != width * height * 4
                    {
                        return Err::<(), std::io::Error>(std::io::ErrorKind::InvalidData.into());
                    }
                    let mut bytes = vec![0; 12 + len as usize];
                    bytes[4..12].copy_from_slice(&header[..8]);
                    reader.read_exact(&mut bytes[12..]).await?;
                    revision = revision.wrapping_add(1).max(1);
                    bytes[..4].copy_from_slice(&revision.to_le_bytes());
                    *latest.lock().unwrap() = Arc::new(bytes);
                    frame_counter.fetch_add(1, Ordering::Relaxed);
                    #[cfg(windows)]
                    notify_update.send_replace(());
                }
            };
            let write_controls = async {
                loop {
                    let value = *selected.borrow_and_update();
                    while input_rx.try_recv().is_ok() {}
                    let packet = match value {
                        Selection::Inactive => packet(0, 0, 0, 0),
                        Selection::Active => {
                            // A fast switch away and back can coalesce watch updates.
                            writer.write_all(&packet(0, 0, 0, 0)).await?;
                            packet(0, 1, 0, 0)
                        }
                        Selection::Closed => packet(0, 2, 0, 0),
                    };
                    writer.write_all(&packet).await?;
                    if value == Selection::Closed {
                        return Ok::<(), std::io::Error>(());
                    }
                    let dimensions = *size.borrow_and_update();
                    if let Some(dimensions) = dimensions.filter(|_| value == Selection::Active) {
                        writer.write_all(&dimensions).await?;
                    }
                    loop {
                        tokio::select! {
                            biased;
                            result = selected.changed() => {
                                if result.is_err() { return Ok(()); }
                                break;
                            }
                            result = size.changed() => {
                                if result.is_err() { return Ok(()); }
                                let dimensions = *size.borrow_and_update();
                                if let Some(dimensions) = dimensions.filter(|_| value == Selection::Active) {
                                    writer.write_all(&dimensions).await?;
                                }
                            }
                            command = input_rx.recv() => {
                                let Some(command) = command else { return Ok(()) };
                                if value == Selection::Active {
                                    writer.write_all(&command).await?;
                                    sent.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        }
                    }
                }
            };
            let monitor = async {
                let mut interval = tokio::time::interval(Duration::from_secs(5));
                loop {
                    interval.tick().await;
                    let state = match *diagnostic_selection.borrow() {
                        Selection::Active => "active", Selection::Inactive => "inactive", Selection::Closed => "closed",
                    };
                    log::info!("rdp_bridge heartbeat port={port} state={state} frame_revision={} input_queued={} input_written={}",
                        frame_revision(&diagnostic_frame.lock().unwrap()),
                        queued.load(Ordering::Relaxed),written.load(Ordering::Relaxed));
                }
            };
            tokio::select! {
                result = read_frames => { log::info!("rdp_bridge ended port={port} side=frames result={result:?}"); },
                result = write_controls => { log::info!("rdp_bridge ended port={port} side=controls result={result:?}"); },
                _ = monitor => {},
            }
        });
        Ok(Arc::new(Self {
            directory,
            selection,
            connected,
            started_at,
            connected_at,
            input,
            input_queued,
            viewport,
            frame,
            frames_received,
            cursor,
            stats,
            #[cfg(windows)]
            updates,
        }))
    }

    pub fn watch_selection(&self) -> watch::Receiver<Selection> {
        self.selection.subscribe()
    }

    pub fn accepts_clipboard(&self) -> bool {
        match *self.selection.borrow() {
            Selection::Active => true,
            Selection::Inactive => !self.connected.load(Ordering::Acquire),
            Selection::Closed => false,
        }
    }

    fn write_selection_flag(&self, selected: bool) -> Result<(), String> {
        // This byte is the cross-process clipboard authority. Revoke the
        // previous helper before selecting another even if it is reconnecting.
        let mut file = OpenOptions::new()
            .write(true)
            .open(self.directory.path().join("active"))
            .map_err(|error| error.to_string())?;
        file.write_all(if selected { b"1" } else { b"0" })
            .map_err(|error| error.to_string())
    }

    pub fn select(&self, selected: bool) -> Result<(), String> {
        self.write_selection_flag(selected)?;
        self.selection.send_replace(if selected {
            Selection::Active
        } else {
            Selection::Inactive
        });
        Ok(())
    }

    pub fn stop(&self) {
        let _ = self.write_selection_flag(false);
        self.selection.send_replace(Selection::Closed);
    }

    pub fn frame(&self, revision: u32) -> Vec<u8> {
        let frame = self.latest_frame();
        if frame_revision(&frame) == revision {
            Vec::new()
        } else {
            frame.as_ref().clone()
        }
    }

    pub fn latest_frame(&self) -> Arc<Vec<u8>> {
        self.frame.lock().unwrap().clone()
    }

    pub fn stats(&self) -> RdpStats {
        let frame = self.latest_frame();
        let (frame_w, frame_h) = if frame.len() >= 12 {
            (
                u32::from_le_bytes(frame[4..8].try_into().unwrap()),
                u32::from_le_bytes(frame[8..12].try_into().unwrap()),
            )
        } else {
            (0, 0)
        };
        let helper = *self.stats.lock().unwrap();
        let connected_ms = if helper.has_stats {
            helper.connected_ms
        } else {
            self.connected_at
                .lock()
                .unwrap()
                .map_or(0, |at| at.elapsed().as_millis() as u64)
        };
        RdpStats {
            width: if frame_w > 0 { frame_w } else { helper.desktop_width },
            height: if frame_h > 0 { frame_h } else { helper.desktop_height },
            frames: self.frames_received.load(Ordering::Relaxed),
            received_bytes: helper.received_bytes,
            connected_ms,
            sample_ms: self.started_at.elapsed().as_millis() as u64,
            graphics_mode: helper.graphics_mode,
            codecs_seen: helper.codecs_seen,
            has_helper_stats: helper.has_stats,
        }
    }

    pub fn cursor(&self, revision: u32) -> Option<Vec<u8>> {
        let cursor = self.cursor.lock().unwrap();
        (cursor.revision != revision && !cursor.bytes.is_empty()).then(|| cursor.bytes.clone())
    }

    #[cfg(windows)]
    pub fn subscribe_updates(&self) -> watch::Receiver<()> {
        self.updates.subscribe()
    }

    #[cfg(windows)]
    pub async fn wait_for_update(&self, revision: u32, cursor_revision: Option<u32>) {
        // Subscribe before comparing revisions so a frame cannot arrive
        // between the revision check and registration.
        let mut updates = self.updates.subscribe();
        let cursor_changed = cursor_revision.is_some_and(|revision| {
            let cursor = self.cursor.lock().unwrap();
            cursor.revision != revision && !cursor.bytes.is_empty()
        });
        if !cursor_changed && frame_revision(&self.latest_frame()) == revision {
            let _ = tokio::time::timeout(Duration::from_millis(250), updates.changed()).await;
        }
    }

    pub fn resize(&self, width: u16, height: u16, scale: i16, fullscreen: bool) {
        self.viewport.send_if_modified(|current| {
            // Keep the last requested DPI while dragging a window. Fullscreen
            // sends the target monitor's scale together with its new dimensions.
            let scale = if fullscreen {
                scale
            } else {
                current.map_or(scale, |last| i16::from_le_bytes([last[6], last[7]]))
            };
            let next = Some(packet(12, width, height, scale));
            if *current == next {
                return false;
            }
            *current = next;
            true
        });
    }

    pub fn input(&self, kind: u16, a: u16, b: u16, delta: i16) -> Result<(), String> {
        if kind > 13
            || (kind == 0 && a != 3)
            || (kind == 12 && (a == 0 || b == 0 || !(100..=500).contains(&delta)))
            || (kind == 13 && (a != 0 || b != 0 || delta != 0))
        {
            return Err("Invalid remote desktop input".into());
        }
        if kind == 12 {
            self.resize(a, b, delta, true);
            return Ok(());
        }
        self.input
            .try_send(packet(kind, a, b, delta))
            .map_err(|error| error.to_string())?;
        self.input_queued.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

pub fn frame_revision(frame: &[u8]) -> u32 {
    frame
        .get(..4)
        .map_or(0, |bytes| u32::from_le_bytes(bytes.try_into().unwrap()))
}

pub fn frame_metadata(frame: &[u8], revision: u32, thumbnail: bool) -> Vec<u8> {
    let Some(header) = frame.get(..12) else {
        return Vec::new();
    };
    if frame_revision(frame) == revision {
        return Vec::new();
    }
    let mut result = header.to_vec();
    if thumbnail {
        // The full-size frame stays in the native process. Sample only the
        // small preview used by the existing WebView session switcher.
        let width = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
        let height = u32::from_le_bytes(header[8..12].try_into().unwrap()) as usize;
        let scale = (192.0 / width as f64).min(108.0 / height as f64);
        let w = ((width as f64 * scale).round() as usize).max(1);
        let h = ((height as f64 * scale).round() as usize).max(1);
        result.extend_from_slice(&[w as u8, h as u8]);
        for y in 0..h {
            for x in 0..w {
                let i = 12 + 4 * ((y * height / h) * width + x * width / w);
                result.extend_from_slice(&[frame[i + 2], frame[i + 1], frame[i], 255]);
            }
        }
    }
    result
}

fn valid_cursor(payload: &[u8]) -> bool {
    let field = |offset| usize::from(u16::from_le_bytes([payload[offset], payload[offset + 1]]));
    let (width, height, x, y) = (field(0), field(2), field(4), field(6));
    if width == 0 && height == 0 {
        return x <= 1 && y == 0 && payload.len() == 8;
    }
    width <= MAX_CURSOR_SIDE
        && height <= MAX_CURSOR_SIDE
        && x < width
        && y < height
        && payload.len() == 8 + 4 * width * height
}

fn packet(kind: u16, a: u16, b: u16, delta: i16) -> [u8; 8] {
    let mut bytes = [0u8; 8];
    bytes[..2].copy_from_slice(&kind.to_le_bytes());
    bytes[2..4].copy_from_slice(&a.to_le_bytes());
    bytes[4..6].copy_from_slice(&b.to_le_bytes());
    bytes[6..].copy_from_slice(&delta.to_le_bytes());
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpStream;

    #[test]
    fn native_metadata_excludes_full_desktop_pixels() {
        let mut frame = Vec::new();
        for field in [17u32, 1920, 1080] {
            frame.extend_from_slice(&field.to_le_bytes());
        }
        frame.extend([0x22, 0x44, 0x66, 0].repeat(1920 * 1080));
        assert!(frame_metadata(&[], 0, true).is_empty());
        assert!(frame_metadata(&frame, 17, true).is_empty());
        assert_eq!(frame_metadata(&frame, 16, false), frame[..12]);
        let preview = frame_metadata(&frame, 16, true);
        assert_eq!(preview[..12], frame[..12]);
        assert_eq!(preview[12..14], [192, 108]);
        assert_eq!(preview.len(), 14 + 192 * 108 * 4);
        assert!(preview[14..]
            .chunks_exact(4)
            .all(|pixel| pixel == [0x66, 0x44, 0x22, 255]));
    }

    #[tokio::test]
    async fn authenticated_bridge_keeps_frames_and_revokes_clipboard_on_switch() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut command = Command::new("unused-rdp-fixture");
            let bridge = Bridge::prepare(&mut command).await.unwrap();
            let env = |name| {
                command
                    .as_std()
                    .get_envs()
                    .find_map(|(key, value)| {
                        (key == name).then(|| value.unwrap().to_string_lossy().into_owned())
                    })
                    .unwrap()
            };
            let port: u16 = env("CALABI_RDP_WORKSPACE_PORT").parse().unwrap();
            let address = (std::net::Ipv4Addr::LOCALHOST, port);
            let mut wrong = TcpStream::connect(address).await.unwrap();
            wrong.write_all(&[b'0'; 32]).await.unwrap();
            assert_eq!(wrong.read(&mut [0]).await.unwrap(), 0);

            let mut peer = TcpStream::connect(address).await.unwrap();
            peer.write_all(env("CALABI_RDP_WORKSPACE_TOKEN").as_bytes())
                .await
                .unwrap();
            let mut control = [0; 8];
            peer.read_exact(&mut control).await.unwrap();
            assert_eq!(control, packet(0, 0, 0, 0));
            assert!(!bridge.accepts_clipboard());

            #[cfg(windows)]
            let mut waiting = Box::pin(bridge.wait_for_update(0, None));
            #[cfg(windows)]
            assert!(futures_util::poll!(&mut waiting).is_pending());
            peer.write_all(&[1, 0, 0, 0, 1, 0, 0, 0, 4, 0, 0, 0, 30, 20, 10, 255])
                .await
                .unwrap();
            #[cfg(windows)]
            tokio::time::timeout(Duration::from_millis(150), waiting).await.unwrap();
            let frame = loop {
                let frame = bridge.frame(0);
                if !frame.is_empty() {
                    break frame;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            };
            assert_eq!(frame, [1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 30, 20, 10, 255]);
            assert!(bridge.frame(1).is_empty());

            let mut shape = [0, 0, 0, 0, 0, 0, 0, 0, 12, 0, 0, 0, 1, 0, 1, 0, 1, 0, 0, 0, 10, 20, 30, 255];
            peer.write_all(&shape).await.unwrap(); // Invalid hotspot is ignored.
            shape[16] = 0;
            peer.write_all(&shape).await.unwrap();
            let cursor = loop {
                if let Some(cursor) = bridge.cursor(0) {
                    break cursor;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            };
            shape[..12].copy_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            assert_eq!(cursor, shape);
            assert!(bridge.cursor(1).is_none());
            assert!(bridge.frame(1).is_empty());

            let mut stats_packet = Vec::with_capacity(44);
            for field in [0u32, 1, 32] {
                stats_packet.extend_from_slice(&field.to_le_bytes());
            }
            stats_packet.extend_from_slice(&1_234_567u64.to_le_bytes());
            stats_packet.extend_from_slice(&42_000u64.to_le_bytes());
            stats_packet.extend_from_slice(&3u32.to_le_bytes());
            stats_packet.extend_from_slice(&(1u32 << 15).to_le_bytes());
            stats_packet.extend_from_slice(&1920u32.to_le_bytes());
            stats_packet.extend_from_slice(&1080u32.to_le_bytes());
            peer.write_all(&stats_packet).await.unwrap();
            let stats = loop {
                let stats = bridge.stats();
                if stats.has_helper_stats {
                    break stats;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            };
            assert_eq!(stats.width, 1);
            assert_eq!(stats.height, 1);
            assert_eq!(stats.frames, 1);
            assert_eq!(stats.received_bytes, 1_234_567);
            assert_eq!(stats.connected_ms, 42_000);
            assert_eq!(stats.graphics_mode, 3);
            assert_eq!(stats.codecs_seen, 1u32 << 15);

            // Verify shared-memory zero-TCP-payload frame notifications on both ping-pong slots.
            let shm_path = env("CALABI_RDP_WORKSPACE_SHM");
            let mut shm_file = OpenOptions::new().read(true).write(true).open(&shm_path).unwrap();
            use std::io::Seek;
            for (slot, pixel) in [(0u32, [11u8, 22, 33, 255]), (1u32, [44u8, 55, 66, 255])] {
                let offset = (slot as usize) * SHM_SLOT_BYTES;
                shm_file.seek(std::io::SeekFrom::Start(offset as u64)).unwrap();
                shm_file.write_all(&pixel).unwrap();
                shm_file.flush().unwrap();
                let mut notify = Vec::with_capacity(32);
                for field in [0u32, 2, 20, 1, 1, slot, offset as u32, 4] {
                    notify.extend_from_slice(&field.to_le_bytes());
                }
                peer.write_all(&notify).await.unwrap();
                let expected_rev = 2 + slot;
                let shm_frame = loop {
                    let f = bridge.latest_frame();
                    if frame_revision(&f) == expected_rev {
                        break f;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                };
                assert_eq!(&shm_frame[12..16], &pixel);
            }
            assert_eq!(bridge.stats().frames, 3);

            bridge.resize(1024, 576, 100, false);
            bridge.resize(1440, 900, 200, true);
            bridge.select(true).unwrap();
            peer.read_exact(&mut control).await.unwrap();
            assert_eq!(control, packet(0, 0, 0, 0));
            peer.read_exact(&mut control).await.unwrap();
            assert_eq!(control, packet(0, 1, 0, 0));
            peer.read_exact(&mut control).await.unwrap();
            assert_eq!(control, packet(12, 1440, 900, 200));
            bridge.resize(1280, 800, 100, false);
            peer.read_exact(&mut control).await.unwrap();
            assert_eq!(control, packet(12, 1280, 800, 200));
            assert!(bridge.accepts_clipboard());
            assert!(bridge.input(13, 1, 0, 0).is_err());
            bridge.input(13, 0, 0, 0).unwrap();
            peer.read_exact(&mut control).await.unwrap();
            assert_eq!(control, packet(13, 0, 0, 0));
            bridge.select(false).unwrap();
            assert!(!bridge.accepts_clipboard());
            peer.read_exact(&mut control).await.unwrap();
            assert_eq!(control, packet(0, 0, 0, 0));
            bridge.resize(1920, 1080, 100, true);
            bridge.select(true).unwrap();
            peer.read_exact(&mut control).await.unwrap();
            assert_eq!(control, packet(0, 0, 0, 0));
            peer.read_exact(&mut control).await.unwrap();
            assert_eq!(control, packet(0, 1, 0, 0));
            peer.read_exact(&mut control).await.unwrap();
            assert_eq!(control, packet(12, 1920, 1080, 100));
            #[cfg(windows)]
            {
                bridge.resize(3840, 2160, 150, true);
                peer.read_exact(&mut control).await.unwrap();
                assert_eq!(control, packet(12, 3840, 2160, 150));
                let (width, height) = (3840u32, 2160u32);
                let size = width * height * 4;
                for field in [width, height, size] {
                    peer.write_all(&field.to_le_bytes()).await.unwrap();
                }
                peer.write_all(&vec![0x7f; size as usize]).await.unwrap();
                let frame = loop {
                    let frame = bridge.latest_frame();
                    if frame_revision(&frame) == 4 {
                        break frame;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                };
                assert_eq!(frame[4..8], width.to_le_bytes());
                assert_eq!(frame[8..12], height.to_le_bytes());
                assert_eq!(frame.len(), 12 + size as usize);
                assert_eq!(frame.last(), Some(&0x7f));
            }
            bridge.stop();
            peer.read_exact(&mut control).await.unwrap();
            assert_eq!(control, packet(0, 2, 0, 0));
        })
        .await
        .unwrap();
    }
}

// A small RGBA frame crosses the local agent pipe; full desktop pixels stay here.
pub fn history_preview(frame: &[u8]) -> Option<String> {
    let header = frame.get(..12)?;
    let width = u32::from_le_bytes(header[4..8].try_into().ok()?) as usize;
    let height = u32::from_le_bytes(header[8..12].try_into().ok()?) as usize;
    if width == 0 || height == 0 || width > MAX_SIDE as usize || height > MAX_SIDE as usize
        || frame.len() != 12 + width * height * 4 { return None; }
    let preview = frame_metadata(frame, 0, true);
    if preview.len() < 14 { return None; }
    use std::fmt::Write;
    let mut encoded = String::with_capacity((preview.len() - 12) * 2);
    for byte in &preview[12..] { let _ = write!(encoded, "{byte:02x}"); }
    Some(encoded)
}

#[cfg(test)]
mod history_preview_tests {
    #[test]
    fn preview_uses_real_pixels_and_rejects_incomplete_frames() {
        assert!(super::history_preview(&[]).is_none());
        let mut frame = Vec::new();
        for n in [1u32, 2, 1] { frame.extend_from_slice(&n.to_le_bytes()); }
        frame.extend_from_slice(&[0, 0, 255, 0, 0, 255, 0, 0]);
        let preview = super::history_preview(&frame).unwrap();
        assert!(preview.starts_with("c060ff0000ff"));
        assert!(preview.contains("00ff00ff"));
        frame.pop();
        assert!(super::history_preview(&frame).is_none());
    }
}
