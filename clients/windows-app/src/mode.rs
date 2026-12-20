//! Which modes the app offers, and the Drive rule.
//!
//! The rule is the CLI's (`consent::Gate::allow_drive`): a real Drive run
//! asks for the typed word `drive` before it connects. By default the app
//! asks on every run: selecting Drive in the menu only arms the question; the
//! run asks it in a dialog with a text field; the answer is never kept, never
//! inferred from the selection, and never taken from speech. After a Drive
//! run the selection falls back to Dry-run, and Drive is never saved as the
//! starting mode.
//!
//! The remembered opt-in (`Settings::allow_drive`) is the one way the word is
//! not asked again: the user typed `drive` once in the one-time Setup. Then
//! the app's answer layer answers the core gate's Drive question with the
//! word `drive` itself ([`remembered`]); the core gate is unchanged and still
//! checks the word, and a Drive run or Live stays selected afterwards
//! ([`after_run_allowed`]). With `allow_drive` off, every Drive run asks and
//! falls back as before.

use freefall_client_core::protocol::Mode;

/// Drive's menu hint while every run asks for the typed word.
pub const DRIVE_HINT_ASK: &str = "moves your real mouse and types real keys; you type drive before every run";

/// Drive's menu hint while the remembered opt-in from Setup is on.
pub const DRIVE_HINT_ALLOWED: &str =
    "moves your real mouse and types real keys; allowed - you typed drive once in Setup";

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

/// What the menu says under each mode (Drive: asked every run).
pub fn hint(mode: Mode) -> &'static str {
    hint_for(mode, false)
}

/// What the menu says under each mode, with Drive's remembered opt-in.
pub fn hint_for(mode: Mode, allow_drive: bool) -> &'static str {
    match mode {
        Mode::DryRun => "plans only; nothing is clicked or typed",
        Mode::Background => "acts on the Private app only, without moving your pointer",
        Mode::Guide => "shows where to click; never acts",
        Mode::Drive if allow_drive => DRIVE_HINT_ALLOWED,
        Mode::Drive => DRIVE_HINT_ASK,
    }
}

/// The core gate's Drive word rule (`Gate::allow_drive`): the trimmed answer
/// is exactly `drive`, in any letter case.
pub fn drive_word_ok(text: &str) -> bool {
    text.trim().eq_ignore_ascii_case("drive")
}

/// The answer the app gives the runner's Drive question without asking the
/// user, when the remembered opt-in is on: the word `drive`, so the core gate
/// still receives and checks it. None: ask the user as usual. The recipients
/// question is never answered here.
pub fn remembered(ask: Ask, allow_drive: bool) -> Option<String> {
    (ask == Ask::Drive && allow_drive).then(|| "drive".to_string())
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
    after_run_allowed(mode, false)
}

/// The selection after a run ends with the remembered Drive opt-in: while
/// `allow_drive` is off, Drive falls back to Dry-run as before; while it is
/// on, Drive stays selected (the opt-in is the consent; the user can switch
/// modes anytime).
pub fn after_run_allowed(mode: Mode, allow_drive: bool) -> Mode {
    if mode == Mode::Drive && !allow_drive {
        Mode::DryRun
    } else {
        mode
    }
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

    #[test]
    fn the_typed_word_rule_matches_the_core_gate() {
        for ok in ["drive", " Drive ", "DRIVE", "\tdrive\r\n"] {
            assert!(drive_word_ok(ok), "{ok:?}");
        }
        for bad in ["", "  ", "yes", "y", "ok", "drive mode", "driven", "Dryve"] {
            assert!(!drive_word_ok(bad), "{bad:?}");
        }
    }

    #[test]
    fn the_remembered_opt_in_answers_drive_with_the_word_and_nothing_else() {
        // Off: nothing is answered; the app asks the user as before.
        assert_eq!(remembered(Ask::Drive, false), None);
        assert_eq!(remembered(Ask::Recipients, false), None);
        // On: only the Drive question is answered, with the word the core
        // gate checks; the recipients question still goes to the user.
        assert_eq!(remembered(Ask::Drive, true).as_deref(), Some("drive"));
        assert_eq!(remembered(Ask::Recipients, true), None);
        // The real core gate accepts the remembered answer.
        let reply = remembered(Ask::Drive, true);
        let mut gate = Gate::new(None, true, Box::new(move |_: &str| reply.clone()));
        assert!(gate.allow_drive(&mut |_| {}).is_ok());
    }

    #[test]
    fn drive_stays_selected_after_a_run_only_with_the_remembered_opt_in() {
        // Off (the default): unchanged, Drive falls back to Dry-run.
        assert_eq!(after_run_allowed(Mode::Drive, false), Mode::DryRun);
        assert_eq!(after_run(Mode::Drive), Mode::DryRun);
        // On: Drive stays selected; other modes are untouched either way.
        assert_eq!(after_run_allowed(Mode::Drive, true), Mode::Drive);
        for mode in [Mode::DryRun, Mode::Background, Mode::Guide] {
            assert_eq!(after_run_allowed(mode, true), mode);
            assert_eq!(after_run_allowed(mode, false), mode);
        }
        // The saved starting mode is still never Drive, opt-in or not.
        assert_eq!(startable(Mode::Drive), Mode::DryRun);
        // Voice still never selects Drive.
        assert!(select(Mode::DryRun, Mode::Drive, Source::Voice).is_err());
        // The hint and menu wording follow the opt-in.
        assert_eq!(hint(Mode::Drive), DRIVE_HINT_ASK);
        assert_eq!(hint_for(Mode::Drive, false), DRIVE_HINT_ASK);
        assert_eq!(hint_for(Mode::Drive, true), DRIVE_HINT_ALLOWED);
        assert!(DRIVE_HINT_ALLOWED.contains("typed drive once in Setup"));
        assert_eq!(hint_for(Mode::Guide, true), hint(Mode::Guide));
    }
}
