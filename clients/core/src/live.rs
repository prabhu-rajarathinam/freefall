//! Live mode (README: "Live mode"): one always-on realtime session (voice +
//! screen) on the open connection.
//!
//! Everything that decides something is here and unit-tested on any OS:
//!
//! - [`LiveSession`] is the wire state of the open session's Live run, driven
//!   by the brain's `live.state` events (`live.start` sent, `live.state on`
//!   with the frame rate the brain asks for, `live.state off` with or without
//!   the error that ended it).
//! - [`LiveControls`] are the stop and mute switches the UI holds: Stop, Esc
//!   twice, the Live toggle, a mode change and quit all end Live at once.
//! - [`LiveUi`] is what the window shows: Off, Connecting, Live, Muted,
//!   Stopped, the latest transcripts and who is speaking. It is pure: the
//!   window applies the updates the worker reports and reads the headline,
//!   body and button text back.
//!
//! The client sends microphone audio continuously as `AudioIn` frames while
//! Live is on (the same 24 kHz PCM16 mono 30 ms chunks as push to talk), sends
//! screen frames at the brain's requested rate, plays `VoiceOut` frames only
//! while Live is on and clears them on barge-in (`live.activity` with
//! `interrupted`) or as soon as Live ends.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::protocol::{LiveActivity, LiveSpeaker, LiveState, LiveTranscript};

/// The default Live model (README: Live mode); also what the app sends when no
/// other Live provider is chosen in Settings.
pub const DEFAULT_PROVIDER: &str = "gemini-live:gemini-live-1";
/// The PCM rate of `AudioIn` and `VoiceOut` (PCM16, mono).
pub const AUDIO_RATE: u32 = 24_000;
/// Frames per second when the brain's `live.state` does not name a rate.
pub const DEFAULT_FPS: f64 = 1.0;
/// The slowest and fastest frame rates a brain can ask for here. A rate of 0
/// or a wild value never stops frames forever or floods the connection.
pub const MIN_FPS: f64 = 0.1;
pub const MAX_FPS: f64 = 10.0;
/// The longest visible transcript line in the window.
pub const MAX_LINE_CHARS: usize = 120;

/// The frame rate to send frames at for the brain's `fps`: the default when
/// absent or not a positive number, clamped to [`MIN_FPS`]..=[`MAX_FPS`].
pub fn fps(requested: Option<f64>) -> f64 {
    match requested {
        Some(f) if f.is_finite() && f > 0.0 => f.clamp(MIN_FPS, MAX_FPS),
        _ => DEFAULT_FPS,
    }
}

/// Time between two screen frames at `fps`.
pub fn frame_interval(fps: f64) -> Duration {
    let fps = if fps.is_finite() && fps > 0.0 {
        fps.clamp(MIN_FPS, MAX_FPS)
    } else {
        DEFAULT_FPS
    };
    Duration::from_secs_f64(1.0 / fps)
}

/// Stop and mute switches of a running Live session. Cloning shares them:
/// the window thread sets them and the session worker reads them between
/// brain messages (every few milliseconds).
#[derive(Debug, Clone, Default)]
pub struct LiveControls {
    stop: Arc<AtomicBool>,
    muted: Arc<AtomicBool>,
}

impl LiveControls {
    pub fn new() -> Self {
        Self::default()
    }
    /// End Live now (the toggle turned off, Stop, mode change, window close).
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }
    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }
    /// Stop sending microphone audio; the session stays on and the agent's
    /// voice keeps playing.
    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::SeqCst);
    }
    pub fn muted(&self) -> bool {
        self.muted.load(Ordering::SeqCst)
    }
}

/// The state of Live on an open client session.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveSession {
    /// `live.start` was sent and no answer settled it yet.
    pub wanted: bool,
    /// The brain confirmed `live.state on` and has not ended it since.
    pub on: bool,
    /// The Live model the brain reported.
    pub provider: Option<String>,
    /// Frames per second the brain asks for while Live is on.
    pub fps: f64,
    /// PCM rate of `VoiceOut` (the brain's 24 kHz).
    pub audio_rate: u32,
    /// Why Live did not start or ended, from `live.state`.
    pub error: Option<String>,
}

impl Default for LiveSession {
    fn default() -> Self {
        LiveSession {
            wanted: false,
            on: false,
            provider: None,
            fps: DEFAULT_FPS,
            audio_rate: AUDIO_RATE,
            error: None,
        }
    }
}

impl LiveSession {
    /// Apply one brain `live.state`.
    pub fn apply(&mut self, state: &LiveState) {
        self.wanted = false;
        self.provider = state.provider.clone().or_else(|| self.provider.take());
        if state.on {
            self.on = true;
            self.fps = fps(state.fps);
            if let Some(rate) = state.audio_rate.filter(|r| *r > 0) {
                self.audio_rate = rate;
            }
            self.error = None;
        } else {
            self.on = false;
            self.error = state.error.clone();
        }
    }

    /// The local end of Live: nothing more is played or sent.
    pub fn reset(&mut self) {
        self.wanted = false;
        self.on = false;
    }
}

/// One Live update from the brain, handed to the UI as it arrives.
#[derive(Debug, Clone, PartialEq)]
pub enum LiveUpdate {
    State(LiveState),
    Transcript(LiveTranscript),
    Activity(LiveActivity),
}

/// What the Live switch and status show.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LivePhase {
    /// Never started (or the last start never reached Connecting).
    #[default]
    Off,
    /// `live.start` is on its way; the brain has not answered yet.
    Connecting,
    /// Live is on: the microphone streams and the agent's voice may play.
    Live,
    /// Live is on, microphone audio is paused.
    Muted,
    /// Live ended (stopped by the user, the brain, or an error). The reason,
    /// when there is one, is in [`LiveUi::error`].
    Stopped,
}

/// What the window shows of Live. Pure and unit-tested.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveUi {
    phase: LivePhase,
    muted: bool,
    provider: Option<String>,
    fps: f64,
    error: Option<String>,
    speaking: Option<LiveSpeaker>,
    user_text: String,
    agent_text: String,
}

impl Default for LiveUi {
    fn default() -> Self {
        LiveUi {
            phase: LivePhase::Off,
            muted: false,
            provider: None,
            fps: DEFAULT_FPS,
            error: None,
            speaking: None,
            user_text: String::new(),
            agent_text: String::new(),
        }
    }
}

fn clip(text: &str) -> String {
    let line: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= MAX_LINE_CHARS {
        return line;
    }
    let mut out: String = line.chars().take(MAX_LINE_CHARS.saturating_sub(1)).collect();
    out.push('…');
    out
}

impl LiveUi {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn phase(&self) -> LivePhase {
        self.phase
    }
    pub fn muted(&self) -> bool {
        self.muted
    }
    pub fn provider(&self) -> Option<&str> {
        self.provider.as_deref()
    }
    pub fn fps(&self) -> f64 {
        self.fps
    }
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }
    pub fn speaking(&self) -> Option<LiveSpeaker> {
        self.speaking
    }
    pub fn user_text(&self) -> &str {
        &self.user_text
    }
    pub fn agent_text(&self) -> &str {
        &self.agent_text
    }

    /// The switch is on: Connecting, Live or Muted.
    pub fn is_on(&self) -> bool {
        matches!(self.phase, LivePhase::Connecting | LivePhase::Live | LivePhase::Muted)
    }

    /// The Live toggle turned on (or a start was asked for). Returns false
    /// when Live was already on. The new session forgets the last one's words.
    pub fn start(&mut self) -> bool {
        if self.is_on() {
            return false;
        }
        self.phase = LivePhase::Connecting;
        self.error = None;
        self.speaking = None;
        self.user_text.clear();
        self.agent_text.clear();
        self.muted = false;
        true
    }

    /// Live was refused before anything was sent (no key, a provider this app
    /// does not offer, voice kept local): stay off, show why.
    pub fn refuse(&mut self, why: impl Into<String>) {
        self.phase = LivePhase::Stopped;
        self.speaking = None;
        self.error = Some(why.into());
    }

    /// Live was turned off (toggle, Stop, Esc twice, mode change, window close).
    /// Does nothing when Live is already off; an off Live stays off.
    pub fn stop(&mut self) {
        if !self.is_on() {
            return;
        }
        self.phase = LivePhase::Stopped;
        self.speaking = None;
        self.muted = false;
    }

    /// The session worker finished. A run still marked on is Stopped now; a
    /// failure with no earlier error from `live.state` shows `error`.
    pub fn finished(&mut self, error: Option<&str>) {
        if self.is_on() {
            self.phase = LivePhase::Stopped;
        }
        self.speaking = None;
        self.muted = false;
        if let Some(e) = error.map(str::trim).filter(|e| !e.is_empty())
            && self.error.is_none()
        {
            self.error = Some(e.to_string());
        }
    }

    /// The mute button: only while Live is on.
    pub fn set_muted(&mut self, muted: bool) {
        match self.phase {
            LivePhase::Live | LivePhase::Muted => {
                self.muted = muted;
                self.phase = if muted { LivePhase::Muted } else { LivePhase::Live };
            }
            _ => {}
        }
    }

    /// Apply one brain update. Updates that arrive after Live was stopped are
    /// ignored so a late frame can never turn the switch back on.
    pub fn apply(&mut self, update: &LiveUpdate) {
        match update {
            LiveUpdate::State(s) => {
                if s.on {
                    // Only a start we asked for (Connecting) or a Live session
                    // already on can be confirmed; a stray on never revives a
                    // stopped one.
                    if self.phase == LivePhase::Connecting
                        || self.phase == LivePhase::Live
                        || self.phase == LivePhase::Muted
                    {
                        self.provider = s.provider.clone();
                        self.fps = fps(s.fps);
                        self.error = None;
                        self.phase = if self.muted { LivePhase::Muted } else { LivePhase::Live };
                    }
                } else {
                    if self.is_on() {
                        self.phase = LivePhase::Stopped;
                    }
                    if s.error.is_some() {
                        self.phase = LivePhase::Stopped;
                    }
                    if let Some(p) = &s.provider {
                        self.provider = Some(p.clone());
                    }
                    self.error = s.error.clone();
                    self.speaking = None;
                    self.muted = false;
                }
            }
            LiveUpdate::Transcript(t) => match t.role {
                LiveSpeaker::User => self.user_text = t.text.clone(),
                LiveSpeaker::Agent => self.agent_text = t.text.clone(),
            },
            LiveUpdate::Activity(a) => match a.who {
                LiveSpeaker::User => {
                    if a.active {
                        self.speaking = Some(LiveSpeaker::User);
                    } else if self.speaking == Some(LiveSpeaker::User) {
                        self.speaking = None;
                    }
                }
                LiveSpeaker::Agent => {
                    if a.interrupted == Some(true) {
                        // The brain discarded the partial reply on barge-in
                        // (and flushed its audio); the words go with it.
                        self.agent_text.clear();
                        if self.speaking != Some(LiveSpeaker::User) {
                            self.speaking = None;
                        }
                    } else if a.active {
                        self.speaking = Some(LiveSpeaker::Agent);
                    } else if self.speaking == Some(LiveSpeaker::Agent) {
                        self.speaking = None;
                    }
                }
            },
        }
    }

    /// The toggle button's text.
    pub fn button(&self) -> &'static str {
        if self.is_on() { "Stop Live" } else { "Start Live" }
    }

    /// The state line: Off, Connecting, Live, Muted or Stopped. Why it
    /// stopped, when known, is the first thing in [`LiveUi::body`].
    pub fn headline(&self) -> String {
        let detail = || {
            let model = self
                .provider
                .as_deref()
                .and_then(|p| p.rsplit(':').next())
                .filter(|m| !m.is_empty())
                .unwrap_or("live");
            let rate = if self.fps >= 1.0 {
                format!("{}", self.fps.round() as i64)
            } else {
                format!("{}", (self.fps * 10.0).round() / 10.0)
            };
            format!("{model} · {rate} fps")
        };
        match self.phase {
            LivePhase::Off => "Live off".into(),
            LivePhase::Connecting => "Connecting...".into(),
            LivePhase::Live => format!("Live: {}", detail()),
            LivePhase::Muted => format!("Muted: {}", detail()),
            LivePhase::Stopped => "Stopped".into(),
        }
    }

    /// The second line: who is speaking and the latest things said.
    pub fn body(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        match self.phase {
            LivePhase::Off => parts.push("Talk while it watches and acts.".into()),
            LivePhase::Connecting => parts.push("Starting the Live model...".into()),
            LivePhase::Muted => parts.push("Microphone muted.".into()),
            LivePhase::Stopped => {
                if let Some(e) = &self.error {
                    parts.push(format!("Live: {}", clip(e)));
                }
            }
            LivePhase::Live => match self.speaking {
                Some(LiveSpeaker::User) => parts.push("Listening...".into()),
                Some(LiveSpeaker::Agent) => parts.push("Agent speaking...".into()),
                None => {}
            },
        }
        if !self.user_text.trim().is_empty() {
            parts.push(format!("You: {}", clip(&self.user_text)));
        }
        if !self.agent_text.trim().is_empty() {
            parts.push(format!("Agent: {}", clip(&self.agent_text)));
        }
        parts.join("  ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(on: bool, provider: &str, fps_v: Option<f64>, error: Option<&str>) -> LiveUpdate {
        LiveUpdate::State(LiveState {
            on,
            provider: Some(provider.into()),
            fps: fps_v,
            audio_rate: Some(AUDIO_RATE),
            error: error.map(str::to_string),
        })
    }

    fn transcript(role: LiveSpeaker, text: &str, is_final: bool) -> LiveUpdate {
        LiveUpdate::Transcript(LiveTranscript {
            role,
            text: text.into(),
            is_final: Some(is_final),
        })
    }

    fn activity(who: LiveSpeaker, active: bool, interrupted: bool) -> LiveUpdate {
        LiveUpdate::Activity(LiveActivity {
            who,
            active,
            interrupted: interrupted.then_some(true),
        })
    }

    #[test]
    fn fps_defaults_and_is_clamped() {
        assert_eq!(fps(None), DEFAULT_FPS);
        assert_eq!(fps(Some(0.0)), DEFAULT_FPS);
        assert_eq!(fps(Some(-1.0)), DEFAULT_FPS);
        assert_eq!(fps(Some(f64::NAN)), DEFAULT_FPS);
        assert_eq!(fps(Some(f64::INFINITY)), DEFAULT_FPS);
        assert_eq!(fps(Some(0.5)), 0.5);
        assert_eq!(fps(Some(0.0001)), MIN_FPS);
        assert_eq!(fps(Some(1000.0)), MAX_FPS);
        assert_eq!(frame_interval(1.0), Duration::from_secs(1));
        assert_eq!(frame_interval(2.0), Duration::from_millis(500));
        assert_eq!(frame_interval(0.0), Duration::from_secs(1));
    }

    #[test]
    fn live_session_follows_live_state() {
        let mut s = LiveSession::default();
        assert!(!s.on && !s.wanted && s.fps == DEFAULT_FPS && s.audio_rate == AUDIO_RATE);
        s.wanted = true;
        s.apply(&LiveState {
            on: true,
            provider: Some("gemini-live:gemini-4-live".into()),
            fps: Some(0.5),
            audio_rate: Some(AUDIO_RATE),
            error: None,
        });
        assert!(s.on && !s.wanted);
        assert_eq!(s.provider.as_deref(), Some("gemini-live:gemini-4-live"));
        assert_eq!((s.fps, s.audio_rate), (0.5, AUDIO_RATE));
        // An ended session keeps the provider and says why.
        s.apply(&LiveState {
            on: false,
            provider: None,
            fps: None,
            audio_rate: None,
            error: Some("no Gemini API key".into()),
        });
        assert!(!s.on && s.error.as_deref() == Some("no Gemini API key"));
        assert_eq!(s.provider.as_deref(), Some("gemini-live:gemini-4-live"));
        // A missing state.fps keeps the default; a bad rate is not used.
        s.apply(&LiveState {
            on: true,
            provider: None,
            fps: Some(f64::NAN),
            audio_rate: Some(0),
            error: None,
        });
        assert_eq!((s.fps, s.audio_rate), (DEFAULT_FPS, AUDIO_RATE));
        assert!(s.error.is_none());
    }

    #[test]
    fn controls_are_shared_between_the_window_and_the_worker() {
        let c = LiveControls::new();
        assert!(!c.stopped() && !c.muted());
        let worker = c.clone();
        c.set_muted(true);
        assert!(worker.muted());
        c.stop();
        assert!(worker.stopped());
        worker.set_muted(false);
        assert!(!c.muted());
    }

    #[test]
    fn live_ui_walks_off_connecting_live_muted_stopped() {
        let mut ui = LiveUi::new();
        assert_eq!(ui.phase(), LivePhase::Off);
        assert_eq!(ui.button(), "Start Live");
        assert_eq!(ui.headline(), "Live off");
        assert!(ui.body().contains("Talk while it watches"));
        assert!(!ui.is_on());

        assert!(ui.start());
        assert!(!ui.start(), "a second start while connecting does nothing");
        assert_eq!(ui.phase(), LivePhase::Connecting);
        assert_eq!(ui.headline(), "Connecting...");
        assert_eq!(ui.button(), "Stop Live");

        ui.apply(&state(true, "gemini-live:gemini-4-live", Some(1.0), None));
        assert_eq!(ui.phase(), LivePhase::Live);
        assert_eq!(ui.headline(), "Live: gemini-4-live · 1 fps");
        assert_eq!(ui.button(), "Stop Live");

        // Mute only matters while on.
        ui.set_muted(true);
        assert_eq!(ui.phase(), LivePhase::Muted);
        assert!(ui.muted());
        assert!(ui.headline().starts_with("Muted: "));
        assert!(ui.body().starts_with("Microphone muted."));
        // A repeated on state keeps the muted state.
        ui.apply(&state(true, "gemini-live:gemini-4-live", Some(0.5), None));
        assert_eq!(ui.phase(), LivePhase::Muted);
        assert_eq!(ui.headline(), "Muted: gemini-4-live · 0.5 fps");
        ui.set_muted(false);
        assert_eq!(ui.phase(), LivePhase::Live);

        ui.stop();
        assert_eq!(ui.phase(), LivePhase::Stopped);
        assert_eq!(ui.headline(), "Stopped");
        assert_eq!(ui.button(), "Start Live");
        assert!(!ui.is_on());
    }

    #[test]
    fn live_ui_shows_transcripts_activity_and_barge_in() {
        let mut ui = LiveUi::new();
        ui.start();
        ui.apply(&state(true, "fake:fixture", Some(1.0), None));
        ui.apply(&activity(LiveSpeaker::User, true, false));
        assert_eq!(ui.speaking(), Some(LiveSpeaker::User));
        assert_eq!(ui.body(), "Listening...");
        ui.apply(&transcript(LiveSpeaker::User, "open the search", false));
        ui.apply(&transcript(LiveSpeaker::User, "open the search field", true));
        assert_eq!(ui.user_text(), "open the search field");
        assert!(ui.body().contains("Listening...") && ui.body().contains("You: open the search field"));
        ui.apply(&activity(LiveSpeaker::User, false, false));
        assert_eq!(ui.speaking(), None);

        ui.apply(&activity(LiveSpeaker::Agent, true, false));
        ui.apply(&transcript(LiveSpeaker::Agent, "Opening the", false));
        assert!(ui.body().contains("Agent speaking...") && ui.body().contains("Agent: Opening the"));
        // Barge-in: the partial reply is dropped.
        ui.apply(&activity(LiveSpeaker::Agent, false, true));
        assert_eq!(ui.agent_text(), "");
        assert_eq!(ui.speaking(), None);
        assert!(!ui.body().contains("Agent:"));

        ui.apply(&transcript(LiveSpeaker::Agent, "Opening the search field.", true));
        ui.apply(&activity(LiveSpeaker::Agent, false, false));
        assert!(ui.body().contains("Agent: Opening the search field."));
        assert_eq!(ui.phase(), LivePhase::Live);
    }

    #[test]
    fn live_ui_errors_stop_and_late_events_never_revive_it() {
        let mut ui = LiveUi::new();
        ui.start();
        ui.apply(&state(
            false,
            "gemini-live:gemini-live-1",
            None,
            Some("no Gemini API key (set GEMINI_API_KEY)"),
        ));
        assert_eq!(ui.phase(), LivePhase::Stopped);
        assert_eq!(ui.headline(), "Stopped");
        assert!(ui.body().contains("Live: no Gemini API key (set GEMINI_API_KEY)"));
        // A late `on` after the refusal is ignored.
        ui.apply(&state(true, "gemini-live:gemini-live-1", Some(1.0), None));
        assert_eq!(ui.phase(), LivePhase::Stopped);
        assert!(!ui.is_on());

        // Stopped by the user: a late transcript is harmless, a late `on` is ignored.
        assert!(ui.start());
        ui.apply(&state(true, "fake:fixture", Some(1.0), None));
        ui.stop();
        assert_eq!(ui.phase(), LivePhase::Stopped);
        ui.apply(&transcript(LiveSpeaker::User, "late words", false));
        ui.apply(&state(true, "fake:fixture", Some(1.0), None));
        assert_eq!(ui.phase(), LivePhase::Stopped);
        // Stop while already stopped or off does nothing.
        ui.stop();
        assert_eq!(ui.phase(), LivePhase::Stopped);
        let mut fresh = LiveUi::new();
        fresh.stop();
        assert_eq!(fresh.phase(), LivePhase::Off);
        fresh.set_muted(true);
        assert!(!fresh.muted(), "mute is off unless Live is on");
    }

    #[test]
    fn refuse_and_finished_report_the_reason_and_clip_long_lines() {
        let mut ui = LiveUi::new();
        ui.refuse("Live needs GEMINI_API_KEY (for gemini-live:gemini-live-1). Save it in Settings.");
        assert_eq!(ui.phase(), LivePhase::Stopped);
        assert_eq!(ui.button(), "Start Live");
        assert_eq!(ui.headline(), "Stopped");
        assert!(ui.body().contains("Live needs GEMINI_API_KEY"));

        // Starting again clears the error; a failure after start shows it once.
        assert!(ui.start());
        assert!(ui.error().is_none());
        assert_eq!(ui.phase(), LivePhase::Connecting);
        ui.finished(Some("the brain closed the session"));
        assert_eq!(ui.phase(), LivePhase::Stopped);
        assert_eq!(ui.error(), Some("the brain closed the session"));
        assert_eq!(ui.headline(), "Stopped");
        assert!(ui.body().contains("the brain closed the session"));
        // A live.state error is kept over the generic finish error.
        assert!(ui.start());
        ui.apply(&state(false, "fake:fixture", None, Some("live session closed")));
        ui.finished(Some("task stopped"));
        assert_eq!(ui.error(), Some("live session closed"));
        ui.finished(None);
        assert_eq!(ui.phase(), LivePhase::Stopped);

        // The visible lines are one line each and bounded.
        let long = "word ".repeat(80);
        let mut ui = LiveUi::new();
        ui.start();
        ui.apply(&state(true, "fake:fixture", Some(2.0), None));
        ui.apply(&transcript(LiveSpeaker::User, &long, true));
        assert!(ui.body().chars().count() < long.chars().count() + 40);
        assert!(!ui.body().contains('\n'));
        assert!(ui.user_text().contains("word word"));
    }
}
