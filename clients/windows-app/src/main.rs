// A windowed app: no console window in release builds (debug builds keep one
// for their output).
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

fn main() {
    std::process::exit(freefall_windows_app::main());
}
