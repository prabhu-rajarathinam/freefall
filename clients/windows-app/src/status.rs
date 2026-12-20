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
