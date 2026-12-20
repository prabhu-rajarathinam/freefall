//! Which modes the app offers, and the Drive rule.
//!
//! The rule is the CLI's (`consent::Gate::allow_drive`): a real Drive run
//! asks the user to type `drive` before it connects, on every run. The app
//! keeps it so: selecting Drive in the menu only arms the question; the run
//! asks it in a dialog with a text field; the answer is never kept, never
//! inferred from the selection, and never taken from speech. After a Drive
//! run the selection falls back to Dry-run, and Drive is never saved as the
//! starting mode.

use freefall_client_core::protocol::Mode;

/// The modes in the menu, in order.
pub const MODES: [Mode; 4] = [Mode::DryRun, Mode::Background, Mode::Guide, Mode::Drive];

/// Where a mode change comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// The tray menu or the window's mode list (a click or a key press).
    Menu,
    /// A spoken command or a transcript. It can never select Drive.
    Voice,
}

pub fn label(mode: Mode) -> &'static str {
    match mode {
        Mode::DryRun => "Dry-run",
        Mode::Background => "Background",
        Mode::Guide => "Guide",
        Mode::Drive => "Drive",
    }
}

/// What the menu says under each mode.
pub fn hint(mode: Mode) -> &'static str {
    match mode {
        Mode::DryRun => "plans only; nothing is clicked or typed",
        Mode::Background => "acts on the Private app only, without moving your pointer",
        Mode::Guide => "shows where to click; never acts",
        Mode::Drive => "moves your real mouse and types real keys; you type drive before every run",
    }
}

/// Whether `mode` can run with this privacy setting: Background acts on one
/// app, so it needs Private mode (as `runner::parse_args`).
pub fn available(mode: Mode, private_app: Option<&str>) -> Result<(), String> {
    match mode {
        Mode::Background if private_app.is_none_or(|a| a.trim().is_empty()) => {
            Err("Background mode acts on one app: choose Private mode and name the app in Settings first".into())
        }
        _ => Ok(()),
    }
}

/// A requested mode change. Voice never selects Drive.
pub fn select(current: Mode, requested: Mode, source: Source) -> Result<Mode, String> {
    if requested == Mode::Drive && source == Source::Voice {
        return Err(format!(
            "Drive mode is never chosen by voice; select it in the menu (staying in {})",
            label(current)
        ));
    }
    Ok(requested)
}

/// The selection after a run ends: Drive is never kept for the next run.
pub fn after_run(mode: Mode) -> Mode {
    if mode == Mode::Drive { Mode::DryRun } else { mode }
}

/// The mode a saved setting may start with: never Drive.
pub fn startable(mode: Mode) -> Mode {
    after_run(mode)
}

/// What a consent question is: the recipients yes, or the typed Drive word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ask {
    Recipients,
    Drive,
}

impl Ask {
    /// The core gate's two questions told apart (`Gate::check`,
    /// `Gate::allow_drive`). Anything else is treated as the Drive question:
    /// it then needs the typed word, the stricter of the two.
    pub fn of(question: &str) -> Ask {
        if question.contains("Press Enter to accept") {
            Ask::Recipients
        } else {
            Ask::Drive
        }
    }
}

/// The terminal wording cut off a gate question, for a dialog.
pub fn dialog_text(question: &str) -> String {
    let cut = ["Press Enter to accept", "Type drive and press Enter"]
        .iter()
        .filter_map(|m| question.find(m))
        .min()
        .unwrap_or(question.len());
    question[..cut].trim().to_string()
}

/// The dialog's answer as the gate reads it. The recipients dialog has Yes
/// and No; the Drive dialog has a text field and its text is the answer, so
/// only typed `drive` allows Drive (`Gate::allow_drive` checks the word).
pub fn answer(ask: Ask, accepted: bool, typed: &str) -> Option<String> {
    match ask {
        Ask::Recipients => Some(if accepted { "y".into() } else { "n".into() }),
        Ask::Drive if accepted => Some(typed.to_string()),
        Ask::Drive => Some(String::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use freefall_client_core::consent::Gate;
    use std::sync::{Arc, Mutex};

    #[test]
    fn background_needs_a_private_app() {
        assert!(available(Mode::Background, None).is_err());
        assert!(available(Mode::Background, Some("  ")).is_err());
        assert!(available(Mode::Background, Some("notepad")).is_ok());
        for mode in [Mode::DryRun, Mode::Guide, Mode::Drive] {
            assert!(available(mode, None).is_ok(), "{mode:?}");
        }
    }

    #[test]
    fn voice_never_selects_drive_and_drive_is_never_kept() {
        assert_eq!(select(Mode::DryRun, Mode::Drive, Source::Menu), Ok(Mode::Drive));
        let err = select(Mode::Guide, Mode::Drive, Source::Voice).unwrap_err();
        assert!(err.contains("never chosen by voice") && err.contains("Guide"), "{err}");
        assert_eq!(select(Mode::DryRun, Mode::Guide, Source::Voice), Ok(Mode::Guide));
        assert_eq!(after_run(Mode::Drive), Mode::DryRun);
        assert_eq!(after_run(Mode::Guide), Mode::Guide);
        assert_eq!(startable(Mode::Drive), Mode::DryRun);
        assert_eq!(MODES.map(label), ["Dry-run", "Background", "Guide", "Drive"]);
    }

    /// Ask the real core gate and record its questions.
    fn questions(drive: bool) -> Vec<String> {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let log = asked.clone();
        let mut gate = Gate::new(
            None,
            false,
            Box::new(move |q: &str| {
                log.lock().unwrap().push(q.to_string());
                None
            }),
        );
        if drive {
            let _ = gate.allow_drive(&mut |_| {});
        } else {
            let _ = gate.check(&["Anthropic".to_string()], &mut |_| {});
        }
        asked.lock().unwrap().clone()
    }

    #[test]
    fn the_core_questions_are_told_apart_and_shown_without_terminal_words() {
        let recipients = questions(false);
        let drive = questions(true);
        assert_eq!(Ask::of(&recipients[0]), Ask::Recipients);
        assert_eq!(Ask::of(&drive[0]), Ask::Drive);
        assert_eq!(Ask::of("something new"), Ask::Drive, "unknown asks need the typed word");
        let shown = dialog_text(&recipients[0]);
        assert!(
            shown.contains("to Anthropic") && !shown.contains("Press Enter"),
            "{shown}"
        );
        let shown = dialog_text(&drive[0]);
        assert!(
            shown.contains("moves your real mouse") && !shown.contains("press Enter"),
            "{shown}"
        );
    }

    #[test]
    fn only_typed_drive_allows_drive_through_the_core_gate() {
        let run = |accepted: bool, typed: &str| {
            let reply = answer(Ask::Drive, accepted, typed);
            let mut gate = Gate::new(None, true, Box::new(move |_: &str| reply.clone()));
            gate.allow_drive(&mut |_| {})
        };
        assert!(run(true, "drive").is_ok());
        assert!(run(true, " Drive ").is_ok());
        for typed in ["", "yes", "y", "drive mode", "ok"] {
            assert_eq!(
                run(true, typed).unwrap_err(),
                "drive mode not allowed: you did not type drive",
                "{typed:?}"
            );
        }
        // Cancel or close: no Drive, even with the word in the field.
        assert!(run(false, "drive").is_err());
        assert_eq!(answer(Ask::Recipients, true, ""), Some("y".into()));
        assert_eq!(answer(Ask::Recipients, false, "y"), Some("n".into()));
    }
}
