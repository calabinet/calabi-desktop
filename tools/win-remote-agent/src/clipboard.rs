//! Ordinary-user-session Windows clipboard watcher and writer (2).
//!
//! Security & Privacy Invariants:
//! - Runs ONLY inside the ordinary-user `--user-helper` process (never SYSTEM).
//! - Filters out password-manager / sensitive clipboard formats:
//!   `ExcludeClipboardContentFromMonitorProcessing`, `Clipboard Viewer Ignore`,
//!   `CanIncludeInClipboardHistory == 0`, and Calabi's own `CalabiRdpCopyOwnedV1`.
//! - Suppresses echo loops using both clipboard sequence numbers and content hashes.
//! - Supports UTF-8 text (LF on wire <-> CRLF on Windows, <= 1 MiB), PNG images
//!   ("PNG" + CF_DIB/CF_DIBV5, <= 8 MiB, <= 32M pixels), and CF_HDROP paths-3.

use std::collections::VecDeque;
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc::{self, Receiver, Sender},
    Arc, Mutex,
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{BITMAPINFOHEADER, BI_BITFIELDS, BI_RGB};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
    GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, RemoveClipboardFormatListener, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
use windows::Win32::System::Ole::{CF_DIB, CF_DIBV5, CF_HDROP, CF_UNICODETEXT};
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, PostMessageW,
    PostQuitMessage, RegisterClassW, TranslateMessage, HWND_MESSAGE, MSG, WM_APP,
    WM_CLIPBOARDUPDATE, WM_DESTROY, WNDCLASSW,
};

use crate::protocol::{CLIPBOARD_IMAGE_LIMIT, CLIPBOARD_LIMIT};

const MAX_IMAGE_PIXELS: usize = 32_000_000;
const WM_APP_WRITE: u32 = WM_APP + 1;
const WM_APP_STOP: u32 = WM_APP + 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardEvent {
    Text(String),
    Png(Vec<u8>),
    Files(Vec<PathBuf>, u32),
    ClearedFiles,
}

#[derive(Debug, Clone)]
pub enum ClipboardWrite {
    Text(String),
    Png(Vec<u8>),
}

/// Normalizes Windows CRLF/CR line endings to wire-protocol LF.
pub fn to_protocol_lf(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Converts wire-protocol LF text into Windows CRLF text.
pub fn to_windows_crlf(text: &str) -> String {
    let lf = to_protocol_lf(text);
    lf.replace('\n', "\r\n")
}

pub fn is_valid_png(bytes: &[u8]) -> bool {
    bytes.len() >= 24
        && bytes.len() <= CLIPBOARD_IMAGE_LIMIT
        && bytes[..8] == [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]
}

pub fn fnv1a_key(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h ^ ((bytes.len() as u64).rotate_left(32))
}

/// Decodes a PNG into a 32-bit bottom-up BGRA CF_DIB payload for universal Windows paste compatibility.
pub fn png_to_dib(png_bytes: &[u8]) -> Result<Vec<u8>, String> {
    if !is_valid_png(png_bytes) {
        return Err("invalid or oversized PNG".into());
    }
    let mut dec = png::Decoder::new(Cursor::new(png_bytes));
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = dec.read_info().map_err(|e| format!("png header: {e}"))?;
    let info = reader.info();
    let w = info.width as usize;
    let h = info.height as usize;
    let pixels = w
        .checked_mul(h)
        .filter(|&p| p > 0 && p <= MAX_IMAGE_PIXELS)
        .ok_or("PNG image dimensions out of range")?;
    let buf_size = reader
        .output_buffer_size()
        .ok_or("invalid PNG output buffer size")?;
    let mut buf = vec![0u8; buf_size];
    let frame = reader
        .next_frame(&mut buf)
        .map_err(|e| format!("png decode: {e}"))?;
    let src = &buf[..frame.buffer_size()];
    let fw = frame.width as usize;
    let fh = frame.height as usize;
    if fw * fh != pixels {
        return Err("PNG frame dimension mismatch".into());
    }

    let hdr_size = std::mem::size_of::<BITMAPINFOHEADER>();
    let pixel_bytes = pixels * 4;
    let mut out = vec![0u8; hdr_size + pixel_bytes];
    let hdr = BITMAPINFOHEADER {
        biSize: hdr_size as u32,
        biWidth: fw as i32,
        biHeight: fh as i32, // positive = standard bottom-up DIB
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        biSizeImage: pixel_bytes as u32,
        biXPelsPerMeter: 0,
        biYPelsPerMeter: 0,
        biClrUsed: 0,
        biClrImportant: 0,
    };
    unsafe {
        std::ptr::copy_nonoverlapping(
            &hdr as *const BITMAPINFOHEADER as *const u8,
            out.as_mut_ptr(),
            hdr_size,
        );
    }

    let dst = &mut out[hdr_size..];
    for y in 0..fh {
        let dst_row = (fh - 1 - y) * fw * 4;
        match frame.color_type {
            png::ColorType::Rgba => {
                let row = &src[y * fw * 4..(y + 1) * fw * 4];
                for x in 0..fw {
                    let s = x * 4;
                    let d = dst_row + x * 4;
                    dst[d] = row[s + 2];
                    dst[d + 1] = row[s + 1];
                    dst[d + 2] = row[s];
                    dst[d + 3] = row[s + 3];
                }
            }
            png::ColorType::Rgb => {
                let row = &src[y * fw * 3..(y + 1) * fw * 3];
                for x in 0..fw {
                    let s = x * 3;
                    let d = dst_row + x * 4;
                    dst[d] = row[s + 2];
                    dst[d + 1] = row[s + 1];
                    dst[d + 2] = row[s];
                    dst[d + 3] = 255;
                }
            }
            png::ColorType::GrayscaleAlpha => {
                let row = &src[y * fw * 2..(y + 1) * fw * 2];
                for x in 0..fw {
                    let s = x * 2;
                    let d = dst_row + x * 4;
                    let g = row[s];
                    dst[d] = g;
                    dst[d + 1] = g;
                    dst[d + 2] = g;
                    dst[d + 3] = row[s + 1];
                }
            }
            png::ColorType::Grayscale => {
                let row = &src[y * fw..(y + 1) * fw];
                for x in 0..fw {
                    let d = dst_row + x * 4;
                    let g = row[x];
                    dst[d] = g;
                    dst[d + 1] = g;
                    dst[d + 2] = g;
                    dst[d + 3] = 255;
                }
            }
            other => return Err(format!("unsupported PNG color type: {other:?}")),
        }
    }
    Ok(out)
}

/// Encodes a Windows CF_DIB / CF_DIBV5 (24-bit BGR or 32-bit BGRA/bitfields) buffer into PNG bytes.
pub fn dib_to_png(dib: &[u8]) -> Result<Vec<u8>, String> {
    let min_hdr = std::mem::size_of::<BITMAPINFOHEADER>();
    if dib.len() < min_hdr {
        return Err("short DIB header".into());
    }
    let hdr = unsafe { std::ptr::read_unaligned(dib.as_ptr() as *const BITMAPINFOHEADER) };
    let header_len = hdr.biSize as usize;
    if header_len < min_hdr || header_len > dib.len() {
        return Err("invalid DIB header size".into());
    }
    let w = hdr.biWidth;
    let h_signed = hdr.biHeight;
    if w <= 0 || h_signed == 0 || h_signed == i32::MIN {
        return Err("invalid DIB dimensions".into());
    }
    let width = w as usize;
    let height = h_signed.unsigned_abs() as usize;
    let top_down = h_signed < 0;
    let pixels = width
        .checked_mul(height)
        .filter(|&p| p > 0 && p <= MAX_IMAGE_PIXELS)
        .ok_or("DIB dimensions out of range")?;

    let bpp = hdr.biBitCount;
    let comp = hdr.biCompression;
    if bpp != 24 && bpp != 32 {
        return Err(format!("unsupported DIB bit depth: {bpp}"));
    }
    if comp != BI_RGB.0 && comp != BI_BITFIELDS.0 {
        return Err(format!("unsupported DIB compression: {comp}"));
    }

    // Standard BITMAPINFOHEADER (40 bytes) with BI_BITFIELDS appends 3 DWORD channel masks (12 bytes).
    // BITMAPV4/V5 headers (>= 52 bytes) already embed the masks inside biSize.
    let mut mask_r = 0x00FF_0000u32;
    let mut mask_g = 0x0000_FF00u32;
    let mut mask_b = 0x0000_00FFu32;
    let mut mask_a = 0xFF00_0000u32;
    let mut pixel_offset = header_len;
    if comp == BI_BITFIELDS.0 {
        if header_len == min_hdr {
            if dib.len() < header_len + 12 {
                return Err("truncated BI_BITFIELDS masks".into());
            }
            mask_r = u32::from_le_bytes(dib[header_len..header_len + 4].try_into().unwrap());
            mask_g = u32::from_le_bytes(dib[header_len + 4..header_len + 8].try_into().unwrap());
            mask_b = u32::from_le_bytes(dib[header_len + 8..header_len + 12].try_into().unwrap());
            mask_a = 0;
            pixel_offset += 12;
        } else if header_len >= min_hdr + 16 {
            mask_r = u32::from_le_bytes(dib[min_hdr..min_hdr + 4].try_into().unwrap());
            mask_g = u32::from_le_bytes(dib[min_hdr + 4..min_hdr + 8].try_into().unwrap());
            mask_b = u32::from_le_bytes(dib[min_hdr + 8..min_hdr + 12].try_into().unwrap());
            mask_a = u32::from_le_bytes(dib[min_hdr + 12..min_hdr + 16].try_into().unwrap());
        }
    }
    if hdr.biClrUsed > 0 {
        pixel_offset = pixel_offset.saturating_add((hdr.biClrUsed as usize) * 4);
    }

    let row_stride = ((width * (bpp as usize) + 31) / 32) * 4;
    let needed = pixel_offset
        .checked_add(
            row_stride
                .checked_mul(height)
                .ok_or("DIB stride overflow")?,
        )
        .ok_or("DIB size overflow")?;
    if dib.len() < needed {
        return Err("truncated DIB pixel data".into());
    }

    let extract = |val: u32, mask: u32| -> u8 {
        if mask == 0 {
            return 0;
        }
        let shift = mask.trailing_zeros();
        let max_v = mask >> shift;
        let raw = (val & mask) >> shift;
        if max_v == 255 {
            raw as u8
        } else {
            ((raw as u64 * 255) / max_v.max(1) as u64) as u8
        }
    };

    let mut rgba = vec![0u8; pixels * 4];
    let mut any_nonzero_alpha = false;
    for y in 0..height {
        let src_y = if top_down { y } else { height - 1 - y };
        let src_row =
            &dib[pixel_offset + src_y * row_stride..pixel_offset + (src_y + 1) * row_stride];
        let dst_row = &mut rgba[y * width * 4..(y + 1) * width * 4];
        if bpp == 24 {
            for x in 0..width {
                let s = x * 3;
                let d = x * 4;
                dst_row[d] = src_row[s + 2];
                dst_row[d + 1] = src_row[s + 1];
                dst_row[d + 2] = src_row[s];
                dst_row[d + 3] = 255;
            }
            any_nonzero_alpha = true;
        } else if comp == BI_RGB.0 {
            for x in 0..width {
                let s = x * 4;
                let d = x * 4;
                let a = src_row[s + 3];
                if a != 0 {
                    any_nonzero_alpha = true;
                }
                dst_row[d] = src_row[s + 2];
                dst_row[d + 1] = src_row[s + 1];
                dst_row[d + 2] = src_row[s];
                dst_row[d + 3] = a;
            }
        } else {
            for x in 0..width {
                let s = x * 4;
                let d = x * 4;
                let px = u32::from_le_bytes(src_row[s..s + 4].try_into().unwrap());
                dst_row[d] = extract(px, mask_r);
                dst_row[d + 1] = extract(px, mask_g);
                dst_row[d + 2] = extract(px, mask_b);
                let a = if mask_a != 0 {
                    extract(px, mask_a)
                } else {
                    255
                };
                if a != 0 {
                    any_nonzero_alpha = true;
                }
                dst_row[d + 3] = a;
            }
        }
    }
    // Many Windows apps (GDI BitBlt / PrintScreen) leave alpha byte 0 in 32-bit BI_RGB DIBs.
    if !any_nonzero_alpha {
        for px in rgba.chunks_exact_mut(4) {
            px[3] = 255;
        }
    }

    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, width as u32, height as u32);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        let mut writer = enc
            .write_header()
            .map_err(|e| format!("png write_header: {e}"))?;
        writer
            .write_image_data(&rgba)
            .map_err(|e| format!("png write_image_data: {e}"))?;
    }
    if out.len() > CLIPBOARD_IMAGE_LIMIT {
        return Err("encoded PNG exceeds 8 MiB limit".into());
    }
    Ok(out)
}

// --- Real Win32 Clipboard Watcher (HWND_MESSAGE + WM_CLIPBOARDUPDATE) ---

#[derive(Default)]
struct RegisteredFormats {
    png: u32,
    exclude_monitor: u32,
    can_history: u32,
    can_cloud: u32,
    viewer_ignore: u32,
    calabi_owned: u32,
    html: u32,
    biff12: u32,
    biff8: u32,
    xml_spreadsheet: u32,
}

impl RegisteredFormats {
    fn register() -> Self {
        unsafe {
            Self {
                png: RegisterClipboardFormatW(w!("PNG")),
                exclude_monitor: RegisterClipboardFormatW(w!(
                    "ExcludeClipboardContentFromMonitorProcessing"
                )),
                can_history: RegisterClipboardFormatW(w!("CanIncludeInClipboardHistory")),
                can_cloud: RegisterClipboardFormatW(w!("CanUploadToCloudClipboard")),
                viewer_ignore: RegisterClipboardFormatW(w!("Clipboard Viewer Ignore")),
                calabi_owned: RegisterClipboardFormatW(w!("CalabiRdpCopyOwnedV1")),
                html: RegisterClipboardFormatW(w!("HTML Format")),
                biff12: RegisterClipboardFormatW(w!("Biff12")),
                biff8: RegisterClipboardFormatW(w!("Biff8")),
                xml_spreadsheet: RegisterClipboardFormatW(w!("XML Spreadsheet")),
            }
        }
    }
}

struct WatcherShared {
    files_enabled: AtomicBool,
    pending_writes: Mutex<VecDeque<ClipboardWrite>>,
    events_tx: Sender<ClipboardEvent>,
    hwnd: AtomicUsize,
}

pub struct ClipboardWatcher {
    shared: Arc<WatcherShared>,
    pub events: Receiver<ClipboardEvent>,
    handle: Option<JoinHandle<()>>,
}

struct ThreadLocalState {
    shared: Arc<WatcherShared>,
    fmts: RegisteredFormats,
    last_written_seq: u32,
    last_text_key: u64,
    last_png_key: u64,
    had_file_offer: bool,
}

thread_local! {
    static WATCHER_STATE: std::cell::RefCell<Option<ThreadLocalState>> = const { std::cell::RefCell::new(None) };
}

impl ClipboardWatcher {
    pub fn start(files_enabled: bool) -> Result<Self, String> {
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(WatcherShared {
            files_enabled: AtomicBool::new(files_enabled),
            pending_writes: Mutex::new(VecDeque::new()),
            events_tx: tx,
            hwnd: AtomicUsize::new(0),
        });
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
        let shared_bg = Arc::clone(&shared);
        let handle = thread::spawn(move || {
            run_clipboard_thread(shared_bg, ready_tx);
        });
        match ready_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(())) => Ok(Self {
                shared,
                events: rx,
                handle: Some(handle),
            }),
            Ok(Err(e)) => {
                let _ = handle.join();
                Err(e)
            }
            Err(_) => {
                let _ = handle.join();
                Err("clipboard watcher thread startup timed out".into())
            }
        }
    }

    pub fn set_files_enabled(&self, enabled: bool) {
        self.shared.files_enabled.store(enabled, Ordering::Release);
    }

    pub fn write(&self, item: ClipboardWrite) {
        {
            let mut q = self
                .shared
                .pending_writes
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if q.len() >= 8 {
                q.pop_front();
            }
            q.push_back(item);
        }
        let raw = self.shared.hwnd.load(Ordering::Acquire);
        if raw != 0 {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(raw as *mut _)),
                    WM_APP_WRITE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }
}

impl Drop for ClipboardWatcher {
    fn drop(&mut self) {
        let raw = self.shared.hwnd.swap(0, Ordering::AcqRel);
        if raw != 0 {
            unsafe {
                let _ = PostMessageW(Some(HWND(raw as *mut _)), WM_APP_STOP, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn open_clipboard_retry(hwnd: HWND) -> bool {
    for _ in 0..5 {
        if unsafe { OpenClipboard(Some(hwnd)).is_ok() } {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    false
}

fn dword_flag_disallows(bytes: Option<&[u8]>) -> bool {
    match bytes {
        Some(b) if b.len() >= 4 => u32::from_le_bytes([b[0], b[1], b[2], b[3]]) == 0,
        _ => true,
    }
}

fn format_is_zero_dword(fmt: u32) -> bool {
    if fmt == 0 || unsafe { IsClipboardFormatAvailable(fmt).is_err() } {
        return false;
    }
    let Ok(h) = (unsafe { GetClipboardData(fmt) }) else {
        return true;
    };
    let hglobal = HGLOBAL(h.0);
    let sz = unsafe { GlobalSize(hglobal) };
    if sz < 4 {
        return true;
    }
    let ptr = unsafe { GlobalLock(hglobal) };
    if ptr.is_null() {
        return true;
    }
    let raw = unsafe { std::slice::from_raw_parts(ptr as *const u8, 4) };
    let disallows = dword_flag_disallows(Some(raw));
    let _ = unsafe { GlobalUnlock(hglobal) };
    disallows
}

fn is_sensitive_clipboard(fmts: &RegisteredFormats) -> bool {
    unsafe {
        if fmts.exclude_monitor != 0 && IsClipboardFormatAvailable(fmts.exclude_monitor).is_ok() {
            return true;
        }
        if fmts.viewer_ignore != 0 && IsClipboardFormatAvailable(fmts.viewer_ignore).is_ok() {
            return true;
        }
        if fmts.calabi_owned != 0 && IsClipboardFormatAvailable(fmts.calabi_owned).is_ok() {
            return true;
        }
        if format_is_zero_dword(fmts.can_history) || format_is_zero_dword(fmts.can_cloud) {
            return true;
        }
    }
    false
}

fn read_clipboard_bytes(fmt: u32, max_bytes: usize) -> Option<Vec<u8>> {
    if fmt == 0 || unsafe { IsClipboardFormatAvailable(fmt).is_err() } {
        return None;
    }
    let h = unsafe { GetClipboardData(fmt).ok()? };
    let hglobal = HGLOBAL(h.0);
    let sz = unsafe { GlobalSize(hglobal) };
    if sz == 0 || sz > max_bytes {
        return None;
    }
    let ptr = unsafe { GlobalLock(hglobal) };
    if ptr.is_null() {
        return None;
    }
    let slice = unsafe { std::slice::from_raw_parts(ptr as *const u8, sz) };
    let out = slice.to_vec();
    let _ = unsafe { GlobalUnlock(hglobal) };
    Some(out)
}

fn read_clipboard_unicode_text() -> Option<String> {
    if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT.0 as u32).is_err() } {
        return None;
    }
    let h = unsafe { GetClipboardData(CF_UNICODETEXT.0 as u32).ok()? };
    let hglobal = HGLOBAL(h.0);
    let sz = unsafe { GlobalSize(hglobal) };
    // UTF-16LE can be up to 2x UTF-8 bytes; bound generously at 4 MiB before UTF-8 size check.
    if sz < 2 || sz > CLIPBOARD_LIMIT * 4 {
        return None;
    }
    let ptr = unsafe { GlobalLock(hglobal) };
    if ptr.is_null() {
        return None;
    }
    let units = unsafe { std::slice::from_raw_parts(ptr as *const u16, sz / 2) };
    let len = units.iter().position(|&c| c == 0).unwrap_or(units.len());
    let text = String::from_utf16_lossy(&units[..len]);
    let _ = unsafe { GlobalUnlock(hglobal) };
    let lf = to_protocol_lf(&text);
    if lf.is_empty() || lf.len() > CLIPBOARD_LIMIT {
        return None;
    }
    Some(lf)
}

fn read_clipboard_hdrop() -> Option<Vec<PathBuf>> {
    if unsafe { IsClipboardFormatAvailable(CF_HDROP.0 as u32).is_err() } {
        return None;
    }
    let h = unsafe { GetClipboardData(CF_HDROP.0 as u32).ok()? };
    let hdrop = HDROP(h.0);
    let count = unsafe { DragQueryFileW(hdrop, 0xFFFF_FFFF, None) };
    if count == 0 {
        return None;
    }
    let mut paths = Vec::with_capacity((count as usize).min(64));
    for i in 0..count {
        let len = unsafe { DragQueryFileW(hdrop, i, None) };
        if len == 0 || len > 32768 {
            continue;
        }
        let mut buf = vec![0u16; (len as usize) + 1];
        let got = unsafe { DragQueryFileW(hdrop, i, Some(&mut buf)) };
        if got > 0 {
            paths.push(PathBuf::from(String::from_utf16_lossy(
                &buf[..got as usize],
            )));
        }
    }
    if paths.is_empty() {
        None
    } else {
        Some(paths)
    }
}

fn alloc_global_copy(bytes: &[u8]) -> Result<HANDLE, String> {
    unsafe {
        let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes.len())
            .map_err(|e| format!("GlobalAlloc({}): {e}", bytes.len()))?;
        let ptr = GlobalLock(hmem);
        if ptr.is_null() {
            let _ = GlobalFree(Some(hmem));
            return Err("GlobalLock returned null".into());
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr as *mut u8, bytes.len());
        let _ = GlobalUnlock(hmem);
        Ok(HANDLE(hmem.0))
    }
}

fn revoke_files(st: &mut ThreadLocalState) {
    if std::mem::take(&mut st.had_file_offer) {
        let _ = st.shared.events_tx.send(ClipboardEvent::ClearedFiles);
    }
}

pub fn sequence_current(seq: u32) -> bool {
    seq != 0 && seq == unsafe { GetClipboardSequenceNumber() }
}

fn write_clipboard_item(hwnd: HWND, st: &mut ThreadLocalState, item: ClipboardWrite) {
    if crate::capture::input_desktop() != "default" {
        return;
    }
    match item {
        ClipboardWrite::Text(text) => {
            if text.is_empty() || text.len() > CLIPBOARD_LIMIT {
                return;
            }
            let lf = to_protocol_lf(&text);
            let crlf = to_windows_crlf(&lf);
            let mut utf16: Vec<u16> = crlf.encode_utf16().collect();
            utf16.push(0);
            let raw =
                unsafe { std::slice::from_raw_parts(utf16.as_ptr() as *const u8, utf16.len() * 2) };
            let Ok(h) = alloc_global_copy(raw) else {
                return;
            };
            if !open_clipboard_retry(hwnd) {
                unsafe {
                    let _ = GlobalFree(Some(HGLOBAL(h.0)));
                }
                return;
            }
            revoke_files(st);
            let _ = unsafe { EmptyClipboard() };
            let ok = unsafe { SetClipboardData(CF_UNICODETEXT.0 as u32, Some(h)).is_ok() };
            if !ok {
                unsafe {
                    let _ = GlobalFree(Some(HGLOBAL(h.0)));
                }
            } else {
                st.last_text_key = fnv1a_key(lf.as_bytes());
                st.last_png_key = 0;
                st.had_file_offer = false;
            }
            let _ = unsafe { CloseClipboard() };
            st.last_written_seq = unsafe { GetClipboardSequenceNumber() };
        }
        ClipboardWrite::Png(png_bytes) => {
            let Ok(dib) = png_to_dib(&png_bytes) else {
                return;
            };
            let Ok(h_dib) = alloc_global_copy(&dib) else {
                return;
            };
            let h_png = if st.fmts.png != 0 {
                alloc_global_copy(&png_bytes).ok()
            } else {
                None
            };
            if !open_clipboard_retry(hwnd) {
                unsafe {
                    let _ = GlobalFree(Some(HGLOBAL(h_dib.0)));
                    if let Some(hp) = h_png {
                        let _ = GlobalFree(Some(HGLOBAL(hp.0)));
                    }
                }
                return;
            }
            revoke_files(st);
            let _ = unsafe { EmptyClipboard() };
            let mut any_ok = false;
            if unsafe { SetClipboardData(CF_DIB.0 as u32, Some(h_dib)).is_ok() } {
                any_ok = true;
            } else {
                unsafe {
                    let _ = GlobalFree(Some(HGLOBAL(h_dib.0)));
                }
            }
            if let Some(hp) = h_png {
                if unsafe { SetClipboardData(st.fmts.png, Some(hp)).is_ok() } {
                    any_ok = true;
                } else {
                    unsafe {
                        let _ = GlobalFree(Some(HGLOBAL(hp.0)));
                    }
                }
            }
            if any_ok {
                st.last_png_key = fnv1a_key(&png_bytes);
                st.last_text_key = 0;
                st.had_file_offer = false;
            }
            let _ = unsafe { CloseClipboard() };
            st.last_written_seq = unsafe { GetClipboardSequenceNumber() };
        }
    }
}

fn handle_clipboard_update(hwnd: HWND, st: &mut ThreadLocalState) {
    let seq = unsafe { GetClipboardSequenceNumber() };
    if seq != 0 && seq == st.last_written_seq {
        return;
    }
    if crate::capture::input_desktop() != "default" || !open_clipboard_retry(hwnd) {
        revoke_files(st);
        return;
    }
    if is_sensitive_clipboard(&st.fmts) {
        revoke_files(st);
        st.last_text_key = 0;
        st.last_png_key = 0;
        let _ = unsafe { CloseClipboard() };
        return;
    }

    let files_enabled = st.shared.files_enabled.load(Ordering::Acquire);
    let mut emitted: Option<ClipboardEvent> = None;

    if files_enabled {
        if let Some(paths) = read_clipboard_hdrop() {
            st.had_file_offer = true;
            st.last_text_key = 0;
            st.last_png_key = 0;
            emitted = Some(ClipboardEvent::Files(paths, seq));
        }
    }

    if emitted.is_none() {
        let is_spreadsheet = unsafe {
            (st.fmts.biff12 != 0 && IsClipboardFormatAvailable(st.fmts.biff12).is_ok())
                || (st.fmts.biff8 != 0 && IsClipboardFormatAvailable(st.fmts.biff8).is_ok())
                || (st.fmts.xml_spreadsheet != 0
                    && IsClipboardFormatAvailable(st.fmts.xml_spreadsheet).is_ok())
        };
        let has_html =
            st.fmts.html != 0 && unsafe { IsClipboardFormatAvailable(st.fmts.html).is_ok() };

        // Prefer image when PNG or DIB/DIBV5 is present and it's not an Excel/tabular text copy.
        let mut png_out: Option<Vec<u8>> = None;
        if !is_spreadsheet {
            if let Some(raw_png) = read_clipboard_bytes(st.fmts.png, CLIPBOARD_IMAGE_LIMIT) {
                if is_valid_png(&raw_png) {
                    png_out = Some(raw_png);
                }
            }
            if png_out.is_none() && !has_html {
                if let Some(dib5) =
                    read_clipboard_bytes(CF_DIBV5.0 as u32, CLIPBOARD_IMAGE_LIMIT * 4)
                {
                    png_out = dib_to_png(&dib5).ok();
                } else if let Some(dib) =
                    read_clipboard_bytes(CF_DIB.0 as u32, CLIPBOARD_IMAGE_LIMIT * 4)
                {
                    png_out = dib_to_png(&dib).ok();
                }
            }
        }

        if let Some(png_bytes) = png_out {
            let key = fnv1a_key(&png_bytes);
            if key != st.last_png_key {
                st.last_png_key = key;
                st.last_text_key = 0;
                emitted = Some(ClipboardEvent::Png(png_bytes));
            }
        } else if let Some(text) = read_clipboard_unicode_text() {
            let key = fnv1a_key(text.as_bytes());
            if key != st.last_text_key {
                st.last_text_key = key;
                st.last_png_key = 0;
                emitted = Some(ClipboardEvent::Text(text));
            }
        }
    }

    let _ = unsafe { CloseClipboard() };

    if !matches!(emitted, Some(ClipboardEvent::Files(..))) {
        revoke_files(st);
    }
    if let Some(ev) = emitted {
        let _ = st.shared.events_tx.send(ev);
    }
}

unsafe extern "system" fn clipboard_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CLIPBOARDUPDATE => {
            WATCHER_STATE.with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    handle_clipboard_update(hwnd, st);
                }
            });
            LRESULT(0)
        }
        WM_APP_WRITE => {
            WATCHER_STATE.with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    loop {
                        let next = st
                            .shared
                            .pending_writes
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .pop_front();
                        match next {
                            Some(item) => write_clipboard_item(hwnd, st, item),
                            None => break,
                        }
                    }
                }
            });
            LRESULT(0)
        }
        WM_APP_STOP => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn run_clipboard_thread(shared: Arc<WatcherShared>, ready_tx: Sender<Result<(), String>>) {
    let class_name = w!("CalabiWinRemoteClipboardWnd");
    let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
    let wc = WNDCLASSW {
        lpfnWndProc: Some(clipboard_wndproc),
        hInstance: hinst.into(),
        lpszClassName: class_name,
        ..Default::default()
    };
    unsafe {
        let _ = RegisterClassW(&wc);
    }

    let hwnd = match unsafe {
        CreateWindowExW(
            Default::default(),
            class_name,
            PCWSTR::null(),
            Default::default(),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hinst.into()),
            None,
        )
    } {
        Ok(h) => h,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("CreateWindowExW(HWND_MESSAGE): {e}")));
            return;
        }
    };

    if let Err(e) = unsafe { AddClipboardFormatListener(hwnd) } {
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        let _ = ready_tx.send(Err(format!("AddClipboardFormatListener: {e}")));
        return;
    }

    let fmts = RegisteredFormats::register();
    shared.hwnd.store(hwnd.0 as usize, Ordering::Release);
    WATCHER_STATE.with(|cell| {
        *cell.borrow_mut() = Some(ThreadLocalState {
            shared: Arc::clone(&shared),
            fmts,
            last_written_seq: unsafe { GetClipboardSequenceNumber() },
            last_text_key: 0,
            last_png_key: 0,
            had_file_offer: false,
        });
    });

    let _ = ready_tx.send(Ok(()));

    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let _ = RemoveClipboardFormatListener(hwnd);
    }
    shared.hwnd.store(0, Ordering::Release);
    WATCHER_STATE.with(|cell| {
        *cell.borrow_mut() = None;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_rgba_png(w: u32, h: u32) -> Vec<u8> {
        let mut rgba = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let off = ((y * w + x) * 4) as usize;
                rgba[off] = (x * 40) as u8;
                rgba[off + 1] = (y * 60) as u8;
                rgba[off + 2] = 200;
                rgba[off + 3] = 255;
            }
        }
        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, w, h);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().unwrap();
            writer.write_image_data(&rgba).unwrap();
        }
        out
    }

    #[test]
    fn revocation_is_idempotent_and_never_exports_replacement_data() {
        let (events_tx, rx) = mpsc::channel();
        let mut st = ThreadLocalState {
            shared: Arc::new(WatcherShared {
                files_enabled: AtomicBool::new(true),
                pending_writes: Mutex::new(VecDeque::new()),
                events_tx,
                hwnd: AtomicUsize::new(0),
            }),
            fmts: RegisteredFormats::default(),
            last_written_seq: 0,
            last_text_key: 0,
            last_png_key: 0,
            had_file_offer: true,
        };
        revoke_files(&mut st);
        revoke_files(&mut st);
        assert!(matches!(rx.try_recv(), Ok(ClipboardEvent::ClearedFiles)));
        assert!(rx.try_recv().is_err());
        assert!(!sequence_current(0));
        assert!(!dword_flag_disallows(Some(&1u32.to_le_bytes())));
        assert!(dword_flag_disallows(Some(&0u32.to_le_bytes())));
        assert!(dword_flag_disallows(Some(&[1, 0])));
        assert!(dword_flag_disallows(None));
    }

    #[test]
    fn line_ending_conversion_roundtrips_cleanly() {
        assert_eq!(to_protocol_lf("a\r\nb\rc\nd"), "a\nb\nc\nd");
        assert_eq!(to_windows_crlf("a\nb\r\nc"), "a\r\nb\r\nc");
    }

    #[test]
    fn png_to_dib_and_dib_to_png_roundtrip_preserves_pixels() {
        let original = sample_rgba_png(4, 3);
        let dib = png_to_dib(&original).expect("png_to_dib");
        let reencoded = dib_to_png(&dib).expect("dib_to_png");
        assert!(is_valid_png(&reencoded));

        let decode = |bytes: &[u8]| -> Vec<u8> {
            let dec = png::Decoder::new(Cursor::new(bytes));
            let mut reader = dec.read_info().unwrap();
            let mut buf = vec![0u8; reader.output_buffer_size().unwrap()];
            let info = reader.next_frame(&mut buf).unwrap();
            buf[..info.buffer_size()].to_vec()
        };
        assert_eq!(decode(&original), decode(&reencoded));
    }

    #[test]
    fn dib_24bit_and_zero_alpha_32bit_decode_to_opaque_png() {
        // 2x1 32-bit BI_RGB DIB with zero alpha (common GDI BitBlt output)
        let hdr_size = std::mem::size_of::<BITMAPINFOHEADER>();
        let mut dib = vec![0u8; hdr_size + 8];
        let hdr = BITMAPINFOHEADER {
            biSize: hdr_size as u32,
            biWidth: 2,
            biHeight: -1, // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            biSizeImage: 8,
            ..Default::default()
        };
        unsafe {
            std::ptr::copy_nonoverlapping(
                &hdr as *const BITMAPINFOHEADER as *const u8,
                dib.as_mut_ptr(),
                hdr_size,
            );
        }
        // Pixel 0: BGR=(10, 20, 30), A=0; Pixel 1: BGR=(40, 50, 60), A=0
        dib[hdr_size..].copy_from_slice(&[10, 20, 30, 0, 40, 50, 60, 0]);
        let png_bytes = dib_to_png(&dib).expect("dib_to_png");
        let dec = png::Decoder::new(Cursor::new(&png_bytes));
        let mut reader = dec.read_info().unwrap();
        let mut buf = vec![0u8; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut buf).unwrap();
        assert_eq!(
            &buf[..info.buffer_size()],
            &[30, 20, 10, 255, 60, 50, 40, 255]
        );
    }
}
