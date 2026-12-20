//! The real Windows backends. Compiled on Windows only; every decision they
//! make lives in the OS-neutral modules next to this one, tested on any OS.

pub mod audio;
pub mod audio_out;
pub mod ax;
pub mod capture;
pub mod input;
pub mod jpeg;
pub mod monitor;
pub mod open;
pub mod probe;

use freefall_client_core::backend::Backends;
use freefall_client_core::privacy::TargetBinding;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};

use crate::winlist;

/// Per-monitor DPI awareness (v2): every monitor, window and UIA coordinate
/// is a physical pixel, never virtualized. Process-wide, so it must run
/// before the first window is created: the desktop app calls it first thing
/// in `ui::run`, the CLI in [`init`], and a second call is harmless (it
/// fails once the process has an awareness set, for example by a manifest).
pub fn dpi_aware() {
    // SAFETY: a process-wide setting with no pointer arguments.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

/// Once per process, on the thread that runs the session: per-monitor DPI
/// awareness (every coordinate is a physical pixel) and a COM apartment.
pub fn init() -> Result<(), String> {
    dpi_aware();
    // SAFETY: COM for this thread only; paired with CoUninitialize on the
    // CLI's own microphone thread and left for the process's lifetime here.
    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        if hr.is_err() {
            return Err(format!("COM: {}", windows::core::Error::from(hr)));
        }
    }
    Ok(())
}

/// The app instance for `--private NAME`: the process of the topmost visible
/// window whose executable is NAME.exe (a Store app's through its frame).
/// When none matches, the error lists the windows that were considered.
pub fn find_target(name: &str) -> Result<TargetBinding, String> {
    winlist::find_target_in(
        &probe::raw_windows(),
        name,
        &probe::memo_start_time(),
        &probe::image_path,
        &probe::title,
    )
}

/// Capture, UI Automation, input and the process probe. `target` is the
/// bound instance in Private mode; None for full screen.
pub fn backends(target: Option<TargetBinding>, background: bool) -> Result<Backends, String> {
    Ok(Backends {
        capture: Box::new(capture::WinCapture::new(target)?),
        ax: Box::new(ax::WinAx::new(background)?),
        input: Box::new(input::WinInput::default()),
        probe: Box::new(probe::WinProbe),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::HiDpi::{AreDpiAwarenessContextsEqual, GetThreadDpiAwarenessContext};

    #[test]
    fn dpi_aware_sets_per_monitor_v2_before_any_window() {
        // Process-wide; harmless in the test process (no window is created
        // here). If another test already set an awareness this call fails
        // harmlessly and the assertion says whether it was v2.
        dpi_aware();
        // SAFETY: queries the calling thread's awareness context only.
        unsafe {
            let current = GetThreadDpiAwarenessContext();
            assert!(
                AreDpiAwarenessContextsEqual(current, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).as_bool(),
                "the process is not per-monitor DPI aware (v2)"
            );
        }
    }
}
