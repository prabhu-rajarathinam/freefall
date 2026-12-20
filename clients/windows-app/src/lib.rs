//! Freefall desktop app for Windows.
//!
//! A notification-area icon with a menu, a small task window, a settings
//! window, a hold-to-talk hotkey, and the brain started in the background.
//! Tasks run through the same client stack as `freefall-windows` (the
//! runner, the consent gate, the session and the Windows backends).
//!
//! Everything that decides something is OS-neutral and tested on any OS:
//! [`mode`] (which modes, the Drive rule), [`hotkey`], [`settings`] (and key
//! redaction), [`setup`] (the one-time setup), [`credentials`], [`login`],
//! [`status`], [`voice`], [`speech`],
//! [`stt`] (the local speech-model picker), [`icon`], [`brain`], [`session`],
//! the HUD state machine of [`hud`] and the Guide ink model of [`overlay`].
//! The `ui` module is the Win32 window and is compiled on Windows only, as are
//! the overlay window behind [`overlay::Overlay`] and the HUD window behind
//! [`hud::Hud`].

pub mod brain;
pub mod confirm;
pub mod credentials;
pub mod hotkey;
pub mod hud;
pub mod icon;
pub mod live;
pub mod login;
pub mod mode;
pub mod overlay;
pub mod session;
pub mod settings;
pub mod setup;
pub mod speech;
pub mod status;
pub mod stt;
pub mod voice;

#[cfg(windows)]
mod ui;

/// Run the app. `--tray`: start with the icon only (launch at login);
/// `--fake`: run tasks on the fake backends (no screen is captured and no
/// input is touched; push to talk still records the microphone).
pub fn main() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut options = Options::default();
    for a in &args {
        match a.as_str() {
            login::TRAY_FLAG => options.tray_only = true,
            "--fake" => options.fake = true,
            other => {
                eprintln!("unknown argument {other}\nusage: freefall-windows-app [--tray] [--fake]");
                return 2;
            }
        }
    }
    run(options)
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    pub tray_only: bool,
    pub fake: bool,
}

#[cfg(windows)]
fn run(options: Options) -> i32 {
    match ui::run(options) {
        Ok(()) => 0,
        Err(e) => {
            ui::fatal(&e);
            1
        }
    }
}

#[cfg(not(windows))]
fn run(_: Options) -> i32 {
    eprintln!("freefall-windows-app is a Windows app; use freefall-linux or the macOS app here");
    2
}
