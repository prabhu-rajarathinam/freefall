//! The words at the top of the window and in the tray tooltip: whether a
//! brain is there, whether a task runs, and what is shared with whom.

use freefall_client_core::protocol::Mode;

use crate::mode;

/// The brain as the app sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Brain {
    /// No brain to talk to, and why.
    Off(String),
    Starting,
    /// A brain listens at `url`. `ours`: this app started it and it proves
    /// the owner token on every session.
    Ready {
        url: String,
        ours: bool,
    },
}

/// The warning shown in the status line, the tray tooltip and Settings while
/// the "Safety confirmations" setting is off.
pub const CONFIRMATIONS_OFF: &str = "Safety confirmations are OFF";

/// The status note while Drive is selected and remembered from Setup, so
/// the user knows why no typed-`drive` dialog appears.
pub const DRIVE_ALLOWED: &str = "Drive (allowed - you typed drive once in Setup)";

/// The status note for the selected mode: Some while Drive is selected and
/// `allow_drive` is on, else None.
pub fn drive_note(selected: Mode, allow_drive: bool) -> Option<&'static str> {
    (selected == Mode::Drive && allow_drive).then_some(DRIVE_ALLOWED)
}

/// The status line.
pub fn readiness(brain: &Brain, running: Option<Mode>) -> String {
    match (brain, running) {
        (_, Some(m)) => format!("Running ({})", mode::label(m)),
        (Brain::Off(why), None) => format!("Disconnected: {why}"),
        (Brain::Starting, None) => "Starting the brain...".into(),
        (Brain::Ready { ours: true, .. }, None) => "Ready (the brain Freefall started)".into(),
        (Brain::Ready { url, ours: false }, None) => format!("Ready (a brain at {url} Freefall did not start)"),
    }
}

/// The one-line status at the top of the window and in the tray tooltip:
/// [`readiness`], with a persistent warning while safety confirmations are
/// off. The warning stays for as long as the setting is off; nothing flips
/// the saved setting back on silently.
pub fn headline(brain: &Brain, running: Option<Mode>, confirmations: bool) -> String {
    let state = readiness(brain, running);
    if confirmations {
        format!("Freefall: {state}")
    } else {
        format!("Freefall: {state} - {CONFIRMATIONS_OFF}")
    }
}

/// The warning under the Settings checkbox: None while safety confirmations
/// are on, the persistent warning while they are off.
pub fn confirmations_warning(confirmations: bool) -> Option<&'static str> {
    (!confirmations).then_some(
        "Safety confirmations are OFF: the brain skips asking before send, delete, pay and credentials. \
         Quitting an app or closing a window or tab still asks.",
    )
}

/// What a run shares and with whom, as the CLI's disclosure says it.
/// `recipients`: the hosted services the user accepted for this run.
pub fn sharing(private_app: Option<&str>, brain_url: &str, recipients: Option<&str>) -> String {
    let what = match private_app {
        Some(app) => format!("only the windows of {app} (Private mode)"),
        None => "your full screen".into(),
    };
    let whom = match recipients {
        Some(r) => format!("the brain at {brain_url}, which sends it to {r}"),
        None => format!("the brain at {brain_url}"),
    };
    format!("Sharing {what} with {whom}. Esc twice or Stop ends it.")
}

/// The recipients a consent line names (`consent: accepted for X`).
pub fn recipients(line: &str) -> Option<String> {
    ["consent: accepted for ", "consent: accepted with --yes for "]
        .iter()
        .find_map(|p| line.strip_prefix(p))
        .map(str::to_string)
}

/// A reply the brain said (`say: ...`), for the spoken-status area.
pub fn said(line: &str) -> Option<&str> {
    line.strip_prefix("say: ")
}

/// What the brain heard for a spoken request (`heard: ...`), if any.
pub fn heard(line: &str) -> Option<&str> {
    line.strip_prefix("heard: ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readiness_names_the_state() {
        assert_eq!(
            readiness(&Brain::Off("nothing listens".into()), None),
            "Disconnected: nothing listens"
        );
        assert_eq!(readiness(&Brain::Starting, None), "Starting the brain...");
        let ours = Brain::Ready {
            url: "ws://127.0.0.1:8765/v1/session".into(),
            ours: true,
        };
        assert_eq!(readiness(&ours, None), "Ready (the brain Freefall started)");
        assert_eq!(readiness(&ours, Some(Mode::Guide)), "Running (Guide)");
        let other = Brain::Ready {
            url: "ws://127.0.0.1:9000/v1/session".into(),
            ours: false,
        };
        assert!(readiness(&other, None).contains("9000"));
    }

    #[test]
    fn the_status_warns_persistently_while_confirmations_are_off() {
        let ours = Brain::Ready {
            url: "ws://127.0.0.1:8765/v1/session".into(),
            ours: true,
        };
        // On: the plain status, no warning.
        assert_eq!(
            headline(&ours, None, true),
            "Freefall: Ready (the brain Freefall started)"
        );
        assert!(!headline(&ours, None, true).contains(CONFIRMATIONS_OFF));
        // Off: the same status with the warning, in every state.
        assert_eq!(
            headline(&ours, None, false),
            "Freefall: Ready (the brain Freefall started) - Safety confirmations are OFF"
        );
        for line in [
            headline(&ours, Some(Mode::Guide), false),
            headline(&Brain::Starting, None, false),
            headline(&Brain::Off("nothing listens".into()), None, false),
        ] {
            assert!(
                line.starts_with("Freefall: ") && line.contains(CONFIRMATIONS_OFF),
                "{line}"
            );
        }
        assert_eq!(confirmations_warning(true), None);
        let warning = confirmations_warning(false).expect("a warning while off");
        assert!(warning.starts_with("Safety confirmations are OFF"), "{warning}");
    }

    #[test]
    fn drive_selected_with_the_remembered_opt_in_says_why_no_prompt_appears() {
        assert_eq!(
            drive_note(Mode::Drive, true),
            Some("Drive (allowed - you typed drive once in Setup)")
        );
        assert!(
            drive_note(Mode::Drive, true)
                .unwrap()
                .contains("typed drive once in Setup")
        );
        // Per-task prompt (the default): no note; no prompt is skipped.
        assert_eq!(drive_note(Mode::Drive, false), None);
        // Other modes never show the Drive note.
        for mode in [Mode::DryRun, Mode::Background, Mode::Guide] {
            assert_eq!(drive_note(mode, true), None, "{mode:?}");
            assert_eq!(drive_note(mode, false), None, "{mode:?}");
        }
    }

    #[test]
    fn sharing_says_what_and_to_whom() {
        let url = "ws://127.0.0.1:8765/v1/session";
        let full = sharing(None, url, None);
        assert!(full.contains("your full screen") && full.contains(url), "{full}");
        let private = sharing(Some("notepad"), url, Some("Anthropic"));
        assert!(
            private.contains("only the windows of notepad") && private.contains("sends it to Anthropic"),
            "{private}"
        );
        assert_eq!(
            recipients("consent: accepted for Anthropic, OpenAI").as_deref(),
            Some("Anthropic, OpenAI")
        );
        assert_eq!(
            recipients("consent: accepted on an earlier run for these recipients"),
            None
        );
        assert_eq!(said("say: Done."), Some("Done."));
        assert_eq!(said("c_1 ok=true "), None);
        assert_eq!(heard("heard: open the notes"), Some("open the notes"));
        assert_eq!(heard("voice: sent 62 ms of audio"), None);
        assert_eq!(heard("heard:"), None, "no transcript, no heard line");
    }
}
