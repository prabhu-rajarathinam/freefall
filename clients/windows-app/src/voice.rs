//! Push to talk: the boundary to voice capture and the states the window
//! shows.
//!
//! Two machines live here, both pure and unit-tested:
//!
//! - [`Hold`] is what the desktop app uses. A hold starts a spoken task on
//!   the session worker; the runner's lines drive the state ([`State::Starting`]
//!   on press, [`State::Listening`] when the runner reports that the
//!   microphone opened, [`State::Transcribing`] on release, [`State::Heard`]
//!   with the transcript, [`State::Failed`] with the reason) and a release
//!   is remembered until the runner reaches its wait.
//! - [`PushToTalk`] over a synchronous [`Capture`] is the earlier direct-capture
//!   shape, kept with its tests; the app no longer uses it. [`Unavailable`]
//!   is the obsolete placeholder from before voice was wired into the app
//!   (see [`NOT_BUILT`]).
//!
//! A transcript only ever becomes task text. It never answers a consent
//! question and never selects a mode ([`crate::mode::select`]).

/// Microphone capture for one hold of the button or hotkey.
pub trait Capture: Send {
    /// Why this build cannot listen, if it cannot.
    fn unavailable(&self) -> Option<String>;
    /// Start listening (the button or hotkey went down).
    fn start(&mut self) -> Result<(), String>;
    /// Stop listening (released) and return what was said.
    fn finish(&mut self) -> Result<String, String>;
    /// Stop listening and drop what was heard.
    fn cancel(&mut self);
}

/// No voice capture in this build: nothing is recorded. Obsolete placeholder
/// kept for [`PushToTalk`]'s no-capture case; the app records through the
/// runner's microphone hook instead.
pub struct Unavailable;

/// Placeholder text of the app shell before voice was wired in; no longer
/// shown by the app (`ui.rs` drives [`Hold`] from the session worker).
pub const NOT_BUILT: &str = "voice capture is not in this build yet; type the task instead";

impl Capture for Unavailable {
    fn unavailable(&self) -> Option<String> {
        Some(NOT_BUILT.into())
    }
    fn start(&mut self) -> Result<(), String> {
        Err(NOT_BUILT.into())
    }
    fn finish(&mut self) -> Result<String, String> {
        Err(NOT_BUILT.into())
    }
    fn cancel(&mut self) {}
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum State {
    #[default]
    Idle,
    /// Pushed, but the runner has not opened the microphone yet (it may
    /// still be showing the consent dialogs or sending the first frame).
    Starting,
    Listening,
    Transcribing,
    /// The transcript, ready to send as the task.
    Heard(String),
    Failed(String),
}

/// What the window says for each state.
pub fn label(state: &State, hotkey: &str) -> String {
    match state {
        State::Idle => format!("Hold to talk ({hotkey})"),
        State::Starting => "Starting... release to send".into(),
        State::Listening => "Listening... release to send".into(),
        State::Transcribing => "Transcribing...".into(),
        State::Heard(text) => format!("Heard: {text}"),
        State::Failed(why) => format!("Push to talk: {why}"),
    }
}

/// One push-to-talk hold of the desktop app, driven by the session worker.
///
/// The runner opens the microphone only after its consent dialogs and the
/// first frame, so the hold starts in [`State::Starting`] and switches to
/// [`State::Listening`] only when the runner reports that the microphone
/// really opened ([`Hold::listening`]).
///
/// Release is sticky: a release that arrives before the runner listens (a
/// consent dialog is still open, or the brain is slow) is remembered and
/// reported by [`Hold::release`]; the window then signals the runner's wait
/// and the recording stops as soon as the runner reaches it. The state never
/// goes back to Listening after a release.
///
/// A successful run returns to Idle when it finishes; a failed one keeps
/// [`State::Failed`] with the reason until the next press or Stop.
#[derive(Debug, Clone)]
pub struct Hold {
    pub state: State,
    /// A spoken task from this hold has not finished yet.
    active: bool,
    /// The button or hotkey was released during this hold (sticky).
    released: bool,
}

impl Default for Hold {
    fn default() -> Self {
        Hold {
            state: State::Idle,
            active: false,
            released: false,
        }
    }
}

impl Hold {
    pub fn new() -> Self {
        Self::default()
    }

    /// The button or hotkey went down. True when this starts a new hold;
    /// autorepeat or a press while the held task still runs does nothing.
    pub fn press(&mut self) -> bool {
        if self.active {
            return false;
        }
        self.active = true;
        self.released = false;
        self.state = State::Starting;
        true
    }

    /// The button or hotkey came up. True the first time in a hold: release
    /// the runner's wait. A release before the runner listens is remembered
    /// (the state turns Transcribing and stays there when the listening line
    /// arrives later).
    pub fn release(&mut self) -> bool {
        if !self.active || self.released {
            return false;
        }
        self.released = true;
        if matches!(self.state, State::Starting | State::Listening) {
            self.state = State::Transcribing;
        }
        true
    }

    /// The runner reported that the microphone is open (`runner::LISTENING`).
    /// Ignored after a release or outside a hold: the button never says
    /// "Listening" for a hold that is already over.
    pub fn listening(&mut self) {
        if self.active && !self.released && self.state == State::Starting {
            self.state = State::Listening;
        }
    }

    /// The brain named the task after what it heard (`heard: <transcript>`).
    /// Only a running hold takes it; a late or stray line changes nothing.
    pub fn heard(&mut self, transcript: &str) {
        let text = transcript.trim();
        if !self.active || text.is_empty() {
            return;
        }
        if matches!(self.state, State::Starting | State::Listening | State::Transcribing) {
            self.released = true;
            self.state = State::Heard(text.to_string());
        }
    }

    /// The task ended: Idle on success, Failed with the reason on error.
    /// Does nothing when the hold was already cancelled (Stop).
    pub fn finish(&mut self, error: Option<&str>) {
        if !self.active {
            return;
        }
        self.active = false;
        self.released = false;
        self.state = match error.map(str::trim).filter(|e| !e.is_empty()) {
            Some(why) => State::Failed(why.to_string()),
            None => State::Idle,
        };
    }

    /// The task could not be started (or stopped with a reason): show why
    /// until the next press or Stop.
    pub fn fail(&mut self, why: impl Into<String>) {
        self.active = false;
        self.released = false;
        self.state = State::Failed(why.into());
    }

    /// Stop: forget the hold and go back to Idle.
    pub fn cancel(&mut self) {
        self.active = false;
        self.released = false;
        self.state = State::Idle;
    }

    /// A hold from this press is still running.
    pub fn active(&self) -> bool {
        self.active
    }

    /// The release of this hold was already seen (sticky).
    pub fn released(&self) -> bool {
        self.released
    }
}

/// One hold of push to talk with a synchronous capture.
pub struct PushToTalk {
    capture: Box<dyn Capture>,
    pub state: State,
}

impl PushToTalk {
    pub fn new(capture: Box<dyn Capture>) -> Self {
        PushToTalk {
            capture,
            state: State::Idle,
        }
    }

    /// The button or hotkey went down. Listening only when the capture
    /// really started; otherwise the reason is shown.
    pub fn press(&mut self) -> &State {
        if self.state == State::Listening {
            return &self.state;
        }
        self.state = match self.capture.start() {
            Ok(()) => State::Listening,
            Err(e) => State::Failed(e),
        };
        &self.state
    }

    /// Released: the transcript, or why there is none. An empty transcript
    /// sends nothing.
    pub fn release(&mut self) -> &State {
        if self.state != State::Listening {
            return &self.state;
        }
        self.state = State::Transcribing;
        self.state = match self.capture.finish() {
            Ok(text) if text.trim().is_empty() => State::Failed("heard nothing".into()),
            Ok(text) => State::Heard(text.trim().to_string()),
            Err(e) => State::Failed(e),
        };
        &self.state
    }

    pub fn cancel(&mut self) {
        if self.state == State::Listening {
            self.capture.cancel();
        }
        self.state = State::Idle;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scripted(Vec<Result<String, String>>, bool);

    impl Capture for Scripted {
        fn unavailable(&self) -> Option<String> {
            None
        }
        fn start(&mut self) -> Result<(), String> {
            self.1 = true;
            Ok(())
        }
        fn finish(&mut self) -> Result<String, String> {
            self.1 = false;
            self.0.pop().unwrap_or(Ok(String::new()))
        }
        fn cancel(&mut self) {
            self.1 = false;
        }
    }

    #[test]
    fn hold_listens_and_release_gives_the_transcript() {
        let mut ptt = PushToTalk::new(Box::new(Scripted(vec![Ok("  open notepad ".into())], false)));
        assert_eq!(label(&ptt.state, "Ctrl+Space"), "Hold to talk (Ctrl+Space)");
        assert_eq!(ptt.press(), &State::Listening);
        assert_eq!(label(&ptt.state, "Ctrl+Space"), "Listening... release to send");
        assert_eq!(ptt.press(), &State::Listening, "autorepeat keeps listening");
        assert_eq!(ptt.release(), &State::Heard("open notepad".into()));
        assert_eq!(
            ptt.release(),
            &State::Heard("open notepad".into()),
            "a second release does nothing"
        );
        ptt.cancel();
        assert_eq!(ptt.press(), &State::Listening);
        assert_eq!(ptt.release(), &State::Failed("heard nothing".into()));
    }

    #[test]
    fn without_capture_it_says_so_and_never_shows_listening() {
        let mut ptt = PushToTalk::new(Box::new(Unavailable));
        assert_eq!(ptt.press(), &State::Failed(NOT_BUILT.into()));
        assert_eq!(ptt.release(), &State::Failed(NOT_BUILT.into()));
        assert!(label(&ptt.state, "Ctrl+Space").contains("not in this build"));
        assert_eq!(Unavailable.unavailable().as_deref(), Some(NOT_BUILT));
    }

    #[test]
    fn hold_follows_the_runner_lines_and_labels_each_state() {
        let mut hold = Hold::new();
        assert_eq!(label(&hold.state, "Ctrl+Space"), "Hold to talk (Ctrl+Space)");
        assert!(hold.press());
        assert_eq!(hold.state, State::Starting);
        assert_eq!(label(&hold.state, "Ctrl+Space"), "Starting... release to send");
        assert!(!hold.press(), "a second press while active does nothing");
        hold.listening();
        assert_eq!(hold.state, State::Listening);
        assert_eq!(label(&hold.state, "Ctrl+Space"), "Listening... release to send");
        assert!(hold.release());
        assert_eq!(hold.state, State::Transcribing);
        assert_eq!(label(&hold.state, "Ctrl+Space"), "Transcribing...");
        assert!(!hold.release(), "one release per hold");
        hold.heard("  open notepad ");
        assert_eq!(hold.state, State::Heard("open notepad".into()));
        assert_eq!(label(&hold.state, "Ctrl+Space"), "Heard: open notepad");
        hold.finish(None);
        assert_eq!(hold.state, State::Idle);
        assert!(!hold.active());
        assert!(hold.press(), "a finished hold can be pressed again");
    }

    #[test]
    fn release_before_the_runner_listens_is_remembered() {
        // The consent dialog is still open (or the brain is slow): the
        // runner has not printed Listening yet.
        let mut hold = Hold::new();
        assert!(hold.press());
        assert!(hold.release(), "the release must reach the runner's wait");
        assert_eq!(hold.state, State::Transcribing);
        hold.listening();
        assert_eq!(
            hold.state,
            State::Transcribing,
            "a late listening line never revives Listening after release"
        );
        assert!(!hold.release(), "the release is signalled once");
        // The runner records and stops at once (no audio) and fails.
        hold.finish(Some("the microphone recorded no audio"));
        assert_eq!(hold.state, State::Failed("the microphone recorded no audio".into()));
        assert_eq!(
            label(&hold.state, "Ctrl+Space"),
            "Push to talk: the microphone recorded no audio"
        );
        assert!(!hold.active());
        assert!(!hold.release());
        // The next press resets the failed state.
        assert!(hold.press());
        assert_eq!(hold.state, State::Starting);
    }

    #[test]
    fn a_failed_run_keeps_the_reason_until_the_next_press_or_stop() {
        let mut hold = Hold::new();
        hold.press();
        hold.listening();
        hold.release();
        hold.finish(Some("  No speech heard\nmore detail"));
        assert_eq!(hold.state, State::Failed("No speech heard\nmore detail".into()));
        assert!(label(&hold.state, "Ctrl+Space").starts_with("Push to talk: No speech heard"));
        hold.cancel();
        assert_eq!(hold.state, State::Idle);
        // A start that fails before the session exists.
        hold.press();
        hold.fail("Background mode acts on one app");
        assert_eq!(hold.state, State::Failed("Background mode acts on one app".into()));
        assert!(!hold.active());
        // Empty errors are not a failure reason.
        hold.press();
        hold.finish(None);
        assert_eq!(hold.state, State::Idle);
    }

    #[test]
    fn stop_cancels_the_hold_and_late_lines_are_ignored() {
        let mut hold = Hold::new();
        hold.press();
        hold.listening();
        hold.cancel();
        assert_eq!(hold.state, State::Idle);
        assert!(!hold.active());
        assert!(!hold.release(), "Stop already ended the hold");
        hold.heard("stale transcript");
        assert_eq!(hold.state, State::Idle, "a late heard line changes nothing");
        hold.finish(None);
        assert_eq!(hold.state, State::Idle);
        // Lines with no hold running are ignored too.
        hold.listening();
        hold.heard("stale transcript");
        hold.finish(Some("late error"));
        assert_eq!(hold.state, State::Idle);
        // A hold whose task ended with success before the key came up.
        assert!(hold.press());
        hold.finish(None);
        assert_eq!(hold.state, State::Idle);
        assert!(!hold.release(), "no release signal after the task ended");
    }
}
