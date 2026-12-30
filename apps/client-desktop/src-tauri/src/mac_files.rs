//! Files copied on this computer, offered to the Mac session in front.
//!
//! Only the list (names and sizes) goes to the Mac when the session window comes to the front;
//! the Mac asks for the content in 64 KiB parts when ⌘V is pressed there. The paths come from this
//! computer's own clipboard and never leave this process: the page and the Mac name a file only by
//! the offer and its position in it. Before every read the file is checked to be the one offered.
//! This phase offers files from the Windows clipboard only; elsewhere nothing is offered.

use serde_json::{json, Value};
use std::collections::hash_map::RandomState;
use std::collections::HashMap;
use std::fs::File;
use std::hash::{BuildHasher, Hash, Hasher};
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

pub const MAX_FILES: usize = 32;
pub const MAX_TOTAL: u64 = 100 << 20;
pub const CHUNK: u64 = 64 << 10;

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    path: PathBuf,
    name: String,
    size: u64,
    modified: Option<SystemTime>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Offer {
    revision: Option<i64>,
    pub id: String,
    entries: Vec<Entry>,
}

/// Why copied files cannot be offered; the page tells the person.
#[derive(Debug, PartialEq)]
pub enum Refused {
    Folder,
    TooMany,
    TooLarge,
    Unreadable,
}

impl Refused {
    fn code(&self) -> &'static str {
        match self {
            Refused::Folder => "folder",
            Refused::TooMany => "too_many",
            Refused::TooLarge => "too_large",
            Refused::Unreadable => "unreadable",
        }
    }
}

/// The offer for these copied paths: ordinary files only, at most 32 and 100 MiB in all. The same
/// files (same paths, sizes and times) give the same id, so coming back to the window does not
/// offer them again; a changed file gives a new one.
pub fn offer_for(paths: &[PathBuf]) -> Result<Option<Offer>, Refused> {
    if paths.is_empty() {
        return Ok(None);
    }
    if paths.len() > MAX_FILES {
        return Err(Refused::TooMany);
    }
    static KEY: OnceLock<RandomState> = OnceLock::new();
    let mut hasher = KEY.get_or_init(RandomState::new).build_hasher();
    let mut entries = Vec::with_capacity(paths.len());
    let mut total = 0u64;
    for path in paths {
        let meta = std::fs::symlink_metadata(path).map_err(|_| Refused::Unreadable)?;
        if meta.is_dir() {
            return Err(Refused::Folder);
        }
        if !meta.is_file() {
            return Err(Refused::Unreadable);
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.is_empty())
            .ok_or(Refused::Unreadable)?;
        total = total.saturating_add(meta.len());
        if total > MAX_TOTAL {
            return Err(Refused::TooLarge);
        }
        let modified = meta.modified().ok();
        path.hash(&mut hasher);
        meta.len().hash(&mut hasher);
        modified.hash(&mut hasher);
        entries.push(Entry { path: path.clone(), name, size: meta.len(), modified });
    }
    Ok(Some(Offer { revision: None, id: format!("{:016x}", hasher.finish()), entries }))
}

impl Offer {
    pub fn listing(&self) -> Value {
        json!({
            "offer": self.id,
            "files": self.entries.iter().map(|e| json!({"name": e.name, "size": e.size})).collect::<Vec<_>>(),
        })
    }

    /// Part of one offered file, after checking it is still the file that was offered.
    pub fn read(&self, index: usize, offset: u64, count: u64) -> Result<Vec<u8>, &'static str> {
        let entry = self.entries.get(index).ok_or("No such file")?;
        if count > CHUNK || offset.checked_add(count).map_or(true, |end| end > entry.size) {
            return Err("Outside the file");
        }
        let mut file = File::open(&entry.path).map_err(|_| "The file cannot be read")?;
        let meta = file.metadata().map_err(|_| "The file cannot be read")?;
        if meta.len() != entry.size || meta.modified().ok() != entry.modified {
            return Err("The file changed after it was copied");
        }
        file.seek(SeekFrom::Start(offset)).map_err(|_| "The file cannot be read")?;
        let mut out = vec![0; count as usize];
        file.read_exact(&mut out).map_err(|_| "The file cannot be read")?;
        Ok(out)
    }
}

/// The current offer of each Mac session (by workspace session id).
fn offers() -> &'static Mutex<HashMap<String, Offer>> {
    static OFFERS: OnceLock<Mutex<HashMap<String, Offer>>> = OnceLock::new();
    OFFERS.get_or_init(Default::default)
}

/// Returns true when a Windows DWORD clipboard policy format (such as
/// `CanIncludeInClipboardHistory` or `CanUploadToCloudClipboard`) disallows
/// sharing: `0` explicitly forbids sharing, non-zero (e.g. `1`) allows it, and
/// unreadable/truncated payloads fail closed.
pub(crate) fn dword_flag_blocks(bytes: Option<&[u8]>) -> bool {
    match bytes {
        Some(b) if b.len() >= 4 => u32::from_le_bytes([b[0], b[1], b[2], b[3]]) == 0,
        _ => true,
    }
}

// Both platforms check the revision again after reading. A replacement during
// the native read must never inherit permission from the previous owner.
#[cfg(windows)]
pub fn shareable_revision() -> Option<i64> {
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, GetClipboardSequenceNumber, IsClipboardFormatAvailable,
        OpenClipboard, RegisterClipboardFormatW,
    };
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

    fn register_all(names: &[&str]) -> Vec<u32> {
        names
            .iter()
            .map(|name| {
                let wide: Vec<_> = name.encode_utf16().chain(Some(0)).collect();
                unsafe { RegisterClipboardFormatW(wide.as_ptr()) }
            })
            .collect()
    }

    static PRESENCE_MARKERS: OnceLock<Vec<u32>> = OnceLock::new();
    let presence = PRESENCE_MARKERS.get_or_init(|| {
        register_all(&[
            "ExcludeClipboardContentFromMonitorProcessing",
            "Clipboard Viewer Ignore",
            "CalabiRdpCopyOwnedV1",
        ])
    });
    static DWORD_FLAG_MARKERS: OnceLock<Vec<u32>> = OnceLock::new();
    let dword_flags = DWORD_FLAG_MARKERS.get_or_init(|| {
        register_all(&[
            "CanIncludeInClipboardHistory",
            "CanUploadToCloudClipboard",
        ])
    });

    unsafe {
        let seq = GetClipboardSequenceNumber();
        if seq == 0
            || presence.iter().any(|&id| id == 0 || IsClipboardFormatAvailable(id) != 0)
            || dword_flags.iter().any(|&id| id == 0)
        {
            return None;
        }
        let active_flags: Vec<u32> = dword_flags
            .iter()
            .copied()
            .filter(|&id| IsClipboardFormatAvailable(id) != 0)
            .collect();
        if !active_flags.is_empty() {
            let mut opened = false;
            for _ in 0..5 {
                if OpenClipboard(std::ptr::null_mut()) != 0 {
                    opened = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            if !opened {
                return None;
            }
            let mut blocked = false;
            for id in active_flags {
                let handle = GetClipboardData(id);
                if handle.is_null() {
                    blocked = true;
                    break;
                }
                let sz = GlobalSize(handle as _);
                if sz < 4 {
                    blocked = true;
                    break;
                }
                let ptr = GlobalLock(handle as _);
                if ptr.is_null() {
                    blocked = true;
                    break;
                }
                let raw = std::slice::from_raw_parts(ptr as *const u8, 4);
                let flag_blocked = dword_flag_blocks(Some(raw));
                GlobalUnlock(handle as _);
                if flag_blocked {
                    blocked = true;
                    break;
                }
            }
            CloseClipboard();
            if blocked {
                return None;
            }
        }
        (seq == GetClipboardSequenceNumber()).then_some(i64::from(seq))
    }
}

#[cfg(target_os = "macos")]
pub fn shareable_revision() -> Option<i64> {
    extern "C" { fn calabi_macos_shareable_revision() -> i64; }
    let rev = unsafe { calabi_macos_shareable_revision() };
    (rev >= 0).then_some(rev)
}

#[cfg(all(not(windows), not(target_os = "macos")))]
pub fn shareable_revision() -> Option<i64> {
    None
}

pub fn revision_matches(before: Option<i64>, after: Option<i64>) -> bool {
    before.is_some() && before == after
}

/// What the page sends the Mac now: {"offer","files"} for files on the clipboard, {"none":true}
/// when there are none, {"error":code} when they cannot be offered.
pub fn offer_clipboard(session: &str) -> Value {
    let revision = shareable_revision();
    let paths = if revision.is_some() { copied_files() } else { Vec::new() };
    if !revision_matches(revision, shareable_revision()) {
        forget(session);
        return json!({"none":true});
    }
    let mut offers = offers().lock().unwrap();
    match offer_for(&paths) {
        Ok(Some(mut offer)) => {
            offer.revision = revision;
            let listing = offer.listing();
            offers.insert(session.to_string(), offer);
            listing
        }
        Ok(None) => {
            offers.remove(session);
            json!({"none": true})
        }
        Err(refused) => {
            offers.remove(session);
            json!({"error": refused.code()})
        }
    }
}

/// Part of a file of the session's current offer, base64-coded for the page.
pub fn read(session: &str, offer: &str, index: usize, offset: u64, count: u64) -> Result<Value, String> {
    let current = offers().lock().unwrap().get(session).cloned();
    let current = current.filter(|o| o.id == offer).ok_or("The offer is no longer current")?;
    if current.revision.is_some() && current.revision != shareable_revision() {
        return Err("The clipboard changed".into());
    }
    let bytes = current.read(index, offset, count)?;
    Ok(json!(base64(&bytes)))
}

/// A session that closes drops its offer.
pub fn forget(session: &str) {
    offers().lock().unwrap().remove(session);
}

// Files copied on the Mac, pasted here: the file agent keeps the list
// and calabi-paste reads it; the page moves the bytes. The shell only checks the shape and
// remembers each session's last offer, so closing the session withdraws it.

/// One file the Mac offers: its name there and its size.
#[derive(serde::Deserialize, serde::Serialize)]
pub struct PasteFile {
    pub name: String,
    pub size: u64,
}

/// The most base64 one piece of a file takes (64 KiB).
pub const PASTE_DATA_LIMIT: usize = (64 << 10) / 3 * 4 + 4;

pub fn paste_offer_ok(offer: &str, files: &[PasteFile]) -> bool {
    !offer.is_empty() && offer.len() <= 64 && offer.bytes().all(|b| b.is_ascii_alphanumeric())
        && (1..=32).contains(&files.len())
        && files.iter().all(|f| !f.name.is_empty() && f.name.len() <= 1024)
        && files.iter().map(|f| f.size).try_fold(0u64, |sum, size| sum.checked_add(size).filter(|s| *s <= 100 << 20)).is_some()
}

fn pastes() -> &'static Mutex<HashMap<String, String>> {
    static PASTES: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    PASTES.get_or_init(Default::default)
}

pub fn note_paste(session: &str, offer: &str) {
    pastes().lock().unwrap().insert(session.to_owned(), offer.to_owned());
}

/// The offer a closing session handed the file agent, to withdraw.
pub fn take_paste(session: &str) -> Option<String> {
    pastes().lock().unwrap().remove(session)
}

fn base64(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        out.push(A[(n >> 18) as usize & 63] as char);
        out.push(A[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 { A[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if c.len() > 2 { A[n as usize & 63] as char } else { '=' });
    }
    out
}

/// The paths of the files copied in Explorer (CF_HDROP), if any.
#[cfg(windows)]
fn copied_files() -> Vec<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard};
    use windows_sys::Win32::UI::Shell::DragQueryFileW;
    const CF_HDROP: u32 = 15;
    unsafe {
        if IsClipboardFormatAvailable(CF_HDROP) == 0 {
            return Vec::new();
        }
        // Another program may hold the clipboard for a moment.
        let mut open = false;
        for _ in 0..10 {
            if OpenClipboard(std::ptr::null_mut()) != 0 {
                open = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        if !open {
            return Vec::new();
        }
        let mut paths = Vec::new();
        let drop = GetClipboardData(CF_HDROP);
        if !drop.is_null() {
            let count = DragQueryFileW(drop as _, u32::MAX, std::ptr::null_mut(), 0);
            // One more than allowed is enough to refuse the lot.
            for i in 0..count.min(MAX_FILES as u32 + 1) {
                let len = DragQueryFileW(drop as _, i, std::ptr::null_mut(), 0);
                let mut buf = vec![0u16; len as usize + 1];
                if DragQueryFileW(drop as _, i, buf.as_mut_ptr(), len + 1) == len {
                    buf.truncate(len as usize);
                    paths.push(PathBuf::from(std::ffi::OsString::from_wide(&buf)));
                }
            }
        }
        CloseClipboard();
        paths
    }
}

/// The paths of the files copied in Finder (NSPasteboard file URLs), if any.
/// Skips pasteboards marked with our own remote-file offer so remote copies are not bounced back.
#[cfg(target_os = "macos")]
fn copied_files() -> Vec<PathBuf> {
    use std::ffi::{c_char, c_void, CStr, OsStr};
    use std::os::unix::ffi::OsStrExt;

    extern "C" {
        fn calabi_macos_clipboard_files(
            limit: usize,
            ctx: *mut c_void,
            cb: extern "C" fn(*mut c_void, *const c_char),
        );
    }

    extern "C" fn push_path(ctx: *mut c_void, path: *const c_char) {
        if ctx.is_null() || path.is_null() {
            return;
        }
        let paths = unsafe { &mut *(ctx as *mut Vec<PathBuf>) };
        let bytes = unsafe { CStr::from_ptr(path).to_bytes() };
        if !bytes.is_empty() {
            paths.push(PathBuf::from(OsStr::from_bytes(bytes)));
        }
    }

    let mut paths = Vec::new();
    // One more than allowed is enough to refuse the lot.
    unsafe {
        calabi_macos_clipboard_files(MAX_FILES + 1, (&mut paths as *mut Vec<PathBuf>) as *mut c_void, push_path);
    }
    paths
}

#[cfg(all(not(windows), not(target_os = "macos")))]
fn copied_files() -> Vec<PathBuf> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn a_mac_offer_keeps_to_the_rules() {
        let f = |name: &str, size: u64| PasteFile { name: name.into(), size };
        assert!(paste_offer_ok("ab12", &[f("a.txt", 1)]));
        assert!(paste_offer_ok("ab12", &[f("b", 100 << 20)]));
        assert!(!paste_offer_ok("ab12", &[f("b", 100 << 20), f("a", 1)]), "over 100 MiB");
        assert!(!paste_offer_ok("ab12", &[f("a", u64::MAX), f("b", 2)]), "sizes that overflow");
        assert!(!paste_offer_ok("ab12", &[]), "no files");
        assert!(!paste_offer_ok("ab12", &(0..33).map(|i| f(&i.to_string(), 1)).collect::<Vec<_>>()), "33 files");
        assert!(paste_offer_ok("ab12", &(0..32).map(|i| f(&i.to_string(), 1)).collect::<Vec<_>>()));
        assert!(!paste_offer_ok("ab12", &[f("", 1)]), "an empty name");
        assert!(!paste_offer_ok("", &[f("a", 1)]) && !paste_offer_ok("a/b", &[f("a", 1)]) && !paste_offer_ok(&"a".repeat(65), &[f("a", 1)]), "offer ids");
    }

    #[test]
    fn a_piece_of_a_file_fits_the_agent_action() {
        let data = base64(&vec![0xffu8; 64 << 10]);
        assert!(data.len() <= PASTE_DATA_LIMIT);
        let action = serde_json::json!({"action":"mac_paste","mac_paste":{"op":"data","offer":"a".repeat(64),"index":31,"offset":u64::MAX,"status":0,"data":data}});
        crate::files::encode_file_action(&action).unwrap();
    }

    #[test]
    fn a_closing_session_hands_back_its_offer_once() {
        note_paste("s-close", "o1");
        note_paste("s-close", "o2");
        assert_eq!(take_paste("s-close").as_deref(), Some("o2"));
        assert_eq!(take_paste("s-close"), None);
    }

    fn file(dir: &std::path::Path, name: &str, data: &[u8]) -> PathBuf {
        let path = dir.join(name);
        File::create(&path).unwrap().write_all(data).unwrap();
        path
    }

    #[test]
    fn offers_follow_the_rules() {
        let dir = tempfile::tempdir().unwrap();
        let a = file(dir.path(), "a.txt", b"hello");
        let b = file(dir.path(), "文件.bin", &[7; 70_000]);
        assert_eq!(offer_for(&[]), Ok(None));
        let offer = offer_for(&[a.clone(), b.clone()]).unwrap().unwrap();
        assert_eq!(
            offer.listing()["files"],
            json!([{"name": "a.txt", "size": 5}, {"name": "文件.bin", "size": 70_000}])
        );
        assert_eq!(offer_for(&[a.clone(), b.clone()]).unwrap().unwrap().id, offer.id, "the same files give the same id");
        assert_eq!(offer_for(&[dir.path().to_path_buf()]), Err(Refused::Folder));
        assert_eq!(offer_for(&vec![a.clone(); MAX_FILES + 1]), Err(Refused::TooMany));
        assert!(offer_for(&vec![a.clone(); MAX_FILES]).is_ok());
        assert_eq!(offer_for(&[dir.path().join("missing")]), Err(Refused::Unreadable));
        let big = dir.path().join("big");
        File::create(&big).unwrap().set_len(MAX_TOTAL + 1).unwrap();
        assert_eq!(offer_for(&[big.clone()]), Err(Refused::TooLarge));
        File::create(&big).unwrap().set_len(MAX_TOTAL).unwrap();
        assert!(offer_for(&[big]).is_ok(), "exactly 100 MiB is fine");
    }

    #[test]
    fn reads_only_what_was_offered() {
        let dir = tempfile::tempdir().unwrap();
        let data: Vec<u8> = (0..150_000u32).map(|i| (i % 251) as u8).collect();
        let a = file(dir.path(), "a.bin", &data);
        let offer = offer_for(&[a.clone()]).unwrap().unwrap();
        assert_eq!(offer.read(0, 65_536, 65_536).unwrap(), data[65_536..131_072]);
        assert_eq!(offer.read(0, 131_072, 18_928).unwrap(), data[131_072..]);
        assert!(offer.read(0, 0, CHUNK + 1).is_err(), "at most one chunk");
        assert!(offer.read(0, 140_000, 20_000).is_err(), "not past the end");
        assert!(offer.read(1, 0, 1).is_err(), "no such file");
        // The file changed after it was copied: refused rather than sending something else.
        std::thread::sleep(std::time::Duration::from_millis(20));
        file(dir.path(), "a.bin", &data[..1000]);
        assert!(offer.read(0, 0, 10).is_err());
    }

    #[test]
    fn a_session_reads_only_its_current_offer() {
        let dir = tempfile::tempdir().unwrap();
        let a = file(dir.path(), "a.txt", b"hello");
        let offer = offer_for(&[a]).unwrap().unwrap();
        offers().lock().unwrap().insert("s1".into(), offer.clone());
        assert_eq!(read("s1", &offer.id, 0, 1, 3).unwrap(), json!("ZWxs"));
        assert!(read("s1", "0000000000000000", 0, 0, 1).is_err(), "an old offer");
        assert!(read("s2", &offer.id, 0, 0, 1).is_err(), "another session's offer");
        forget("s1");
        assert!(read("s1", &offer.id, 0, 0, 1).is_err(), "a closed session");
    }

    #[test]
    fn sensitive_or_changed_clipboards_are_not_shareable() {
        assert!(!revision_matches(None, None));
        assert!(!revision_matches(Some(1), None));
        assert!(!revision_matches(None, Some(2)));
        assert!(!revision_matches(Some(1), Some(2)));
        assert!(revision_matches(Some(2), Some(2)));
        // DWORD policy markers (CanIncludeInClipboardHistory / CanUploadToCloudClipboard):
        // 1 allows sharing, 0 blocks sharing, unreadable/truncated fails closed.
        assert!(!dword_flag_blocks(Some(&1u32.to_le_bytes())));
        assert!(dword_flag_blocks(Some(&0u32.to_le_bytes())));
        assert!(dword_flag_blocks(Some(&[1, 0])));
        assert!(dword_flag_blocks(None));
    }

    #[test]
    fn base64_matches_the_standard() {
        for (input, want) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foob", "Zm9vYg==")] {
            assert_eq!(base64(input.as_bytes()), want);
        }
    }
}
