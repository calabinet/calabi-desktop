//! The sign-in window for remote login to a Mac.
//!
//! It is the same native window the Windows remote login uses (the RDP helper, started in its
//! `--mac-login` mode: account and password only), not a page. The helper talks to this shell over
//! its private pipes, the way its SSH mode does: it says `ssh-ready`, the shell answers `ssh-show`,
//! each submission comes as one `ssh-connect` line (hex-coded), and the shell answers `ok` (the
//! window closes), `auth` (wrong password: it shows the error and asks again) or `failed`.
//!
//! What the person types goes to the session window of the same shell, which sends it on to the
//! local daemon over loopback. Nothing here stores or logs it.

use std::{
    process::Stdio,
    sync::{Arc, OnceLock},
    time::Duration,
};

use tauri::AppHandle;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::{mpsc, oneshot, Mutex},
};
use zeroize::Zeroizing;

pub enum Event {
    /// `audio`: the "play remote sound on this device" box was ticked;
    /// `files`: the "allow copying files" box was.
    Creds {
        account: String,
        password: Zeroizing<String>,
        audio: bool,
        files: bool,
        login_display: Option<crate::remote_workspace::LoginDisplay>,
    },
    Closed,
}

/// The last submission, kept until the login is answered: a remembered password is saved when it
/// worked, and a saved one that was refused is forgotten.
struct Pending {
    name: String,
    password: Zeroizing<String>,
    remember: bool,
    saved: bool,
}

struct Active {
    /// The window signs in to a Windows computer.
    windows: bool,
    /// A window taken over from remote login, for the computer at this address, whose session has
    /// not asked for it yet.
    handed: Option<String>,
    /// Told the account once a handed-over window's sign-in worked.
    signed_in: Option<oneshot::Sender<String>>,
    pending: Arc<Mutex<Option<Pending>>>,
    /// The account of the last submission of a handed-over window.
    account: Arc<Mutex<String>>,
    input: Arc<Mutex<ChildStdin>>,
    events: Arc<Mutex<mpsc::Receiver<Event>>>,
    child: Child,
}

fn active() -> &'static Mutex<Option<Active>> {
    static ACTIVE: OnceLock<Mutex<Option<Active>>> = OnceLock::new();
    ACTIVE.get_or_init(|| Mutex::new(None))
}

fn unhex(text: &str) -> Option<Zeroizing<String>> {
    if text == "-" {
        return Some(Zeroizing::new(String::new()));
    }
    if text.len() % 2 != 0 || text.len() > 8192 {
        return None;
    }
    let bytes: Option<Vec<u8>> = (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect();
    String::from_utf8(bytes?).ok().map(Zeroizing::new)
}

struct Submission {
    account: String,
    port: u16,
    remember: bool,
    saved: bool,
    password: Zeroizing<String>,
    audio: bool,
    files: bool,
}

/// `ssh-connect <hex account> <port> <remember> <saved> <hex password> [audio=1] [files=1]`; the Mac
/// window adds its options after the password, in any order (an older window adds none: neither).
fn parse(line: &str) -> Option<Submission> {
    let mut fields = line.trim_end().split(' ');
    if fields.next()? != "ssh-connect" {
        return None;
    }
    let account = unhex(fields.next()?)?.to_string();
    let port = fields.next()?.parse().ok()?;
    let remember = fields.next()? == "1";
    let saved = fields.next()? == "1";
    let password = unhex(fields.next()?)?;
    let options: Vec<&str> = fields.collect();
    let audio = options.contains(&"audio=1");
    let files = options.contains(&"files=1");
    Some(Submission { account, port, remember, saved, password, audio, files })
}

/// The key the window files a Mac's remembered password under: 64 characters, one per Mac address.
fn key_for(peer: &str) -> String {
    let hex: String = peer.bytes().map(|b| format!("{b:02x}")).collect();
    format!("{hex:0>64}")
}

/// `ssh-clear <hex account> <port>`: forget the remembered password.
fn parse_clear(line: &str) -> Option<(String, u16)> {
    let (account, port) = line.strip_prefix("ssh-clear ")?.trim_end().split_once(' ')?;
    Some((unhex(account)?.to_string(), port.parse().ok()?))
}

fn credential(key: &str, port: u16, account: &str) -> String {
    format!("Calabi/Mac/{key}/{port}/{account}")
}

/// Starts the window (closing an earlier one) and waits for the first submission. For a Windows
/// computer the password may be left empty: it is then typed at the remote lock screen.
pub async fn open(app: &AppHandle, peer: &str, name: &str, account: &str, windows: bool) -> Result<Event, String> {
    let helper = crate::files::rdp_helper()?;
    let mut slot = active().lock().await;
    // The person already filled the window in: it is remote login's, set to the high frame rate way.
    if let Some(taken) = slot.as_mut().filter(|a| a.handed.as_deref() == Some(peer)) {
        taken.handed = None;
        let events = taken.events.clone();
        drop(slot);
        return next_from(events).await;
    }
    *slot = None; // an earlier window goes away (kill_on_drop)
    let mut command = Command::new(helper);
    command
        .arg("--mac-login")
        .env("CALABI_P0_PEER", peer)
        .env("CALABI_RDP_NAME", name)
        .env("CALABI_RDP_ACCOUNT_HINT", account)
        .env("CALABI_RDP_CREDENTIAL_KEY", key_for(peer))
        .env("CALABI_SSH_PARENT_PID", std::process::id().to_string())
        .env("CALABI_UI_LOCALE", crate::tray_locale::code(app))
        .env("CALABI_LOGIN_TARGET", if windows { "windows" } else { "mac" })
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    // The Mac window cannot look in the keychain itself (the Windows one does): tell it that the
    // password box may be left empty. 17403 is the port its hidden port field submits.
    #[cfg(target_os = "macos")]
    if matches!(crate::ssh_auth::read_credential(&credential(&key_for(peer), 17403, account)), Ok(Some(_))) {
        command.env("CALABI_LOGIN_SAVED", "1");
    }
    if let Some(path) = crate::tray_locale::native_locale_path(app) {
        command.env("CALABI_UI_LOCALE_FILE", path);
    }
    let mut child = command.spawn().map_err(|_| "macLoginUnavailable".to_string())?;
    let pid = child.id().ok_or("macLoginUnavailable")?;
    #[cfg(not(windows))]
    let _ = pid;
    let mut input = child.stdin.take().ok_or("macLoginUnavailable")?;
    let mut output = BufReader::new(child.stdout.take().ok_or("macLoginUnavailable")?);
    let mut ready = String::new();
    let got = tokio::time::timeout(Duration::from_secs(10), (&mut output).take(64).read_line(&mut ready)).await;
    if !matches!(got, Ok(Ok(n)) if n > 0) || !ready.starts_with("ssh-ready ") {
        return Err("macLoginUnavailable".into());
    }
    #[cfg(windows)]
    unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(pid);
    }
    input.write_all(b"ssh-show\n").await.map_err(|_| "macLoginUnavailable")?;

    let events = serve(&mut slot, child, input, output, None, key_for(peer), windows, false);
    drop(slot);
    next_from(events).await
}

/// Takes over remote login's window after the person chose the high frame rate way in it.
/// It speaks the same lines as this module's own window, and
/// keeps the password itself, where it keeps the one for the RDP session. The receiver gets the
/// account once the sign-in has worked.
pub async fn adopt(
    peer: &str,
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    first: (String, Option<crate::remote_workspace::LoginDisplay>),
) -> oneshot::Receiver<String> {
    let mut slot = active().lock().await;
    *slot = None;
    serve(&mut slot, child, input, output, Some(first), key_for(peer), true, true);
    let (tx, rx) = oneshot::channel();
    if let Some(taken) = slot.as_mut() {
        taken.handed = Some(peer.to_string());
        taken.signed_in = Some(tx);
    }
    rx
}

/// Reads the window's lines from here on. `own_store`: the window keeps the password itself.
#[allow(clippy::too_many_arguments)]
fn serve(
    slot: &mut Option<Active>,
    child: Child,
    input: ChildStdin,
    mut output: BufReader<ChildStdout>,
    first: Option<(String, Option<crate::remote_workspace::LoginDisplay>)>,
    key: String,
    windows: bool,
    own_store: bool,
) -> Arc<Mutex<mpsc::Receiver<Event>>> {
    let (tx, rx) = mpsc::channel(4);
    let input = Arc::new(Mutex::new(input));
    let pending: Arc<Mutex<Option<Pending>>> = Arc::new(Mutex::new(None));
    let (reader_input, reader_pending) = (input.clone(), pending.clone());
    let account = Arc::new(Mutex::new(String::new()));
    let reader_account = account.clone();
    tokio::spawn(async move {
        let (mut already, mut last_display) = match first {
            Some((line, display)) => (Some(Zeroizing::new(line)), display),
            None => (None, None),
        };
        loop {
            let line = match already.take() {
                Some(line) => line,
                None => {
                    let mut line = Zeroizing::new(String::new());
                    let read = (&mut output).take(16 * 1024).read_line(&mut line).await;
                    if !matches!(read, Ok(n) if n > 0) {
                        let _ = tx.send(Event::Closed).await;
                        return;
                    }
                    line
                }
            };
            if let Some(rest) = line.trim_end().strip_prefix(crate::remote_workspace::LOGIN_DISPLAY_PREFIX) {
                last_display = crate::remote_workspace::LoginDisplay::parse(rest);
                continue;
            }
            if line.starts_with("ssh-clear ") {
                let answer: &[u8] = match parse_clear(&line) {
                    Some((account, port)) => match crate::ssh_auth::clear_credential(&credential(&key, port, &account)) {
                        Ok(()) => b"cleared\n",
                        Err(_) => b"clear-failed\n",
                    },
                    None => b"invalid\n",
                };
                // The window stays disabled until it hears back.
                let _ = reader_input.lock().await.write_all(answer).await;
                continue;
            }
            let Some(sub) = parse(&line) else { continue };
            let name = credential(&key, sub.port, &sub.account);
            let mut saved_used = sub.saved;
            let password = if sub.saved {
                // Empty password box with a remembered one: take it from the credential store.
                match crate::ssh_auth::read_credential(&name) {
                    Ok(Some(saved)) => saved,
                    // The macOS window reports every empty box this way.
                    Ok(None) if windows => {
                        saved_used = false;
                        sub.password
                    }
                    _ => {
                        let _ = reader_input.lock().await.write_all(b"read-failed\n").await;
                        continue;
                    }
                }
            } else {
                sub.password
            };
            if own_store {
                *reader_account.lock().await = sub.account.clone();
            } else {
                *reader_pending.lock().await = Some(Pending { name, password: password.clone(), remember: sub.remember, saved: saved_used });
            }
            if tx.send(Event::Creds {
                account: sub.account,
                password,
                audio: sub.audio,
                files: sub.files,
                login_display: last_display.take(),
            }).await.is_err() {
                return;
            }
        }
    });
    let events = Arc::new(Mutex::new(rx));
    *slot = Some(Active { windows, handed: None, signed_in: None, account, pending, input, events: events.clone(), child });
    events
}

async fn next_from(events: Arc<Mutex<mpsc::Receiver<Event>>>) -> Result<Event, String> {
    Ok(events.lock().await.recv().await.unwrap_or(Event::Closed))
}

/// Waits for the next submission (after an `auth` answer), or for the window to be closed.
pub async fn next() -> Result<Event, String> {
    let events = match active().lock().await.as_ref() {
        Some(a) => a.events.clone(),
        None => return Ok(Event::Closed),
    };
    next_from(events).await
}

/// Whether the window that is open signs in to a Windows computer.
pub async fn for_windows() -> bool {
    active().lock().await.as_ref().is_some_and(|a| a.windows)
}

/// Answers the last submission. `dismiss` closes the window and remembers nothing; `ok` closes the window (and keeps the password if the person asked
/// for that); `auth` after a remembered password was refused forgets it.
pub async fn reply(code: &str) -> Result<(), String> {
    if code == "dismiss" {
        close().await;
        return Ok(());
    }
    let line: &[u8] = match code {
        "ok" => b"ok\n",
        "auth" => b"auth\n",
        _ => b"failed\n",
    };
    let (input, pending) = match active().lock().await.as_ref() {
        Some(a) => (a.input.clone(), a.pending.clone()),
        None => return Ok(()),
    };
    let last = pending.lock().await.take();
    let _ = input.lock().await.write_all(line).await;
    if code == "ok" {
        if let Some(mut gone) = active().lock().await.take() {
            if let Some(tell) = gone.signed_in.take() {
                let _ = tell.send(gone.account.lock().await.clone());
            }
            let _ = tokio::time::timeout(Duration::from_secs(2), gone.child.wait()).await;
        }
    }
    if let Some(last) = last {
        if code == "ok" && last.remember && !last.saved && !last.password.is_empty() {
            let _ = crate::ssh_auth::save_credential(&last.name, &last.password);
        } else if code == "auth" && last.saved {
            let _ = crate::ssh_auth::clear_credential(&last.name);
        }
    }
    Ok(())
}

/// Closes the window if it is still there (the session window is going away).
pub async fn close() {
    active().lock().await.take();
}

/// Which way the person last chose in remote login's window, per computer (a device key).
fn modes_path(app: &AppHandle) -> Option<std::path::PathBuf> {
    use tauri::Manager;
    app.path().app_local_data_dir().ok().map(|dir| dir.join("remote-login-modes.json"))
}

fn read_modes(path: &std::path::Path) -> std::collections::BTreeMap<String, String> {
    std::fs::read(path).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
}

pub fn prefers_native(app: &AppHandle, device: &str) -> bool {
    modes_path(app).is_some_and(|path| read_modes(&path).get(device).is_some_and(|mode| mode == "native"))
}

pub fn remember_mode(app: &AppHandle, device: &str, native: bool) {
    let Some(path) = modes_path(app) else { return };
    let mut modes = read_modes(&path);
    let mode = if native { "native" } else { "rdp" };
    if modes.get(device).map(String::as_str) == Some(mode) {
        return;
    }
    modes.insert(device.to_string(), mode.to_string());
    if let (Some(dir), Ok(bytes)) = (path.parent(), serde_json::to_vec(&modes)) {
        let _ = std::fs::create_dir_all(dir).and_then(|()| std::fs::write(&path, bytes));
    }
}

#[cfg(test)]
mod tests {
    use super::{parse, parse_clear};

    #[test]
    fn a_clear_request_names_the_account_and_port() {
        assert_eq!(parse_clear("ssh-clear 6d65 17403\n"), Some(("me".to_string(), 17403)));
        assert_eq!(parse_clear("ssh-clear zz 17403"), None);
        assert_eq!(parse_clear("ssh-connect 6d65 22 1 0 7077"), None);
    }

    #[test]
    fn the_sound_option_rides_after_the_password() {
        // "me" / "pw" in hex.
        let old = parse("ssh-connect 6d65 22 1 0 7077\n").expect("an older window's line");
        assert_eq!((old.account.as_str(), old.password.as_str(), old.remember, old.audio), ("me", "pw", true, false));
        let ticked = parse("ssh-connect 6d65 22 0 0 7077 audio=1\n").expect("with sound");
        assert!(ticked.audio);
        assert_eq!(ticked.password.as_str(), "pw");
        assert!(!parse("ssh-connect 6d65 22 0 0 7077 audio=0").unwrap().audio);
        assert!(parse("display 1 2").is_none());
        // Copying files: the two options in either order, each on its own.
        assert!(!old.files, "an older window allows no files");
        let both = parse("ssh-connect 6d65 22 0 0 7077 audio=1 files=1").unwrap();
        assert!(both.audio && both.files);
        let both = parse("ssh-connect 6d65 22 0 0 7077 files=1 audio=1").unwrap();
        assert!(both.audio && both.files);
        let files = parse("ssh-connect 6d65 22 0 0 7077 files=1").unwrap();
        assert!(files.files && !files.audio);
        assert!(!ticked.files);
    }
}
