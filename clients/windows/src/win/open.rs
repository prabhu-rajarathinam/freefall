//! Opening apps, folders and web addresses for `open "..."` lines outside
//! Dry-run, the Windows counterpart of the Mac app's `open`.
//!
//! Goes through the shell (`ShellExecuteW`): a web address or `mailto:` opens
//! in the default browser or mail app, an existing file or folder opens with
//! its default program, and an app name resolves through the shell and the
//! App Paths registry (`Chrome`, then `Chrome.exe` when there is no match).
//! Background asks for `SW_SHOWNOACTIVATE`; Drive brings the window forward.
//! The caller (core `Client::open`) already refused other apps in Private
//! mode and never calls this in Dry-run.

use std::path::Path;

use freefall_client_core::protocol::Mode;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{SW_SHOWNOACTIVATE, SW_SHOWNORMAL};
use windows::core::PCWSTR;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Whether `target` is a URL or `mailto:` address rather than an app name.
pub fn is_url(target: &str) -> bool {
    let lower = target.trim().to_ascii_lowercase();
    ["http://", "https://", "mailto:"].iter().any(|p| lower.starts_with(p))
}

/// The names to try with the shell, in order: the target itself, then
/// `<target>.exe` for a bare app name (App Paths are registered by `.exe`).
pub fn candidates(target: &str) -> Vec<String> {
    let t = target.trim();
    let mut names = vec![t.to_string()];
    let bare = !t.is_empty() && !is_url(t) && !Path::new(t).exists() && !t.contains(['\\', '/']) && !t.contains('.');
    if bare {
        names.push(format!("{t}.exe"));
    }
    names
}

fn shell(file: &str, mode: Mode) -> Result<(), String> {
    let file_w = wide(file);
    let verb_w = wide("open");
    let show = if mode == Mode::Background {
        SW_SHOWNOACTIVATE
    } else {
        SW_SHOWNORMAL
    };
    // SAFETY: both strings are NUL-terminated and outlive the call; the
    // remaining arguments are optional and None.
    let ret = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb_w.as_ptr()),
            PCWSTR(file_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            show,
        )
    };
    // The shell returns a value greater than 32 on success.
    if ret.0 as isize > 32 {
        Ok(())
    } else {
        Err(format!("cannot open {file:?} (shell error {})", ret.0 as isize))
    }
}

/// Open `target` (app name, existing file or folder, web or mail address).
pub fn open(target: &str, mode: Mode) -> Result<String, String> {
    let target = target.trim();
    if target.is_empty() {
        return Err("open needs an app name, folder or web address".into());
    }
    let mut last = String::new();
    for name in candidates(target) {
        match shell(&name, mode) {
            Ok(()) => return Ok("shell-open".into()),
            Err(e) => last = e,
        }
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_and_bare_app_names_are_classified() {
        assert!(is_url("https://example.com") && is_url("MAILTO:someone") && is_url("http://x"));
        assert!(!is_url("Chrome") && !is_url("notepad.exe"));
        assert_eq!(candidates("Chrome"), ["Chrome", "Chrome.exe"]);
        assert_eq!(candidates("chrome.exe"), ["chrome.exe"]);
        assert_eq!(candidates("https://example.com"), ["https://example.com"]);
        assert_eq!(candidates("C:\\Windows"), ["C:\\Windows"]);
        assert_eq!(candidates("  "), [""]);
    }
}
