//! Push to talk: the boundary to voice capture and the states the window
//! shows. The capture itself (microphone, speech-to-text through the brain)
//! is milestone M1, built separately; until it lands [`Unavailable`] stands
//! in and records nothing.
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

/// No voice capture in this build: nothing is recorded.
pub struct Unavailable;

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Idle,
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
        State::Listening => "Listening... release to send".into(),
        State::Transcribing => "Transcribing...".into(),
        State::Heard(text) => format!("Heard: {text}"),
        State::Failed(why) => format!("Push to talk: {why}"),
    }
}

/// One hold of push to talk.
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
}
