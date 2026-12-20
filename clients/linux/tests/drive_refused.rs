use std::process::Command;

/// Drive is a Windows client mode for now: the Linux binary refuses it before
/// it builds any backend (on Wayland that would open the Remote Desktop
/// dialog first), asks nothing and sends nothing. Exit 2 is the bad-arguments
/// status the shared parser uses for a mode the client does not accept.
#[test]
fn the_linux_binary_refuses_drive_before_any_backend_is_built() {
    let out = Command::new(env!("CARGO_BIN_EXE_freefall-linux"))
        .args(["--mode", "drive", "--text", "hi"])
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("drive mode is not available in the Linux client yet"),
        "{stderr}"
    );
    assert!(out.stdout.is_empty(), "{}", String::from_utf8_lossy(&out.stdout));
}
