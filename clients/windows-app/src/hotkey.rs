//! The hold-to-talk hotkey: "Ctrl+Space" and the like, parsed into the
//! modifier flags and virtual-key code `RegisterHotKey` takes. Pure, so it is
//! tested on any OS.

pub const DEFAULT: &str = "Ctrl+Space";

/// `RegisterHotKey` modifier flags (MOD_*).
pub const MOD_ALT: u32 = 0x0001;
pub const MOD_CONTROL: u32 = 0x0002;
pub const MOD_SHIFT: u32 = 0x0004;
pub const MOD_WIN: u32 = 0x0008;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hotkey {
    /// MOD_* flags.
    pub modifiers: u32,
    /// The virtual-key code of the key held to talk.
    pub vk: u32,
}

/// "Ctrl+Space", "ctrl + shift + F9", "Alt+Q". At least one modifier
/// (a bare key would swallow ordinary typing everywhere); one key.
pub fn parse(text: &str) -> Result<Hotkey, String> {
    let mut modifiers = 0;
    let mut key = None;
    for part in text.split('+').map(str::trim) {
        if part.is_empty() {
            return Err(format!("hotkey {text:?}: an empty part"));
        }
        let flag = match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => MOD_CONTROL,
            "alt" => MOD_ALT,
            "shift" => MOD_SHIFT,
            "win" | "windows" => MOD_WIN,
            _ => 0,
        };
        if flag != 0 {
            if modifiers & flag != 0 {
                return Err(format!("hotkey {text:?}: {part} twice"));
            }
            modifiers |= flag;
            continue;
        }
        if key.is_some() {
            return Err(format!("hotkey {text:?}: one key only, with Ctrl, Alt, Shift or Win"));
        }
        key = Some(vk(part).ok_or_else(|| format!("hotkey {text:?}: unknown key {part}"))?);
    }
    let vk = key.ok_or_else(|| format!("hotkey {text:?}: no key, only modifiers"))?;
    if modifiers == 0 {
        return Err(format!(
            "hotkey {text:?}: add Ctrl, Alt, Shift or Win, so the key still types everywhere else"
        ));
    }
    Ok(Hotkey { modifiers, vk })
}

/// The virtual-key code of a key name.
fn vk(name: &str) -> Option<u32> {
    let lower = name.to_ascii_lowercase();
    let named = match lower.as_str() {
        "space" => 0x20,
        "enter" | "return" => 0x0D,
        "tab" => 0x09,
        "backquote" | "`" => 0xC0,
        "insert" => 0x2D,
        "pause" => 0x13,
        _ => 0,
    };
    if named != 0 {
        return Some(named);
    }
    let bytes = lower.as_bytes();
    match bytes {
        [c @ b'a'..=b'z'] => Some(u32::from(c.to_ascii_uppercase())),
        [c @ b'0'..=b'9'] => Some(u32::from(*c)),
        [b'f', rest @ ..] => {
            let n: u32 = std::str::from_utf8(rest).ok()?.parse().ok()?;
            (1..=24).contains(&n).then_some(0x70 + n - 1)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_is_ctrl_space() {
        assert_eq!(
            parse(DEFAULT),
            Ok(Hotkey {
                modifiers: MOD_CONTROL,
                vk: 0x20
            })
        );
    }

    #[test]
    fn names_modifiers_and_function_keys() {
        assert_eq!(
            parse(" ctrl + Shift + F9 "),
            Ok(Hotkey {
                modifiers: MOD_CONTROL | MOD_SHIFT,
                vk: 0x78
            })
        );
        assert_eq!(parse("Alt+q").unwrap().vk, u32::from(b'Q'));
        assert_eq!(
            parse("Win+7").unwrap(),
            Hotkey {
                modifiers: MOD_WIN,
                vk: 0x37
            }
        );
        assert_eq!(parse("Ctrl+F24").unwrap().vk, 0x87);
    }

    #[test]
    fn refuses_what_would_swallow_typing_or_is_unclear() {
        for bad in [
            "Space",
            "Q",
            "Ctrl",
            "Ctrl+",
            "Ctrl+Ctrl+Space",
            "Ctrl+A+B",
            "Ctrl+F25",
            "Ctrl+Hyper",
            "",
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }
}
