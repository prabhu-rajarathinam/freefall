//! Launch at login: one value under
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, for this user only.

use std::path::Path;

pub const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
pub const VALUE_NAME: &str = "Freefall";
/// Started at login: only the tray icon, no window.
pub const TRAY_FLAG: &str = "--tray";

/// The command the Run value holds: the app, quoted, started to the tray.
pub fn command(exe: &Path) -> String {
    format!("\"{}\" {TRAY_FLAG}", exe.display())
}

#[cfg(windows)]
pub fn set(enabled: bool, exe: &Path) -> Result<(), String> {
    use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_SZ, RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW,
    };
    use windows::core::PCWSTR;

    let wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(Some(0)).collect() };
    let key_name = wide(RUN_KEY);
    let value_name = wide(VALUE_NAME);
    let mut key = HKEY::default();
    // SAFETY: NUL-terminated names that outlive the calls; the key is closed below.
    unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(key_name.as_ptr()),
            None,
            KEY_SET_VALUE,
            &mut key,
        )
        .ok()
        .map_err(|e| format!("cannot open the Run key: {}", e.message()))?;
        let result = if enabled {
            let data = wide(&command(exe));
            let bytes = std::slice::from_raw_parts(data.as_ptr() as *const u8, data.len() * 2);
            RegSetValueExW(key, PCWSTR(value_name.as_ptr()), None, REG_SZ, Some(bytes))
                .ok()
                .map_err(|e| format!("cannot set launch at login: {}", e.message()))
        } else {
            let r = RegDeleteValueW(key, PCWSTR(value_name.as_ptr()));
            if r == ERROR_FILE_NOT_FOUND {
                Ok(())
            } else {
                r.ok()
                    .map_err(|e| format!("cannot turn launch at login off: {}", e.message()))
            }
        };
        let _ = RegCloseKey(key);
        result
    }
}

#[cfg(not(windows))]
pub fn set(_enabled: bool, _exe: &Path) -> Result<(), String> {
    Err("launch at login is a Windows setting".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_run_value_quotes_the_app_and_starts_to_the_tray() {
        let exe = Path::new(r"C:\Program Files\Freefall\bin\freefall-windows-app.exe");
        assert_eq!(
            command(exe),
            r#""C:\Program Files\Freefall\bin\freefall-windows-app.exe" --tray"#
        );
    }
}
