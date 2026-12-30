//! Windows' search box keeps the scale it started with: after the remote screen's scale changes
//! it opens at the old size (usually tiny) until its process starts again. Ending it is safe,
//! Windows starts it again the next time it is opened.

use std::os::windows::process::CommandExt;
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Threading::GetCurrentProcessId;

/// Windows 10 / Server, older Windows 10, Windows 11.
const SEARCH_PROCESSES: [&str; 3] = ["SearchApp.exe", "SearchUI.exe", "SearchHost.exe"];

fn taskkill_args(session: u32) -> Vec<String> {
    let mut args = vec!["/F".to_owned(), "/FI".to_owned(), format!("SESSION eq {session}")];
    for name in SEARCH_PROCESSES {
        args.extend(["/IM".to_owned(), name.to_owned()]);
    }
    args
}

/// Ends the search box of this agent's own session, without waiting.
pub fn restart_search() {
    let mut session = 0;
    if unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) }.is_err() {
        return;
    }
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_owned());
    let spawned = std::process::Command::new(format!(r"{root}\System32\taskkill.exe"))
        .args(taskkill_args(session))
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    if let Err(e) = spawned {
        eprintln!("search restart failed: {e}");
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_the_search_processes_of_one_session_are_named() {
        assert_eq!(
            super::taskkill_args(3).join(" "),
            "/F /FI SESSION eq 3 /IM SearchApp.exe /IM SearchUI.exe /IM SearchHost.exe"
        );
    }
}
