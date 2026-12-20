//! The one-time Setup: what it asks, when it shows, and what Finish saves.
//!
//! Setup runs on the first launch after an install and again after an app
//! version update ([`needed`]): `setup_done` is false, or `setup_version`
//! differs from the running app's version. It sets the two remembered
//! policies once — Allow Drive mode (`allow_drive`, after typing `drive` once)
//! and Ask before risky actions (`confirmations`) — and Finish marks it done
//! for this version. Later and X (Later) never mark it done, so it appears
//! again on the next start. Everything here is OS-neutral and unit-tested;
//! the Win32 dialog is in `ui.rs`.

use crate::mode;
use crate::settings::Settings;

/// The running app's version (the MSI's product version comes from the same
/// Cargo manifest).
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The Setup dialog's title.
pub const TITLE: &str = "Freefall setup (one time)";

/// What Setup is for, in plain words.
pub const INTRO: &str = "Freefall asks for your consent once and remembers these choices. They are kept in \
                         your settings file (not as a key) and can be changed later in Settings or with \
                         Run setup again.";

/// The Allow Drive mode checkbox.
pub const DRIVE_LABEL: &str = "Allow Drive mode (type drive once here; Drive tasks then run without asking again)";

/// The label over the typed-word box.
pub const DRIVE_ASK: &str = "Type drive to allow Drive mode:";

/// The Ask before risky actions checkbox.
pub const CONFIRM_LABEL: &str = "Ask before risky actions (send, delete, pay, credentials, unknown key presses)";

/// One line under the confirmations checkbox: what on and off mean.
pub const CONFIRM_NOTE: &str = "On: the brain asks before sends, deletes, payments and credentials, and unknown \
                                key presses (quit and close always ask). Off: those run without asking; quit \
                                and close and hard deny rules still ask.";

/// The Finish button.
pub const FINISH: &str = "Finish setup";

/// The Later button (closes without finishing; Setup appears again next start).
pub const LATER: &str = "Later";

/// The Settings button.
pub const SETTINGS: &str = "Settings...";

/// The tray / Settings entry that reopens Setup.
pub const RUN_AGAIN: &str = "Run setup again...";

/// Whether Setup must run for `settings` in app `version`: the first launch
/// after an install (`setup_done` false) and the first launch after an update
/// (`setup_version` is an older version). Finished for this version: no.
pub fn needed(settings: &Settings, version: &str) -> bool {
    !settings.setup_done || settings.setup_version != version
}

/// What the dialog's controls hold when Finish is pressed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Form {
    /// The Allow Drive mode checkbox.
    pub allow_drive: bool,
    /// The Ask before risky actions checkbox.
    pub confirmations: bool,
    /// What was typed in the Drive box (read only when Drive is being enabled).
    pub typed_drive: String,
}

impl Default for Form {
    fn default() -> Self {
        Form {
            allow_drive: false,
            confirmations: true,
            typed_drive: String::new(),
        }
    }
}

impl Form {
    /// The form as the dialog opens for `settings`.
    pub fn of(settings: &Settings) -> Form {
        Form {
            allow_drive: settings.allow_drive,
            confirmations: settings.confirmations,
            typed_drive: String::new(),
        }
    }
}

/// Checks the form before anything is saved. Turning Allow Drive mode on when
/// it was off needs the typed word `drive` (the core gate's own rule:
/// trimmed, any letter case); a word already remembered stays allowed
/// without retyping. Anything else is refused with a message for the dialog.
pub fn validate(before: &Settings, form: &Form) -> Result<(), String> {
    if form.allow_drive && !before.allow_drive && !mode::drive_word_ok(&form.typed_drive) {
        return Err(
            "To allow Drive mode, type drive in the box once (or untick Allow Drive mode). Nothing was saved.".into(),
        );
    }
    Ok(())
}

/// Finish setup: the settings to save. Marks setup done for `version` and
/// keeps the form's two policies. On an error nothing changes (no
/// `setup_done`, no `allow_drive`).
pub fn apply(before: &Settings, form: &Form, version: &str) -> Result<Settings, String> {
    validate(before, form)?;
    let mut s = before.clone();
    s.allow_drive = form.allow_drive;
    s.confirmations = form.confirmations;
    s.setup_done = true;
    s.setup_version = version.to_string();
    Ok(s)
}

/// Whether the brain the app started must restart to pick up `after` (the
/// values it is given in its environment or address), as Settings > Save does.
pub fn brain_restart_needed(before: &Settings, after: &Settings) -> bool {
    (
        &after.provider,
        &after.stt,
        &after.brain_url,
        &after.brain_python,
        &after.live_provider,
    ) != (
        &before.provider,
        &before.stt,
        &before.brain_url,
        &before.brain_python,
        &before.live_provider,
    )
}

/// The planner and speech-to-text the dialog shows (read-only; keys are set
/// in Settings). Empty means the brain's own config decides.
pub fn summary(settings: &Settings) -> String {
    let own = |v: &str| {
        if v.trim().is_empty() {
            "the brain's own setting".to_string()
        } else {
            v.trim().to_string()
        }
    };
    format!(
        "Planner: {}\nSpeech-to-text: {}\nAPI keys: kept in Windows Credential Manager; set them in Settings...",
        own(&settings.provider),
        own(&settings.stt)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Settings;

    #[test]
    fn setup_is_needed_on_first_launch_and_after_an_update_only() {
        let fresh = Settings::default();
        assert!(!fresh.setup_done && fresh.setup_version.is_empty() && !fresh.allow_drive);
        assert!(needed(&fresh, APP_VERSION), "fresh install: setup runs");
        assert!(needed(&fresh, "9.9.9"), "an unreadable version still asks");

        let done = Settings {
            setup_done: true,
            setup_version: "1.2.0".into(),
            ..Settings::default()
        };
        assert!(!needed(&done, "1.2.0"), "done for this version: skipped");
        assert!(needed(&done, "1.3.0"), "app update: asks again");
        assert!(needed(&done, "1.1.9"), "a different version asks again");

        // Done flag without a version, or a version without the flag: ask.
        let no_version = Settings {
            setup_done: true,
            ..Settings::default()
        };
        assert!(needed(&no_version, APP_VERSION));
        let no_flag = Settings {
            setup_version: APP_VERSION.into(),
            ..Settings::default()
        };
        assert!(needed(&no_flag, APP_VERSION));
    }

    #[test]
    fn finish_marks_setup_done_for_this_version_and_keeps_the_form() {
        let before = Settings::default();
        let form = Form {
            allow_drive: true,
            confirmations: true,
            typed_drive: "drive".into(),
        };
        let after = apply(&before, &form, "1.4.0").unwrap();
        assert!(after.setup_done);
        assert_eq!(after.setup_version, "1.4.0");
        assert!(after.allow_drive);
        assert!(after.confirmations);
        assert!(!needed(&after, "1.4.0"));
        assert!(needed(&after, "1.5.0"), "the next update asks again");
        // Nothing else in the settings changes.
        let mut expected = before.clone();
        expected.setup_done = true;
        expected.setup_version = "1.4.0".into();
        expected.allow_drive = true;
        assert_eq!(after, expected);

        // Unticking confirmations and leaving Drive off.
        let before = Settings {
            confirmations: true,
            ..Settings::default()
        };
        let off = Form {
            allow_drive: false,
            confirmations: false,
            typed_drive: String::new(),
        };
        let after = apply(&before, &off, "1.4.0").unwrap();
        assert!(after.setup_done && !after.allow_drive && !after.confirmations);
    }

    #[test]
    fn allowing_drive_requires_the_typed_word_once() {
        let before = Settings::default();
        let form = |typed: &str| Form {
            allow_drive: true,
            confirmations: true,
            typed_drive: typed.into(),
        };
        // Same rule as the core gate: trimmed, any letter case, exactly the word.
        for ok in ["drive", " Drive ", "DRIVE", "\tdrive\r\n"] {
            let after = apply(&before, &form(ok), APP_VERSION).expect(ok);
            assert!(after.allow_drive && after.setup_done, "{ok:?}");
        }
        for bad in ["", "   ", "yes", "y", "ok", "drive mode", "driven", "dryve"] {
            let err = apply(&before, &form(bad), APP_VERSION).unwrap_err();
            assert!(err.contains("type drive"), "{bad:?}: {err}");
            // Nothing is saved: neither Drive nor setup done.
            assert!(!before.allow_drive && !before.setup_done, "{bad:?}");
        }
        // Unticked: the box does not matter, Drive stays off (never enabled
        // by old text in the box).
        let off = Form {
            allow_drive: false,
            confirmations: true,
            typed_drive: "drive".into(),
        };
        let after = apply(&before, &off, APP_VERSION).unwrap();
        assert!(!after.allow_drive && after.setup_done);

        // Already allowed (from an earlier Setup): running Setup again and
        // leaving it ticked keeps it without typing again; unticking turns it
        // off, and turning it on later needs the word again.
        let allowed = Settings {
            allow_drive: true,
            setup_done: true,
            setup_version: "1.0.0".into(),
            ..Settings::default()
        };
        let kept = Form {
            allow_drive: true,
            confirmations: true,
            typed_drive: String::new(),
        };
        let after = apply(&allowed, &kept, "1.1.0").unwrap();
        assert!(after.allow_drive && after.setup_version == "1.1.0");
        let turned_off = Form {
            allow_drive: false,
            confirmations: true,
            typed_drive: "drive".into(),
        };
        let off = apply(&allowed, &turned_off, "1.1.0").unwrap();
        assert!(!off.allow_drive);
        assert!(apply(&off, &kept, "1.1.0").is_err(), "off -> on needs the word again");
        // A form opened from settings starts with the saved policies.
        assert_eq!(Form::of(&allowed), kept);
        assert_eq!(
            Form::of(&Settings::default()),
            Form {
                allow_drive: false,
                confirmations: true,
                typed_drive: String::new()
            }
        );
    }

    #[test]
    fn only_brain_values_restart_the_brain() {
        let before = Settings::default();
        for same in [
            Settings {
                confirmations: false,
                allow_drive: true,
                setup_done: true,
                setup_version: "1.0.0".into(),
                ..Settings::default()
            },
            Settings {
                launch_at_login: true,
                private_app: Some("notepad".into()),
                hotkey: "Alt+Q".into(),
                ..Settings::default()
            },
        ] {
            assert!(!brain_restart_needed(&before, &same));
        }
        for changed in [
            Settings {
                provider: "openai:gpt-5".into(),
                ..Settings::default()
            },
            Settings {
                stt: "parakeet:v3".into(),
                ..Settings::default()
            },
            Settings {
                brain_url: "ws://127.0.0.1:9001/v1/session".into(),
                ..Settings::default()
            },
            Settings {
                brain_python: "C:\\Python312\\python.exe".into(),
                ..Settings::default()
            },
            Settings {
                live_provider: "openai-realtime:gpt-realtime".into(),
                ..Settings::default()
            },
        ] {
            assert!(brain_restart_needed(&before, &changed));
        }
    }

    #[test]
    fn summary_shows_the_planner_and_speech_to_text() {
        let empty = summary(&Settings::default());
        assert!(empty.contains("Planner: the brain's own setting"), "{empty}");
        assert!(empty.contains("Speech-to-text: the brain's own setting"), "{empty}");
        assert!(empty.contains("Settings..."), "{empty}");
        let set = summary(&Settings {
            provider: "anthropic:claude-sonnet-5".into(),
            stt: "parakeet:v3".into(),
            ..Settings::default()
        });
        assert!(set.contains("Planner: anthropic:claude-sonnet-5"), "{set}");
        assert!(set.contains("Speech-to-text: parakeet:v3"), "{set}");
        assert!(!TITLE.is_empty() && TITLE.contains("Freefall setup"), "{TITLE}");
    }
}
