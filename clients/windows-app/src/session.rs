//! One task (typed, or spoken with push to talk), run through the shared
//! client stack.
//!
//! The run is the CLI's (`runner::run_with_output`), on a worker thread: the
//! same arguments and checks, the same consent gate before the first frame
//! (its questions shown as dialogs by the window), the same session with the
//! Windows backends. Brain confirmations come to the window as
//! [`Event::Confirm`]; it shows the dialog and answers, and no answer before
//! the brain's countdown runs out (or a lost reply) is no. When the user
//! turned safety confirmations off, the owner-started brain is told
//! `confirmations: false`; an unverified brain keeps them on. Stop in the
//! window or the tray is Esc twice: the session stops everything and lets go
//! of anything it holds.
//!
//! A spoken task adds two hooks the window drives: the microphone
//! (`freefall_windows::win::audio::start` on Windows, after the recipients
//! accepted; the runner refuses `--voice` with a clear error when there is
//! none) and "press Enter" ([`Release::wait`]): the window signals it when
//! the button or hotkey is let go, and Stop signals it too, so the worker
//! never waits for a release that will not come.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use freefall_client_core::backend::Backends;
use freefall_client_core::consent::Gate;
use freefall_client_core::ink::DrawUpdate;
use freefall_client_core::live::{LiveControls, LiveUpdate};
use freefall_client_core::privacy::TargetBinding;
use freefall_client_core::protocol::{ConfirmRequest, Mode};
use freefall_client_core::runner::{
    self, Args, FAKE_TARGET, LiveListener, LiveRunHooks, MicStart, RunHooks, VoiceStart, WaitEnter,
};
use freefall_client_core::session::{ConfirmAsk, UserMonitor};
use freefall_client_core::{fakes, safety::UserEvent};

use crate::confirm;
use crate::mode::{self, Ask};

/// What the worker reports to the window.
#[derive(Debug)]
pub enum Event {
    /// A line of the run: consent, sharing, results, replies, log.
    Line(String),
    /// The brain asks the user to confirm an action. The window shows it and
    /// answers through `reply`: true approves, false denies. No answer before
    /// the countdown, a closed dialog or a dropped `reply` all deny.
    /// `since` is when the worker's countdown wait began: the dialog measures
    /// its countdown and its Yes button from this instant, not from when the
    /// dialog appeared, so Yes is never offered after the worker answered no.
    Confirm {
        request: ConfirmRequest,
        reply: Sender<bool>,
        since: Instant,
    },
    /// A drawing change for the overlay (parsed ink with its frame mapping,
    /// or clear when the task ends, is stopped, or the brain clears). Only
    /// when the request has `overlay` set.
    Draw(DrawUpdate),
    /// Live mode news from the brain (`live.state`, `live.transcript`,
    /// `live.activity`), in arrival order, before the run ends. Only for a
    /// Live request.
    Live(LiveUpdate),
    /// The run ended: Ok, or why not.
    Finished { mode: Mode, result: Result<(), String> },
}

/// Shows a consent question and returns the answer (see [`mode::answer`]).
/// Called on the worker thread; it may block until the user answers.
pub type AskFn = Box<dyn FnMut(Ask, &str) -> Option<String> + Send>;
/// Wakes the window after an event was sent.
pub type Notify = Arc<dyn Fn() + Send + Sync>;
/// Starts the OS user-input monitor (Esc twice, takeover). Called once, on
/// the worker, when the session first polls it (after the consent dialogs).
pub type StartMonitor = Box<dyn FnOnce() -> Result<UserMonitor, String>>;

/// Builds the microphone hook on the worker thread. Send, so a [`Prepare`]
/// closure can carry it across threads; the hook itself need not be Send.
pub type MicFactory = Box<dyn FnOnce() -> MicStart + Send>;

/// The backends of one run, built on the worker thread.
pub struct Prepared {
    pub backends: Backends,
    pub target: TargetBinding,
    pub monitor: Option<StartMonitor>,
    /// The microphone hook for a spoken task. None: the platform's own
    /// (`freefall_windows::win::audio::start` on Windows, nothing on other
    /// OSes, where `--voice` is refused with a clear error). Tests put a
    /// fake recording here.
    pub mic: Option<MicFactory>,
    /// Blocks until the user releases push to talk. None: the window's
    /// release signal (or Stop). Tests may supply their own.
    pub enter: Option<WaitEnter>,
    /// The speaker for Live mode's agent voice. None: the platform's own
    /// (`freefall_windows::win::audio_out::Speaker` on Windows, nothing on
    /// other OSes, where Live plays no voice). Tests put a fake sink here.
    pub voice: Option<VoiceStart>,
}

pub type Prepare = Box<dyn FnOnce(&Args) -> Result<Prepared, String> + Send>;

/// What a task asks the brain: typed text, speech recorded by the microphone
/// that the brain transcribes, or Live mode (one always-on voice + screen
/// session on the same runner and session stack).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestKind {
    Text,
    Voice,
    Live,
}

#[derive(Debug, Clone)]
pub struct Request {
    pub brain_url: String,
    pub owner_token: Option<String>,
    pub mode: Mode,
    pub kind: RequestKind,
    /// The typed request; ignored for [`RequestKind::Voice`].
    pub text: String,
    pub private_app: Option<String>,
    pub seconds: u64,
    /// The fake backends: the fixture frame, nothing on this computer.
    pub fake: bool,
    /// Where accepted recipients are kept (`~/.freefall/client-consent.json`).
    pub consent_file: Option<PathBuf>,
    /// The user's "Safety confirmations" setting. Off sends
    /// `confirmations: false` to the brain the app started, and only that
    /// brain (see [`confirmations_field`]).
    pub confirmations: bool,
    /// Drive remembered from Setup (`Settings::allow_drive`): the app answers
    /// the runner's Drive question with the word `drive` itself, without the
    /// typed-word dialog ([`mode::remembered`]). Off: every Drive run asks.
    pub allow_drive: bool,
    /// The app's overlay window exists: the session advertises the `draw`
    /// capability and sends [`Event::Draw`] updates to the window. Off: draw
    /// lines and `ink.draw` events are no-ops.
    pub overlay: bool,
    /// Live mode: the provider spec sent in `live.start` (None: the brain's
    /// own `live_provider`).
    pub live_provider: Option<String>,
    /// Live mode: ask for the agent's voice (`live.start` `speak`; the
    /// "Speak replies" setting). Off: transcripts only.
    pub speak: bool,
    /// Live mode's stop and mute switches; the window keeps a clone.
    pub live: LiveControls,
    /// Live mode: a flag the window's HUD shares with the Live speaker. The
    /// Windows speaker keeps it true while non-silent agent voice is queued
    /// or playing and false when it runs dry, is cleared or stops. None:
    /// nothing to track (plain tasks, tests, non-Windows).
    pub live_voice: Option<Arc<AtomicBool>>,
}

/// `confirmations` for session.create: false only when the user turned
/// safety confirmations off and the brain is the app's own (it proved the
/// owner token, so only it honours false). An unverified brain keeps them
/// on, so nothing is sent for it. Quit and close shortcuts always ask.
pub fn confirmations_field(setting: bool, owner_started: bool) -> Option<bool> {
    (!setting && owner_started).then_some(false)
}

/// The CLI's arguments for `req`, checked by the CLI's own parser. A spoken
/// task passes `--voice` instead of `--text`; the parser takes exactly one
/// request.
pub fn args(req: &Request) -> Result<Args, String> {
    mode::available(req.mode, req.private_app.as_deref())?;
    let mut v: Vec<String> = vec![
        "--brain".into(),
        req.brain_url.clone(),
        "--mode".into(),
        req.mode.as_str().into(),
    ];
    match req.kind {
        RequestKind::Text => v.extend(["--text".into(), req.text.clone()]),
        RequestKind::Voice => v.push("--voice".into()),
        RequestKind::Live => {
            v.push("--live".into());
            // The CLI refuses --live-provider and --speak without --live;
            // they go before --seconds like every other option.
            if let Some(spec) = &req.live_provider {
                v.extend(["--live-provider".to_string(), spec.clone()]);
            }
            if req.speak {
                v.push("--speak".into());
            }
        }
    }
    v.extend(["--seconds".into(), req.seconds.to_string()]);
    if let Some(app) = &req.private_app {
        v.extend(["--private".to_string(), app.clone()]);
    }
    if req.fake {
        v.push("--fake".into());
    }
    runner::parse_args(&v).map_err(|e| e.lines().next().unwrap_or_default().to_string())
}

/// The fake backends (any OS); the microphone hook is the platform's own.
pub fn fake_prepare() -> Prepare {
    Box::new(|a: &Args| Ok(fake_prepared(a)))
}

fn fake_prepared(a: &Args) -> Prepared {
    Prepared {
        backends: fakes::backends(a.private.as_ref().map(|_| FAKE_TARGET)).0,
        target: FAKE_TARGET,
        monitor: None,
        mic: None,
        enter: None,
        voice: None,
    }
}

/// The real Windows backends, as `freefall-windows` builds them.
#[cfg(windows)]
pub fn windows_prepare() -> Prepare {
    use freefall_windows::win;
    Box::new(|a: &Args| {
        win::init()?;
        let target = a.private.as_deref().map(win::find_target).transpose()?;
        let backends = win::backends(target, a.mode == Mode::Background)?;
        Ok(Prepared {
            backends,
            target: target.unwrap_or(FAKE_TARGET),
            monitor: Some(Box::new(|| {
                let monitor = win::monitor::Monitor::start()?;
                Ok(Box::new(move || monitor.drain()) as UserMonitor)
            })),
            mic: None,
            enter: None,
            voice: None,
        })
    })
}

/// What is shared, said once the user accepted.
pub fn sharing_line(a: &Args) -> String {
    let what = match &a.private {
        Some(name) => format!("only the windows of {name} (Private mode)"),
        None => "your full screen (display 1)".into(),
    };
    format!(
        "Freefall is sharing {what} with the brain at {} until this task ends. Windows draws a yellow border \
         around what is shared. Press Esc twice, or Stop in the window or the tray, to stop everything. Esc \
         twice may not reach Freefall while a window running as administrator has focus; use Stop then.",
        a.brain
    )
}

/// The window's "released" signal to the runner's press-Enter wait. Sticky:
/// a release that arrives before the runner reaches its wait (a consent
/// dialog is still open, or the brain is slow) is remembered, so the wait
/// returns at once and the recording stops as soon as the runner starts it.
#[derive(Clone, Default)]
pub struct Release {
    state: Arc<(Mutex<bool>, Condvar)>,
}

impl Release {
    pub fn new() -> Self {
        Self::default()
    }

    /// Let the wait return. Idempotent; may be called before [`wait`](Self::wait).
    pub fn signal(&self) {
        let (lock, cv) = &*self.state;
        let mut released = lock.lock().unwrap_or_else(|e| e.into_inner());
        *released = true;
        cv.notify_all();
    }

    pub fn signalled(&self) -> bool {
        *self.state.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Block until [`signal`](Self::signal), or return at once when it was
    /// already signalled.
    pub fn wait(&self) -> Result<(), String> {
        let (lock, cv) = &*self.state;
        let mut released = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !*released {
            released = cv.wait(released).unwrap_or_else(|e| e.into_inner());
        }
        Ok(())
    }
}

/// A task running on its worker thread.
pub struct Running {
    pub mode: Mode,
    stop: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    /// The spoken task's press-Enter wait; release ends the recording.
    release: Release,
    /// A Live run's switches (None for every other task): Stop and the Live
    /// toggle end it, the mute button pauses the microphone.
    live: Option<LiveControls>,
    handle: Option<JoinHandle<()>>,
}

impl Running {
    /// Stop everything, as Esc twice does. Also ends a push-to-talk wait, so
    /// a spoken task never leaves the worker waiting for a release.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.release.signal();
        if let Some(live) = &self.live {
            live.stop();
        }
    }

    /// This run is Live mode.
    pub fn is_live(&self) -> bool {
        self.live.is_some()
    }

    /// Pause or resume microphone audio of a Live run.
    pub fn set_muted(&self, muted: bool) {
        if let Some(live) = &self.live {
            live.set_muted(muted);
        }
    }

    /// The push-to-talk button or hotkey was released: let the recording
    /// finish. Remembered if the runner is not listening yet.
    pub fn release(&self) {
        self.release.signal();
    }

    pub fn finished(&self) -> bool {
        self.done.load(Ordering::SeqCst)
    }

    /// Stop and wait up to `wait` for the session to let go of its input.
    pub fn stop_and_wait(mut self, wait: Duration) -> bool {
        self.stop();
        let start = Instant::now();
        while !self.finished() && start.elapsed() < wait {
            std::thread::sleep(Duration::from_millis(20));
        }
        if self.finished()
            && let Some(h) = self.handle.take()
        {
            let _ = h.join();
        }
        self.finished()
    }
}

/// Start `req` on a worker thread. Events go to `events`, then `notify`.
pub fn start(
    req: Request,
    prepare: Prepare,
    ask: AskFn,
    events: Sender<Event>,
    notify: Notify,
) -> Result<Running, String> {
    let a = args(&req)?;
    let stop = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicBool::new(false));
    let (worker_stop, worker_done) = (stop.clone(), done.clone());
    let release = Release::new();
    let worker_release = release.clone();
    let mode = req.mode;
    let live = (req.kind == RequestKind::Live).then(|| req.live.clone());
    let handle = std::thread::Builder::new()
        .name("freefall-task".into())
        .spawn(move || {
            let send = {
                let events = events.clone();
                let notify = notify.clone();
                move |e: Event| {
                    let _ = events.send(e);
                    notify();
                }
            };
            let result = run(&a, req, prepare, ask, worker_stop, worker_release, &send);
            worker_done.store(true, Ordering::SeqCst);
            send(Event::Finished { mode, result });
        })
        .map_err(|e| format!("cannot start the task: {e}"))?;
    Ok(Running {
        mode,
        stop,
        done,
        release,
        live,
        handle: Some(handle),
    })
}

/// The platform's microphone hook for `--voice`. On Windows the real WASAPI
/// capture, opened only once the runner reaches it (after the recipients
/// accepted and the first frame went out).
#[cfg(windows)]
fn default_mic() -> Option<MicStart> {
    Some(Box::new(freefall_windows::win::audio::start))
}

/// Other OSes have no microphone backend: the runner refuses `--voice` with
/// its clear "microphone is not available in this client" error.
#[cfg(not(windows))]
fn default_mic() -> Option<MicStart> {
    None
}

/// The platform's speaker for Live mode's agent voice (asked for with
/// `--speak`): WASAPI shared-mode playback to the default render device.
#[cfg(windows)]
fn default_voice(playing: Option<Arc<AtomicBool>>) -> Option<VoiceStart> {
    Some(Box::new(move || {
        let speaker = match playing {
            Some(flag) => freefall_windows::win::audio_out::Speaker::start_tracked(flag)?,
            None => freefall_windows::win::audio_out::Speaker::start()?,
        };
        Ok(Box::new(speaker) as Box<dyn freefall_client_core::session::VoiceSink>)
    }))
}

/// Other OSes have no speaker backend: the brain's `VoiceOut` frames are
/// dropped (transcripts still arrive).
#[cfg(not(windows))]
fn default_voice(_playing: Option<Arc<AtomicBool>>) -> Option<VoiceStart> {
    None
}

fn run(
    a: &Args,
    req: Request,
    prepare: Prepare,
    mut ask: AskFn,
    stop: Arc<AtomicBool>,
    release: Release,
    send: &(impl Fn(Event) + Clone + Send + 'static),
) -> Result<(), String> {
    let Prepared {
        backends,
        target,
        monitor,
        mic,
        enter,
        voice,
    } = prepare(a)?;
    // The remembered Drive opt-in (typed once in Setup) answers the gate's
    // Drive question here, with the word `drive`: the core gate still checks
    // it and still refuses anything else; the recipients question is always
    // asked. With the opt-in off, the dialog asks for the word every run.
    let allow_drive = req.allow_drive;
    let gate = Gate::new(
        req.consent_file.clone(),
        false,
        Box::new(move |q: &str| {
            let kind = Ask::of(q);
            match mode::remembered(kind, allow_drive) {
                Some(answer) => Some(answer),
                None => ask(kind, q),
            }
        }),
    )
    .sharing(sharing_line(a));
    // The brain's confirmations go to the window, which shows the dialog and
    // answers on `reply`. As in the dialog itself: no answer before the
    // countdown, a dropped reply or a zero countdown all mean no.
    let confirm_send = send.clone();
    let ask_confirm: ConfirmAsk = Box::new(move |r: &ConfirmRequest| {
        let wait = confirm::timeout_s(r.countdown_s);
        if wait.is_zero() {
            return false;
        }
        let (tx, rx) = mpsc::channel();
        // The worker's clock starts before the event is sent, so the dialog's
        // deadline (since + wait) is never later than this recv_timeout's.
        let since = Instant::now();
        confirm_send(Event::Confirm {
            request: r.clone(),
            reply: tx,
            since,
        });
        rx.recv_timeout(wait).unwrap_or(false)
    });
    let confirmations = confirmations_field(req.confirmations, req.owner_token.is_some());
    // The overlay's sink: every drawing change goes to the window thread.
    let draw = req.overlay.then(|| {
        let send = send.clone();
        Box::new(move |update: DrawUpdate| send(Event::Draw(update))) as freefall_client_core::session::DrawSink
    });
    // Release to send: the window signals it on release, and Stop signals it
    // too so the worker never waits forever. The wait runs in the runner's
    // Enter thread, which holds this clone of the release.
    let enter_release = release.clone();
    // Live mode hooks: the microphone streams continuously (WASAPI here, a
    // fake in tests; the same hook as push to talk), the speaker plays the
    // agent's voice only when "Speak replies" is on, and every brain update
    // goes to the window as Event::Live. Other requests keep the plain hooks.
    let device = mic.map(|make| make()).or_else(default_mic);
    let is_live = req.kind == RequestKind::Live;
    let (voice_mic, live, on_live) = if is_live {
        let live = LiveRunHooks {
            mic: device,
            voice: if req.speak {
                voice.or_else(|| default_voice(req.live_voice.clone()))
            } else {
                None
            },
            controls: req.live.clone(),
        };
        let send_live = send.clone();
        let listener: LiveListener = Box::new(move |update: &LiveUpdate| send_live(Event::Live(update.clone())));
        (None, Some(live), Some(listener))
    } else {
        (device, None, None)
    };
    let hooks = RunHooks {
        target,
        user_events: stoppable(monitor, stop, send.clone()),
        consent: Some(gate),
        owner_token: req.owner_token.clone(),
        mic: voice_mic,
        // Release to send: the window signals it on release, and Stop
        // signals it too so the worker never waits forever. The wait runs in
        // the runner's Enter thread, which holds this clone of the release.
        enter: Some(enter.unwrap_or_else(|| Box::new(move || enter_release.wait()))),
        confirm: Some(ask_confirm),
        confirmations,
        draw,
        open: desktop_open(),
        live,
        on_live,
    };
    let result = runner::run_with_output(freefall_windows::CLIENT_NAME, a, backends, hooks, |line| {
        send(Event::Line(line))
    });
    // A run can end without a push-to-talk release (Esc twice, a brain error,
    // a monitor that stops the session): signal the release so the Enter
    // thread waiting on it exits instead of staying parked after every run.
    release.signal();
    result
}

/// The Windows shell opener for `open "..."` lines outside Dry-run.
#[cfg(windows)]
fn desktop_open() -> Option<freefall_client_core::session::AppOpener> {
    Some(Box::new(freefall_windows::win::open::open))
}

#[cfg(not(windows))]
fn desktop_open() -> Option<freefall_client_core::session::AppOpener> {
    None
}

/// The session's user monitor: the OS monitor, started on first use, plus
/// Esc twice whenever Stop was pressed. A monitor that cannot start stops the
/// session (fail-safe, as a lost hook thread does).
fn stoppable(start: Option<StartMonitor>, stop: Arc<AtomicBool>, send: impl Fn(Event) + 'static) -> UserMonitor {
    let clock = Instant::now();
    let mut start = start;
    let mut monitor: Option<UserMonitor> = None;
    let mut failed = false;
    Box::new(move || {
        let t = clock.elapsed().as_secs_f64();
        let mut events: Vec<UserEvent> = Vec::new();
        if let Some(f) = start.take() {
            match f() {
                Ok(m) => monitor = Some(m),
                Err(e) => {
                    failed = true;
                    send(Event::Line(format!("cannot watch for Esc twice ({e}); stopping")));
                }
            }
        }
        if let Some(m) = monitor.as_mut() {
            events.extend(m());
        }
        if failed || stop.swap(false, Ordering::SeqCst) {
            events.extend(freefall_windows::hooks::hooks_lost(t));
        }
        events
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use freefall_client_core::protocol::LiveSpeaker;
    use freefall_client_core::session::VoiceSink;
    use std::sync::Mutex;
    use std::sync::mpsc::{Receiver, channel};

    fn request(url: &str, mode: Mode, consent: &str) -> Request {
        let dir = std::env::temp_dir().join(format!("freefall-app-session-{consent}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Request {
            brain_url: url.into(),
            owner_token: None,
            mode,
            kind: RequestKind::Text,
            text: "open the notes".into(),
            private_app: None,
            seconds: 20,
            fake: true,
            consent_file: Some(dir.join("client-consent.json")),
            confirmations: true,
            allow_drive: false,
            overlay: false,
            live_provider: None,
            speak: false,
            live: LiveControls::new(),
            live_voice: None,
        }
    }

    fn live_request(url: &str, consent: &str, provider: &str) -> Request {
        Request {
            kind: RequestKind::Live,
            text: String::new(),
            seconds: 0,
            live_provider: Some(provider.into()),
            speak: true,
            ..request(url, Mode::DryRun, consent)
        }
    }

    fn spoken(url: &str, mode: Mode, consent: &str) -> Request {
        Request {
            kind: RequestKind::Voice,
            text: String::new(),
            ..request(url, mode, consent)
        }
    }

    #[test]
    fn the_request_is_checked_by_the_cli_parser() {
        let mut r = request("ws://127.0.0.1:8765/v1/session", Mode::Background, "args");
        assert!(args(&r).unwrap_err().contains("Private"));
        r.private_app = Some("notepad".into());
        let a = args(&r).unwrap();
        assert_eq!(
            (a.mode, a.private.as_deref(), a.seconds),
            (Mode::Background, Some("notepad"), 20)
        );
        assert_eq!(a.text.as_deref(), Some("open the notes"));
        r.text = "   ".into();
        assert!(args(&r).is_err());
        let a = args(&request("ws://127.0.0.1:8765/v1/session", Mode::Drive, "args2")).unwrap();
        assert!(sharing_line(&a).contains("full screen") && sharing_line(&a).contains("Stop"));
        // A spoken task passes --voice instead of --text; no text is needed.
        let a = args(&spoken("ws://127.0.0.1:8765/v1/session", Mode::DryRun, "args3")).unwrap();
        assert!(a.voice && a.text.is_none() && a.has_request());
        assert_eq!(
            args(&r).unwrap_err(),
            "--text needs a non-empty request",
            "typed tasks are unchanged"
        );
    }

    /// A WebSocket brain on loopback: answers session.created and, when
    /// `finish`, ends the task when the text arrives. Returns what it got.
    fn stub_brain(finish: bool) -> (String, JoinHandle<(bool, usize)>) {
        use freefall_client_core::protocol::{encode, ev};
        use tungstenite::Message;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("ws://{}/v1/session", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            let stream = loop {
                match listener.accept() {
                    Ok((s, _)) => break s,
                    Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
                    Err(_) => return (false, 0),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            let mut frames = 0;
            while let Ok(msg) = ws.read() {
                match msg {
                    Message::Binary(_) => frames += 1,
                    Message::Text(text) => {
                        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
                        let reply = match v["type"].as_str().unwrap_or_default() {
                            ev::SESSION_CREATE => {
                                let created = serde_json::json!({"session": "s_1", "brain": "test",
                                    "provider": "anthropic:claude-sonnet-5", "decider": "local", "stt": "off"});
                                Some(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created))
                            }
                            ev::INPUT_TEXT_APPEND if finish => {
                                let task = serde_json::json!({"task_id": 1, "state": "done", "title": "t"});
                                Some(encode(ev::TASK_UPDATED, Some("s_1"), 1.0, 2, &task))
                            }
                            _ => None,
                        };
                        if let Some(r) = reply {
                            ws.send(Message::text(r)).unwrap();
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            (true, frames)
        });
        (url, handle)
    }

    /// What the voice stub brain received.
    #[derive(Default)]
    struct VoiceGot {
        connected: bool,
        frames: usize,
        audio: Vec<u8>,
        audio_seqs: Vec<u32>,
        order: String,
        kinds: Vec<String>,
        creates: Vec<serde_json::Value>,
    }

    /// A WebSocket brain on loopback that records the audio it receives. On
    /// `input.audio.end` it ends the task titled `title`, or refuses the
    /// request with the brain error `(code, message)`. A typed request is a
    /// test failure: the app must have sent `--voice`.
    fn voice_brain(title: &'static str, error: Option<(&'static str, &'static str)>) -> (String, JoinHandle<VoiceGot>) {
        use freefall_client_core::media::{self, MediaKind};
        use freefall_client_core::protocol::{encode, ev};
        use tungstenite::Message;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("ws://{}/v1/session", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let mut got = VoiceGot::default();
            let deadline = Instant::now() + Duration::from_secs(3);
            let stream = loop {
                match listener.accept() {
                    Ok((s, _)) => break s,
                    Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
                    Err(_) => return got,
                }
            };
            got.connected = true;
            stream.set_nonblocking(false).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            while let Ok(msg) = ws.read() {
                match msg {
                    Message::Binary(bytes) => match media::decode(&bytes).unwrap() {
                        (MediaKind::ScreenFrame, ..) => {
                            got.frames += 1;
                            got.order.push('s');
                        }
                        (MediaKind::AudioIn, _, seq, payload) => {
                            got.audio_seqs.push(seq);
                            got.audio.extend_from_slice(payload);
                            got.order.push('a');
                        }
                        (kind, ..) => panic!("the client sent {kind:?}"),
                    },
                    Message::Text(text) => {
                        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
                        let kind = v["type"].as_str().unwrap_or_default().to_string();
                        if kind == ev::SESSION_CREATE {
                            got.creates.push(v["data"].clone());
                        }
                        let reply = match kind.as_str() {
                            ev::SESSION_CREATE => {
                                let created = serde_json::json!({"session": "s_1", "brain": "test",
                                    "provider": "anthropic:claude-sonnet-5", "decider": "local",
                                    "stt": "openai:whisper-1"});
                                Some(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created))
                            }
                            ev::INPUT_AUDIO_END => {
                                assert_eq!(v["data"], serde_json::json!({}));
                                got.order.push('e');
                                Some(match error {
                                    Some((code, message)) => {
                                        let e = serde_json::json!({"code": code, "message": message});
                                        encode(ev::ERROR, Some("s_1"), 1.0, 2, &e)
                                    }
                                    None => {
                                        let task = serde_json::json!({"task_id": 1, "state": "done", "title": title});
                                        encode(ev::TASK_UPDATED, Some("s_1"), 1.0, 2, &task)
                                    }
                                })
                            }
                            ev::INPUT_TEXT_APPEND => panic!("a spoken task must not send typed text"),
                            _ => None,
                        };
                        got.kinds.push(kind);
                        if let Some(r) = reply {
                            ws.send(Message::text(r)).unwrap();
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            got
        });
        (url, handle)
    }

    /// What [`confirm_brain`] received.
    #[derive(Default)]
    struct ConfirmGot {
        creates: Vec<serde_json::Value>,
        replies: Vec<serde_json::Value>,
    }

    /// A WebSocket brain on loopback: answers `session.created` (with the
    /// owner proof when `owner` is given); after the typed request sends
    /// `confirm.request` (when `confirm_s` is Some) and waits for
    /// `confirm.reply`, then ends the task.
    fn confirm_brain(owner: Option<String>, confirm_s: Option<f64>) -> (String, JoinHandle<ConfirmGot>) {
        use freefall_client_core::protocol::{encode, ev};
        use tungstenite::Message;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("ws://{}/v1/session", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let mut got = ConfirmGot::default();
            let deadline = Instant::now() + Duration::from_secs(3);
            let stream = loop {
                match listener.accept() {
                    Ok((s, _)) => break s,
                    Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
                    Err(_) => return got,
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            let done = |ws: &mut tungstenite::WebSocket<std::net::TcpStream>| {
                let task = serde_json::json!({"task_id": 1, "state": "done", "title": "t"});
                let reply = encode(ev::TASK_UPDATED, Some("s_1"), 1.0, 3, &task);
                ws.send(Message::text(reply)).unwrap();
            };
            while let Ok(msg) = ws.read() {
                let Message::Text(text) = msg else {
                    if matches!(msg, Message::Close(_)) {
                        break;
                    }
                    continue;
                };
                let v: serde_json::Value = serde_json::from_str(&text).unwrap();
                let kind = v["type"].as_str().unwrap_or_default().to_string();
                if kind == ev::SESSION_CREATE {
                    let data = v["data"].clone();
                    got.creates.push(data.clone());
                    let mut created = serde_json::json!({"session": "s_1", "brain": "test",
                        "provider": "anthropic:claude-sonnet-5", "decider": "local", "stt": "off"});
                    if let Some(token) = &owner {
                        let nonce = data["owner_nonce"].as_str().expect("owner nonce");
                        let proof =
                            freefall_client_core::owner::proof(token, freefall_client_core::owner::Role::Brain, nonce);
                        created["owner_proof"] = proof.into();
                    }
                    let reply = encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created);
                    ws.send(Message::text(reply)).unwrap();
                } else if kind == ev::INPUT_TEXT_APPEND {
                    if let Some(countdown_s) = confirm_s {
                        let req = serde_json::json!({"confirm_id": "k1", "cmd_id": "c1",
                            "summary": "press return (send)", "countdown_s": countdown_s});
                        let reply = encode(ev::CONFIRM_REQUEST, Some("s_1"), 0.5, 2, &req);
                        ws.send(Message::text(reply)).unwrap();
                    } else {
                        done(&mut ws);
                    }
                } else if kind == ev::CONFIRM_REPLY {
                    got.replies.push(v["data"].clone());
                    done(&mut ws);
                }
            }
            got
        });
        (url, handle)
    }

    #[test]
    fn a_brain_confirmation_goes_to_the_window_and_its_answer_goes_back() {
        for (answer, approved) in [(true, true), (false, false)] {
            let (url, brain) = confirm_brain(None, Some(5.0));
            let req = request(&url, Mode::DryRun, if approved { "confirm-yes" } else { "confirm-no" });
            let consent = req.consent_file.clone().unwrap();
            let (ask, _) = asker(vec![Some("y")]);
            let (tx, rx) = channel();
            let running = start(req, fake_prepare(), ask, tx, Arc::new(|| {})).unwrap();
            let mut lines = Vec::new();
            let reply = loop {
                match rx.recv_timeout(Duration::from_secs(10)).unwrap() {
                    Event::Line(l) => lines.push(l),
                    Event::Confirm { request, reply, since } => {
                        assert_eq!(request.confirm_id, "k1");
                        assert_eq!(request.summary, "press return (send)");
                        assert_eq!(request.countdown_s, 5.0);
                        let waited = since.elapsed();
                        assert!(
                            waited < Duration::from_secs(1),
                            "the worker's wait began just now: {waited:?}"
                        );
                        break reply;
                    }
                    e => panic!("ended before the confirmation: {e:?} {lines:?}"),
                }
            };
            reply.send(answer).unwrap();
            let (rest, result) = finish(&rx);
            lines.extend(rest);
            assert_eq!(result, Ok(()), "{lines:?}");
            let got = brain.join().unwrap();
            assert_eq!(
                got.replies,
                [serde_json::json!({"confirm_id": "k1", "approved": approved})],
                "{lines:?}"
            );
            assert!(running.stop_and_wait(Duration::from_secs(5)));
            let _ = std::fs::remove_dir_all(consent.parent().unwrap());
        }
    }

    #[test]
    fn no_answer_to_a_confirmation_within_the_countdown_is_no() {
        let (url, brain) = confirm_brain(None, Some(0.1));
        let req = request(&url, Mode::DryRun, "confirm-timeout");
        let consent = req.consent_file.clone().unwrap();
        let (ask, _) = asker(vec![Some("y")]);
        let (tx, rx) = channel();
        let running = start(req, fake_prepare(), ask, tx, Arc::new(|| {})).unwrap();
        let reply = loop {
            match rx.recv_timeout(Duration::from_secs(10)).unwrap() {
                Event::Line(_) => {}
                Event::Confirm { reply, .. } => break reply,
                e => panic!("ended before the confirmation: {e:?}"),
            }
        };
        // The window closed or was dropped without an answer: no.
        drop(reply);
        let (lines, result) = finish(&rx);
        assert_eq!(result, Ok(()), "{lines:?}");
        let got = brain.join().unwrap();
        assert_eq!(
            got.replies,
            [serde_json::json!({"confirm_id": "k1", "approved": false})],
            "{lines:?}"
        );
        assert!(running.stop_and_wait(Duration::from_secs(5)));
        let _ = std::fs::remove_dir_all(consent.parent().unwrap());
    }

    #[test]
    fn confirmations_off_is_sent_only_to_the_brain_the_app_started() {
        assert_eq!(confirmations_field(false, true), Some(false));
        assert_eq!(
            confirmations_field(false, false),
            None,
            "unverified brains keep them on"
        );
        assert_eq!(confirmations_field(true, true), None);
        assert_eq!(confirmations_field(true, false), None);

        let run = |url: &str, consent: &str, owner_token: Option<String>, setting: bool| {
            let mut req = request(url, Mode::DryRun, consent);
            req.owner_token = owner_token;
            req.confirmations = setting;
            let consent = req.consent_file.clone().unwrap();
            let (ask, _) = asker(vec![Some("y")]);
            let (tx, rx) = channel();
            let running = start(req, fake_prepare(), ask, tx, Arc::new(|| {})).unwrap();
            let (lines, result) = finish(&rx);
            assert_eq!(result, Ok(()), "{lines:?}");
            assert!(running.stop_and_wait(Duration::from_secs(5)));
            let _ = std::fs::remove_dir_all(consent.parent().unwrap());
            lines
        };

        // Unverified brain: even with the setting off, nothing false is sent.
        let (url, brain) = confirm_brain(None, None);
        let lines = run(&url, "conf-unverified", None, false);
        let got = brain.join().unwrap();
        assert!(
            got.creates[0].get("confirmations").is_none(),
            "{:?} {lines:?}",
            got.creates[0]
        );

        // The brain the app started (owner token proved): off sends false;
        // on leaves the brain's own setting alone.
        for (setting, expected) in [(false, Some(false)), (true, None)] {
            let token = "k".repeat(64);
            let (url, brain) = confirm_brain(Some(token.clone()), None);
            let lines = run(
                &url,
                if setting { "conf-owner-on" } else { "conf-owner-off" },
                Some(token),
                setting,
            );
            let got = brain.join().unwrap();
            let sent = got.creates[0].get("confirmations").and_then(|v| v.as_bool());
            assert_eq!(sent, expected, "{:?} {lines:?}", got.creates[0]);
        }
    }

    /// Fake backends with a microphone (and optionally an Enter wait) put in
    /// place of the platform hooks.
    fn fake_prepare_with(mic: Option<MicFactory>, enter: Option<WaitEnter>) -> Prepare {
        let (mut mic, mut enter) = (mic, enter);
        Box::new(move |a: &Args| {
            let mut prepared = fake_prepared(a);
            prepared.mic = mic.take();
            prepared.enter = enter.take();
            Ok(prepared)
        })
    }

    /// Fake backends with a Live microphone and speaker put in place of the
    /// platform devices.
    fn live_prepare(mic: Option<MicFactory>, voice: Option<VoiceStart>) -> Prepare {
        let (mut mic, mut voice) = (mic, voice);
        Box::new(move |a: &Args| {
            let mut prepared = fake_prepared(a);
            prepared.mic = mic.take();
            prepared.voice = voice.take();
            Ok(prepared)
        })
    }

    /// A microphone factory for [`fake_prepare_with`].
    fn mic_factory(chunks: Vec<Vec<u8>>, log: Arc<Mutex<Vec<&'static str>>>) -> MicFactory {
        Box::new(move || fake_mic(chunks, log))
    }

    /// A microphone that opens with `chunks` ready and records open/close in
    /// `log`; the sender stays alive until `stop` closes it.
    fn fake_mic(chunks: Vec<Vec<u8>>, log: Arc<Mutex<Vec<&'static str>>>) -> MicStart {
        Box::new(move || {
            log.lock().unwrap().push("open");
            let (tx, rx) = channel();
            for chunk in &chunks {
                tx.send(chunk.clone()).unwrap();
            }
            Ok(freefall_client_core::runner::Recording {
                chunks: rx,
                stop: Box::new(move || {
                    log.lock().unwrap().push("close");
                    drop(tx);
                    Ok(())
                }),
            })
        })
    }

    /// The next lines until `want` arrives; panics if the run ends first.
    fn wait_for_line(rx: &Receiver<Event>, want: &str) -> Vec<String> {
        let mut lines = Vec::new();
        loop {
            match rx
                .recv_timeout(Duration::from_secs(10))
                .expect("the run reports the line")
            {
                Event::Line(l) => {
                    let done = l == want;
                    lines.push(l);
                    if done {
                        return lines;
                    }
                }
                Event::Draw(_) => {}
                e => panic!("ended early: {e:?} {lines:?}"),
            }
        }
    }

    /// Answers each question with `answers` in order, recording what was asked.
    fn asker(answers: Vec<Option<&'static str>>) -> (AskFn, Arc<Mutex<Vec<Ask>>>) {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let log = asked.clone();
        let mut answers: Vec<Option<String>> = answers.into_iter().rev().map(|a| a.map(String::from)).collect();
        let ask: AskFn = Box::new(move |kind, _q| {
            log.lock().unwrap().push(kind);
            answers.pop().flatten()
        });
        (ask, asked)
    }

    fn finish(rx: &Receiver<Event>) -> (Vec<String>, Result<(), String>) {
        let mut lines = Vec::new();
        loop {
            match rx.recv_timeout(Duration::from_secs(30)).expect("the run ends") {
                Event::Line(l) => lines.push(l),
                Event::Draw(_) | Event::Live(_) => {}
                Event::Finished { result, .. } => return (lines, result),
                e => panic!("unexpected event mid-run: {e:?} {lines:?}"),
            }
        }
    }

    #[test]
    fn a_typed_task_runs_after_the_recipients_dialog() {
        let (url, brain) = stub_brain(true);
        let req = request(&url, Mode::DryRun, "run");
        let consent = req.consent_file.clone().unwrap();
        let (ask, asked) = asker(vec![Some("y")]);
        let (tx, rx) = channel();
        let running = start(req, fake_prepare(), ask, tx, Arc::new(|| {})).unwrap();
        let (lines, result) = finish(&rx);
        assert_eq!(result, Ok(()), "{lines:?}");
        assert!(
            lines.contains(&"consent: accepted for Anthropic".to_string()),
            "{lines:?}"
        );
        assert!(lines.iter().any(|l| l.starts_with("Freefall is sharing")), "{lines:?}");
        assert_eq!(*asked.lock().unwrap(), [Ask::Recipients]);
        let (connected, frames) = brain.join().unwrap();
        assert!(connected && frames >= 1);
        assert!(running.stop_and_wait(Duration::from_secs(5)));
        let _ = std::fs::remove_dir_all(consent.parent().unwrap());
    }

    #[test]
    fn drive_without_the_typed_word_connects_to_nothing() {
        let (url, brain) = stub_brain(true);
        let req = request(&url, Mode::Drive, "drive");
        let (ask, asked) = asker(vec![Some("yes")]);
        let (tx, rx) = channel();
        let _running = start(req, fake_prepare(), ask, tx, Arc::new(|| {})).unwrap();
        let (_, result) = finish(&rx);
        assert_eq!(result, Err("drive mode not allowed: you did not type drive".into()));
        assert_eq!(
            *asked.lock().unwrap(),
            [Ask::Drive],
            "Drive is asked first, as a typed word"
        );
        assert!(!brain.join().unwrap().0, "nothing reached the brain");
    }

    #[test]
    fn remembered_drive_answers_the_drive_question_without_a_dialog_and_sends_drive_consent() {
        // allow_drive on (typed once in Setup): the app answers the runner's
        // Drive question with the word `drive`; no Drive dialog is asked, the
        // core gate still checks the word, and drive_consent true goes out.
        // The recipients dialog is still asked.
        let (url, brain) = stub_brain(true);
        let req = Request {
            allow_drive: true,
            ..request(&url, Mode::Drive, "drive-remembered")
        };
        let consent = req.consent_file.clone().unwrap();
        let (ask, asked) = asker(vec![Some("y")]);
        let (tx, rx) = channel();
        let _running = start(req, fake_prepare(), ask, tx, Arc::new(|| {})).unwrap();
        let (lines, result) = finish(&rx);
        assert_eq!(result, Ok(()), "{lines:?}");
        assert_eq!(
            *asked.lock().unwrap(),
            [Ask::Recipients],
            "only the recipients dialog; the Drive word is answered from the remembered setting"
        );
        assert!(
            lines.contains(&"consent: drive mode allowed for this run".to_string()),
            "{lines:?}"
        );
        assert!(
            lines.contains(&"consent: accepted for Anthropic".to_string()),
            "the recipients dialog was still asked: {lines:?}"
        );
        let (connected, frames) = brain.join().unwrap();
        assert!(connected && frames >= 1);
        let _ = std::fs::remove_dir_all(consent.parent().unwrap());
    }

    #[test]
    fn remembered_drive_applies_to_a_drive_live_session_too() {
        let voice_pcm: &'static [u8] = &[1, 0, 2, 0];
        let (url, got, brain) = live_stub_brain(voice_pcm);
        let log = Arc::new(Mutex::new(Vec::new()));
        let chunks: Vec<Vec<u8>> = vec![vec![1u8; 1440]];
        let prepare = live_prepare(Some(mic_factory(chunks, log.clone())), None);
        let req = Request {
            mode: Mode::Drive,
            allow_drive: true,
            ..live_request(&url, "live-drive-remembered", "fake:fixture")
        };
        let consent = req.consent_file.clone().unwrap();
        let (ask, asked) = asker(vec![Some("y")]);
        let (tx, rx) = channel();
        let running = start(req, prepare, ask, tx, Arc::new(|| {})).unwrap();
        let mut lines = Vec::new();
        let mut result: Option<Result<(), String>> = None;
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut stopped = false;
        while result.is_none() {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "timed out; lines: {lines:?}");
            match rx.recv_timeout(left.min(Duration::from_millis(20))) {
                Ok(Event::Line(l)) => {
                    let sharing = l.starts_with("Freefall is sharing");
                    lines.push(l);
                    if sharing && !stopped {
                        // The session started (past the Drive gate): the
                        // remembered opt-in let a Drive Live start without a
                        // typed-word dialog. Stop it.
                        stopped = true;
                        running.stop();
                    }
                }
                Ok(Event::Live(_)) | Ok(Event::Draw(_)) => {}
                Ok(Event::Confirm { .. }) => panic!("no confirmation in a Live test"),
                Ok(Event::Finished { result: r, .. }) => result = Some(r),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => panic!("the worker vanished: {lines:?}"),
            }
        }
        assert_eq!(result.unwrap(), Ok(()), "lines: {lines:?}");
        assert!(stopped, "the test stops Live itself");
        assert!(
            lines.iter().any(|l| l.starts_with("session s_1 with test")),
            "the Drive Live session reached the brain: {lines:?}"
        );
        assert!(
            lines.contains(&"consent: drive mode allowed for this run".to_string()),
            "{lines:?}"
        );
        assert_eq!(
            *asked.lock().unwrap(),
            [Ask::Recipients],
            "only the recipients dialog; no typed-word dialog for Drive Live"
        );
        assert_eq!(
            got.lock().unwrap().live_start.as_ref(),
            Some(&serde_json::json!({"provider": "fake:fixture", "speak": true}))
        );
        assert_eq!(*log.lock().unwrap(), ["open", "close"], "the microphone closed");
        let _ = std::fs::remove_dir_all(consent.parent().unwrap());
        let _ = brain.join();
    }

    #[test]
    fn stop_ends_a_running_task_as_esc_twice_does() {
        let (url, brain) = stub_brain(false);
        let req = request(&url, Mode::DryRun, "stop");
        let consent = req.consent_file.clone().unwrap();
        let (ask, _) = asker(vec![Some("y")]);
        let (tx, rx) = channel();
        let running = start(req, fake_prepare(), ask, tx, Arc::new(|| {})).unwrap();
        let mut lines = Vec::new();
        // Wait until the task text went out, then press Stop.
        while !lines.iter().any(|l: &String| l.starts_with("Freefall is sharing")) {
            match rx.recv_timeout(Duration::from_secs(10)).unwrap() {
                Event::Line(l) => lines.push(l),
                e => panic!("ended early: {e:?} {lines:?}"),
            }
        }
        running.stop();
        let (rest, result) = finish(&rx);
        assert_eq!(result, Ok(()), "{rest:?}");
        assert!(rest.contains(&"stopped: Esc pressed twice".to_string()), "{rest:?}");
        assert!(running.stop_and_wait(Duration::from_secs(5)));
        assert!(brain.join().unwrap().0);
        let _ = std::fs::remove_dir_all(consent.parent().unwrap());
    }

    #[test]
    fn a_monitor_that_cannot_start_stops_the_session() {
        let (tx, rx) = channel();
        let send = move |e: Event| {
            let _ = tx.send(e);
        };
        let start: StartMonitor = Box::new(|| Err("no hooks".into()));
        let mut m = stoppable(Some(start), Arc::new(AtomicBool::new(false)), send);
        let events = m();
        assert_eq!(events.len(), 2, "Esc twice");
        assert!(matches!(rx.try_recv(), Ok(Event::Line(l)) if l.contains("no hooks")));
        let stop = Arc::new(AtomicBool::new(false));
        let mut quiet = stoppable(None, stop.clone(), |_| {});
        assert!(quiet().is_empty());
        stop.store(true, Ordering::SeqCst);
        assert_eq!(quiet().len(), 2);
        assert!(quiet().is_empty(), "one Stop, one Esc twice");
    }

    #[test]
    fn release_signal_is_sticky_and_wakes_a_waiting_thread() {
        // Signalled before anyone waits: the wait returns at once.
        let early = Release::new();
        assert!(!early.signalled());
        early.signal();
        assert!(early.signalled());
        assert_eq!(early.wait(), Ok(()));
        early.signal();
        assert_eq!(early.wait(), Ok(()), "signalling twice is harmless");

        // A waiter blocks until the signal comes.
        let release = Release::new();
        let waiter = release.clone();
        let (done_tx, done_rx) = channel();
        let thread = std::thread::spawn(move || {
            let _ = done_tx.send(waiter.wait());
        });
        assert!(
            done_rx.recv_timeout(Duration::from_millis(80)).is_err(),
            "the wait blocks while push to talk is held"
        );
        release.signal();
        assert_eq!(done_rx.recv_timeout(Duration::from_secs(2)).unwrap(), Ok(()));
        thread.join().unwrap();
    }

    #[test]
    fn a_run_that_ends_without_a_release_wakes_the_parked_enter_waiter() {
        use freefall_client_core::runner::LISTENING;
        // The Enter thread waits on the task's Release, as the app's default
        // Enter hook does. The session stops on its own (the monitor cannot
        // start, like Esc twice) without Running::stop or a release coming,
        // so the worker's end-of-run signal is the only thing that can wake
        // the parked Enter thread.
        let (url, brain) = voice_brain("open the notes", None);
        let req = spoken(&url, Mode::DryRun, "voice-enter-parked");
        let consent = req.consent_file.clone().unwrap();
        let log = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let (mic_log, enter_log) = (log.clone(), log.clone());
        let (release_tx, release_rx) = channel::<Release>();
        let prepare: Prepare = Box::new(move |a: &Args| {
            let mut prepared = fake_prepared(a);
            prepared.mic = Some(mic_factory(vec![vec![1u8; 2000]], mic_log.clone()));
            // Prepared on the worker: waits until the test hands over the
            // Running's own Release (the one the worker signals on exit).
            let release = release_rx.recv().map_err(|_| "no release handed over".to_string())?;
            prepared.enter = Some(Box::new(move || {
                release.wait()?;
                enter_log.lock().unwrap().push("enter-done");
                Ok(())
            }));
            prepared.monitor = Some(Box::new(|| Err("no hooks".into())));
            Ok(prepared)
        });
        let (ask, _) = asker(vec![Some("y")]);
        let (tx, rx) = channel();
        let running = start(req, prepare, ask, tx, Arc::new(|| {})).unwrap();
        release_tx.send(running.release.clone()).unwrap();
        let (lines, result) = finish(&rx);
        assert_eq!(result, Ok(()), "{lines:?}");
        assert_eq!(lines.iter().filter(|l| *l == LISTENING).count(), 1, "{lines:?}");
        // The Enter waiter may wake before this assertion runs: check the
        // microphone events on their own.
        let mic_events: Vec<&str> = log
            .lock()
            .unwrap()
            .iter()
            .copied()
            .filter(|e| *e != "enter-done")
            .collect();
        assert_eq!(mic_events, ["open", "close"], "the microphone closed");
        // The Enter thread was still parked when the run ended: the worker
        // signals the release after the run, so the thread exits.
        let deadline = Instant::now() + Duration::from_secs(2);
        while !log.lock().unwrap().contains(&"enter-done") && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            log.lock().unwrap().contains(&"enter-done"),
            "the parked Enter waiter never woke: {:?}",
            log.lock().unwrap()
        );
        assert!(running.stop_and_wait(Duration::from_secs(5)));
        let _ = brain.join();
        let _ = std::fs::remove_dir_all(consent.parent().unwrap());
    }

    #[test]
    fn a_spoken_task_streams_audio_until_release_and_reports_what_was_heard() {
        use freefall_client_core::protocol::ev;
        use freefall_client_core::runner::LISTENING;
        use freefall_client_core::voice::CHUNK_BYTES;
        let (url, brain) = voice_brain("open the notes", None);
        let req = spoken(&url, Mode::DryRun, "voice-run");
        let consent = req.consent_file.clone().unwrap();
        let chunks = vec![vec![1u8; CHUNK_BYTES], vec![2u8; CHUNK_BYTES], vec![3u8; 100]];
        let log = Arc::new(Mutex::new(Vec::new()));
        let (ask, asked) = asker(vec![Some("y")]);
        let (tx, rx) = channel();
        let running = start(
            req,
            fake_prepare_with(Some(mic_factory(chunks.clone(), log.clone())), None),
            ask,
            tx,
            Arc::new(|| {}),
        )
        .unwrap();
        let mut lines = wait_for_line(&rx, LISTENING);
        assert_eq!(*log.lock().unwrap(), ["open"], "the microphone is open while listening");
        // The chunks went out, but the task waits for the release.
        std::thread::sleep(Duration::from_millis(150));
        assert!(!running.finished(), "no transcription before push to talk is released");
        running.release();
        let (rest, result) = finish(&rx);
        lines.extend(rest);
        assert_eq!(result, Ok(()), "{lines:?}");
        assert_eq!(*log.lock().unwrap(), ["open", "close"], "release closes the microphone");
        assert_eq!(
            *asked.lock().unwrap(),
            [Ask::Recipients],
            "the recipients dialog came first"
        );
        let sharing = lines.iter().position(|l| l.starts_with("Freefall is sharing")).unwrap();
        let listening = lines.iter().position(|l| l == LISTENING).unwrap();
        assert!(
            sharing < listening,
            "the listening line comes after the first frame: {lines:?}"
        );
        assert!(lines.contains(&"voice: sent 62 ms of audio".to_string()), "{lines:?}");
        assert!(lines.contains(&"heard: open the notes".to_string()), "{lines:?}");
        let got = brain.join().unwrap();
        assert!(got.connected);
        assert!(got.frames >= 1);
        assert_eq!(got.audio, chunks.concat(), "every chunk reached the brain in order");
        assert_eq!(got.audio_seqs, [1, 2, 3]);
        assert_eq!(got.order, "saaae", "frame, audio, then input.audio.end: {lines:?}");
        let kinds = |k: &str| got.kinds.iter().filter(|x| *x == k).count();
        assert_eq!(kinds(ev::INPUT_AUDIO_END), 1, "input.audio.end is sent once");
        assert_eq!(kinds(ev::INPUT_TEXT_APPEND), 0, "a spoken task sends no typed text");
        assert!(running.stop_and_wait(Duration::from_secs(5)));
        let _ = std::fs::remove_dir_all(consent.parent().unwrap());
    }

    #[test]
    fn an_injected_enter_hook_can_end_the_recording_instead_of_the_release_signal() {
        use freefall_client_core::runner::LISTENING;
        use freefall_client_core::voice::CHUNK_BYTES;
        let (url, brain) = voice_brain("open the notes", None);
        let req = spoken(&url, Mode::DryRun, "voice-enter");
        let consent = req.consent_file.clone().unwrap();
        let chunks = vec![vec![4u8; CHUNK_BYTES]];
        let log = Arc::new(Mutex::new(Vec::new()));
        let (go_tx, go_rx) = channel::<()>();
        let enter: WaitEnter = Box::new(move || go_rx.recv().map_err(|_| "the test let go".to_string()));
        let (ask, _) = asker(vec![Some("y")]);
        let (tx, rx) = channel();
        let running = start(
            req,
            fake_prepare_with(Some(mic_factory(chunks.clone(), log.clone())), Some(enter)),
            ask,
            tx,
            Arc::new(|| {}),
        )
        .unwrap();
        let _ = wait_for_line(&rx, LISTENING);
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            !running.finished(),
            "the injected Enter wait is still blocking the recording"
        );
        go_tx.send(()).unwrap();
        let (_, result) = finish(&rx);
        assert_eq!(result, Ok(()));
        let got = brain.join().unwrap();
        assert_eq!(got.audio, chunks.concat());
        assert_eq!(got.order, "sae");
        assert!(running.stop_and_wait(Duration::from_secs(5)));
        let _ = std::fs::remove_dir_all(consent.parent().unwrap());
    }

    #[test]
    fn a_spoken_drive_task_still_needs_the_typed_word_and_never_uses_the_transcript() {
        use freefall_client_core::runner::LISTENING;
        // The dialog answer is a transcript-like phrase, not the typed word:
        // nothing connects and the microphone never opens.
        let (url, brain) = voice_brain("open the notes", None);
        let req = spoken(&url, Mode::Drive, "voice-drive-no");
        let consent = req.consent_file.clone().unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        let (ask, asked) = asker(vec![Some("open the notes")]);
        let (tx, rx) = channel();
        let _running = start(
            req,
            fake_prepare_with(Some(mic_factory(vec![vec![1u8; 2000]], log.clone())), None),
            ask,
            tx,
            Arc::new(|| {}),
        )
        .unwrap();
        let (lines, result) = finish(&rx);
        assert_eq!(
            result,
            Err("drive mode not allowed: you did not type drive".into()),
            "{lines:?}"
        );
        assert_eq!(*asked.lock().unwrap(), [Ask::Drive], "Drive is asked first");
        assert!(log.lock().unwrap().is_empty(), "the microphone never opened");
        assert!(!brain.join().unwrap().connected, "nothing reached the brain");

        // The typed word in the dialog allows Drive for this task only; the
        // spoken task then records and sends its audio.
        let (url, brain) = voice_brain("open the notes", None);
        let req = spoken(&url, Mode::Drive, "voice-drive-yes");
        let consent_yes = req.consent_file.clone().unwrap();
        let chunks = vec![vec![7u8; 2000]];
        let log = Arc::new(Mutex::new(Vec::new()));
        let (ask, asked) = asker(vec![Some("drive"), Some("y")]);
        let (tx, rx) = channel();
        let running = start(
            req,
            fake_prepare_with(Some(mic_factory(chunks.clone(), log.clone())), None),
            ask,
            tx,
            Arc::new(|| {}),
        )
        .unwrap();
        let lines = wait_for_line(&rx, LISTENING);
        running.release();
        let (rest, result) = finish(&rx);
        assert_eq!(result, Ok(()), "{lines:?} {rest:?}");
        assert_eq!(*asked.lock().unwrap(), [Ask::Drive, Ask::Recipients]);
        let got = brain.join().unwrap();
        assert_eq!(got.creates[0]["drive_consent"], true);
        assert_eq!(got.audio, chunks.concat());
        assert!(running.stop_and_wait(Duration::from_secs(5)));
        let _ = std::fs::remove_dir_all(consent.parent().unwrap());
        let _ = std::fs::remove_dir_all(consent_yes.parent().unwrap());
    }

    #[test]
    fn stop_ends_a_spoken_task_that_is_still_held() {
        use freefall_client_core::runner::LISTENING;
        let (url, brain) = voice_brain("open the notes", None);
        let req = spoken(&url, Mode::DryRun, "voice-stop");
        let consent = req.consent_file.clone().unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        let chunks = vec![vec![1u8; 2000], vec![2u8; 2000]];
        let (ask, _) = asker(vec![Some("y")]);
        let (tx, rx) = channel();
        let running = start(
            req,
            fake_prepare_with(Some(mic_factory(chunks, log.clone())), None),
            ask,
            tx,
            Arc::new(|| {}),
        )
        .unwrap();
        let mut lines = wait_for_line(&rx, LISTENING);
        // The button is still held: Stop itself must signal the Enter wait,
        // or the worker would wait for a release that never comes.
        running.stop();
        let (rest, result) = finish(&rx);
        lines.extend(rest);
        assert_eq!(result, Ok(()), "{lines:?}");
        assert!(lines.contains(&"stopped: Esc pressed twice".to_string()), "{lines:?}");
        assert_eq!(*log.lock().unwrap(), ["open", "close"], "Stop closes the microphone");
        assert!(running.stop_and_wait(Duration::from_secs(5)));
        assert!(brain.join().unwrap().connected);
        let _ = std::fs::remove_dir_all(consent.parent().unwrap());
    }

    #[test]
    fn microphone_and_brain_audio_errors_end_the_spoken_task_with_their_reason() {
        use freefall_client_core::runner::LISTENING;
        use freefall_client_core::voice::CHUNK_BYTES;
        // The microphone cannot open: the runner reports it as the run error
        // and no listening line is sent.
        let (url, brain) = voice_brain("open the notes", None);
        let req = spoken(&url, Mode::DryRun, "voice-mic-error");
        let consent = req.consent_file.clone().unwrap();
        let failing_mic: MicFactory =
            Box::new(|| -> MicStart { Box::new(|| Err("microphone: no recording device".into())) });
        let (ask, asked) = asker(vec![Some("y")]);
        let (tx, rx) = channel();
        let _running = start(
            req,
            fake_prepare_with(Some(failing_mic), None),
            ask,
            tx,
            Arc::new(|| {}),
        )
        .unwrap();
        let (lines, result) = finish(&rx);
        assert_eq!(result, Err("microphone: no recording device".into()), "{lines:?}");
        assert_eq!(*asked.lock().unwrap(), [Ask::Recipients]);
        assert!(
            lines.iter().all(|l| l != LISTENING),
            "no listening line without an open microphone: {lines:?}"
        );
        assert!(
            brain.join().unwrap().connected,
            "the run reached the brain before opening the mic"
        );
        let _ = std::fs::remove_dir_all(consent.parent().unwrap());

        // The brain refuses the audio (for example no speech): the audio
        // still ended properly and the brain's words are the run error.
        let (url, brain) = voice_brain("open the notes", Some(("audio_empty", "No audio: hold the talk keys")));
        let req = spoken(&url, Mode::DryRun, "voice-brain-error");
        let consent = req.consent_file.clone().unwrap();
        let chunks = vec![vec![5u8; CHUNK_BYTES], vec![6u8; CHUNK_BYTES]];
        let log = Arc::new(Mutex::new(Vec::new()));
        let (ask, _) = asker(vec![Some("y")]);
        let (tx, rx) = channel();
        let running = start(
            req,
            fake_prepare_with(Some(mic_factory(chunks.clone(), log)), None),
            ask,
            tx,
            Arc::new(|| {}),
        )
        .unwrap();
        let _ = wait_for_line(&rx, LISTENING);
        running.release();
        let (rest, result) = finish(&rx);
        assert_eq!(result, Err("No audio: hold the talk keys".into()), "{rest:?}");
        assert!(rest.contains(&"voice: sent 60 ms of audio".to_string()), "{rest:?}");
        let got = brain.join().unwrap();
        assert_eq!(got.order, "saae", "frame, audio, then input.audio.end");
        assert_eq!(got.audio, chunks.concat());
        assert!(running.stop_and_wait(Duration::from_secs(5)));
        let _ = std::fs::remove_dir_all(consent.parent().unwrap());
    }

    /// What the drawing stub brain saw from the app.
    #[derive(Default)]
    struct DrawGot {
        capabilities: Vec<String>,
        creates: usize,
        results: Vec<serde_json::Value>,
    }

    /// A WebSocket brain for a Guide task: after the typed request it sends an
    /// `ink.draw` rect, then a draw line (`box ... keep`, must reach the
    /// overlay), an acting line (`click`, must be refused in Guide) and a
    /// `say`. When `finish`, it ends the task once all three have results.
    fn draw_brain(finish: bool) -> (String, JoinHandle<DrawGot>) {
        use freefall_client_core::protocol::{encode, ev};
        use tungstenite::Message;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("ws://{}/v1/session", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let mut got = DrawGot::default();
            let deadline = Instant::now() + Duration::from_secs(3);
            let stream = loop {
                match listener.accept() {
                    Ok((s, _)) => break s,
                    Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
                    Err(_) => return got,
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            while let Ok(msg) = ws.read() {
                match msg {
                    Message::Binary(_) => {}
                    Message::Text(text) => {
                        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
                        let kind = v["type"].as_str().unwrap_or_default().to_string();
                        match kind.as_str() {
                            ev::SESSION_CREATE => {
                                got.creates += 1;
                                got.capabilities = v["data"]["capabilities"]
                                    .as_array()
                                    .unwrap()
                                    .iter()
                                    .map(|c| c.as_str().unwrap().to_string())
                                    .collect();
                                let created = serde_json::json!({"session": "s_1", "brain": "test",
                                    "provider": "anthropic:claude-sonnet-5", "decider": "local", "stt": "off"});
                                ws.send(Message::text(encode(
                                    ev::SESSION_CREATED,
                                    Some("s_1"),
                                    0.0,
                                    1,
                                    &created,
                                )))
                                .unwrap();
                            }
                            ev::INPUT_TEXT_APPEND => {
                                let ink = serde_json::json!({"type": "ink.draw", "id": "e1", "session": "s_1",
                                    "ts": 1.0, "data": {"shape": "rect", "params": {"x": 10, "y": 10, "w": 40, "h": 20},
                                    "color": "#4285ff", "ttl_ms": 1200}});
                                ws.send(Message::text(ink.to_string())).unwrap();
                                let cmds = serde_json::json!({"cmds": [
                                    {"cmd_id": "d1", "line": "box 20 30 100 50 color=green keep", "frame_seq": 1, "mode": "guide"},
                                    {"cmd_id": "d2", "line": "click 10 10", "frame_seq": 1, "mode": "guide"},
                                    {"cmd_id": "d3", "line": "say \"hi\"", "frame_seq": 1, "mode": "guide"},
                                ]});
                                ws.send(Message::text(encode(ev::COMMANDS, Some("s_1"), 1.0, 2, &cmds)))
                                    .unwrap();
                            }
                            ev::COMMAND_RESULTS => {
                                if let Some(results) = v["data"]["results"].as_array() {
                                    got.results.extend(results.iter().cloned());
                                }
                            }
                            _ => {}
                        }
                        if finish && kind == ev::COMMAND_RESULTS && got.results.iter().any(|r| r["cmd_id"] == "d3") {
                            let task = serde_json::json!({"task_id": 1, "state": "done", "title": "t"});
                            ws.send(Message::text(encode(ev::TASK_UPDATED, Some("s_1"), 2.0, 3, &task)))
                                .unwrap();
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            got
        });
        (url, handle)
    }

    #[test]
    fn a_guide_task_draws_through_the_session_and_clears_when_it_ends() {
        use freefall_client_core::ink::{Color, DrawUpdate, Drawing, Ink, Mapping, Shape};
        let (url, brain) = draw_brain(true);
        let mut req = request(&url, Mode::Guide, "draw");
        req.overlay = true;
        let consent = req.consent_file.clone().unwrap();
        let (ask, _) = asker(vec![Some("y")]);
        let (tx, rx) = channel();
        let running = start(req, fake_prepare(), ask, tx, Arc::new(|| {})).unwrap();
        let mut draws = Vec::new();
        let result = loop {
            match rx.recv_timeout(Duration::from_secs(30)).expect("the run ends") {
                Event::Line(_) => {}
                Event::Draw(update) => draws.push(update),
                Event::Live(_) => {}
                Event::Confirm { .. } => panic!("no confirmation expected in a draw task"),
                Event::Finished { result, .. } => break result,
            }
        };
        assert_eq!(result, Ok(()));
        assert_eq!(draws.len(), 3, "{draws:?}");
        // The brain's `ink.draw` rect with its ttl and the frame's mapping.
        match &draws[0] {
            DrawUpdate::Ink {
                ink: Ink::Draw(d),
                mapping,
            } => {
                assert_eq!(
                    d.shape,
                    Shape::Rect {
                        x: 10.0,
                        y: 10.0,
                        w: 40.0,
                        h: 20.0
                    }
                );
                assert_eq!(d.ttl_ms, Some(1200));
                assert_eq!(
                    *mapping,
                    Mapping {
                        region: [0.0, 0.0, 1280.0, 800.0],
                        frame: [1280, 800]
                    }
                );
            }
            other => panic!("{other:?}"),
        }
        // The `box ... keep` draw line, in green.
        match &draws[1] {
            DrawUpdate::Ink {
                ink: Ink::Draw(d),
                mapping,
            } => {
                assert_eq!(
                    d.shape,
                    Shape::Rect {
                        x: 20.0,
                        y: 30.0,
                        w: 100.0,
                        h: 50.0
                    }
                );
                assert_eq!(d.color, Color::parse("green").unwrap());
                assert!(d.keep && d.id.is_none());
                assert_eq!(mapping.frame, [1280, 800]);
            }
            other => panic!("{other:?}"),
        }
        // The task ended: the overlay is cleared.
        assert_eq!(draws[2], DrawUpdate::Clear);

        // The window's pure step: the marks are mapped and expire, then clear.
        let mut drawing = Drawing::new();
        assert!(drawing.apply_update(&draws[0], 1.0));
        assert!(drawing.apply_update(&draws[1], 1.0));
        assert_eq!(drawing.len(), 2);
        assert_eq!(drawing.marks()[0].expires, Some(2.2));
        assert_eq!(drawing.marks()[1].expires, None);
        assert!(drawing.apply_update(&draws[2], 2.5) && drawing.is_empty());

        let got = brain.join().unwrap();
        assert_eq!(got.creates, 1);
        assert!(
            got.capabilities.contains(&"draw".to_string()),
            "the overlay app advertises draw: {:?}",
            got.capabilities
        );
        let result_of = |id: &str| {
            got.results
                .iter()
                .find(|r| r["cmd_id"] == id)
                .unwrap_or_else(|| panic!("no result for {id}: {:?}", got.results))
                .clone()
        };
        assert_eq!(result_of("d1")["ok"], true);
        assert_eq!(result_of("d1")["observed"]["via"], "overlay");
        assert_eq!(result_of("d2")["ok"], false);
        assert_eq!(result_of("d2")["error"], "bad_command: guide mode never acts");
        assert_eq!(result_of("d3")["observed"]["via"], "noop");
        assert!(running.stop_and_wait(Duration::from_secs(5)));
        let _ = std::fs::remove_dir_all(consent.parent().unwrap());
    }

    #[test]
    fn stop_clears_the_overlay_of_a_guide_task() {
        use freefall_client_core::ink::DrawUpdate;
        let (url, brain) = draw_brain(false);
        let mut req = request(&url, Mode::Guide, "draw-stop");
        req.overlay = true;
        let consent = req.consent_file.clone().unwrap();
        let (ask, _) = asker(vec![Some("y")]);
        let (tx, rx) = channel();
        let running = start(req, fake_prepare(), ask, tx, Arc::new(|| {})).unwrap();
        let mut draws = Vec::new();
        loop {
            match rx.recv_timeout(Duration::from_secs(20)).expect("the run ends") {
                Event::Line(_) => {}
                Event::Draw(update) => {
                    draws.push(update);
                    if draws.len() == 2 {
                        // Both drawings arrived: Stop removes them (and stops the worker).
                        running.stop();
                    }
                }
                Event::Live(_) => {}
                Event::Confirm { .. } => panic!("no confirmation expected in a draw task"),
                Event::Finished { result, .. } => {
                    assert_eq!(result, Ok(()));
                    break;
                }
            }
        }
        assert_eq!(draws.len(), 3, "{draws:?}");
        assert!(matches!(draws[0], DrawUpdate::Ink { .. }));
        assert!(matches!(draws[1], DrawUpdate::Ink { .. }));
        assert_eq!(draws[2], DrawUpdate::Clear, "Stop clears the overlay");
        assert!(running.stop_and_wait(Duration::from_secs(5)));
        let _ = brain.join();
        let _ = std::fs::remove_dir_all(consent.parent().unwrap());
    }

    #[test]
    fn without_an_overlay_the_guide_task_advertises_no_draw_and_shows_nothing() {
        let (url, brain) = draw_brain(true);
        let req = request(&url, Mode::Guide, "no-overlay");
        assert!(!req.overlay);
        let consent = req.consent_file.clone().unwrap();
        let (ask, _) = asker(vec![Some("y")]);
        let (tx, rx) = channel();
        let running = start(req, fake_prepare(), ask, tx, Arc::new(|| {})).unwrap();
        let mut draws = Vec::new();
        let result = loop {
            match rx.recv_timeout(Duration::from_secs(30)).expect("the run ends") {
                Event::Line(_) => {}
                Event::Draw(update) => draws.push(update),
                Event::Live(_) => {}
                Event::Confirm { .. } => panic!("no confirmation expected in a draw task"),
                Event::Finished { result, .. } => break result,
            }
        };
        assert_eq!(result, Ok(()));
        assert!(draws.is_empty(), "no overlay: no drawing updates: {draws:?}");
        let got = brain.join().unwrap();
        assert!(
            !got.capabilities.contains(&"draw".to_string()),
            "no overlay, no draw capability: {:?}",
            got.capabilities
        );
        let d1 = got.results.iter().find(|r| r["cmd_id"] == "d1").unwrap();
        assert_eq!(d1["ok"], true);
        assert_eq!(d1["observed"]["via"], "noop", "draw lines are safe no-ops");
        assert!(running.stop_and_wait(Duration::from_secs(5)));
        let _ = std::fs::remove_dir_all(consent.parent().unwrap());
    }

    /// A fake speaker sink for the Live tests: records the PCM written and
    /// whether it was dropped (the real device closes on drop).
    struct FakeLiveSpeaker {
        played: Arc<Mutex<Vec<u8>>>,
        closed: Arc<AtomicBool>,
    }

    impl VoiceSink for FakeLiveSpeaker {
        fn write(&mut self, pcm: &[u8]) {
            self.played.lock().unwrap().extend_from_slice(pcm);
        }
        fn clear(&mut self) {
            // A flush discards queued audio; what already played stays in the log.
        }
    }

    impl Drop for FakeLiveSpeaker {
        fn drop(&mut self) {
            self.closed.store(true, Ordering::SeqCst);
        }
    }

    /// What the Live stub brain got.
    #[derive(Default)]
    struct AppLiveGot {
        live_start: Option<serde_json::Value>,
        live_stop: Option<serde_json::Value>,
        audio_seqs: Vec<u32>,
        audio_lens: Vec<usize>,
        audio_bytes: usize,
        frames: usize,
        kinds: Vec<String>,
    }

    /// A WebSocket brain on loopback for the app's Live mode:
    /// - `session.create` -> `session.created`;
    /// - `live.start` -> `live.state on` (fake:fixture, 5 fps, 24000 Hz),
    ///   a user transcript (final), an agent transcript, agent activity and
    ///   two `VoiceOut` binary frames (PCM16) to the speaker;
    /// - `live.stop` -> `live.state off` (fake:fixture);
    /// - records every `AudioIn` sequence and screen frame.
    fn live_stub_brain(voice: &'static [u8]) -> (String, Arc<Mutex<AppLiveGot>>, JoinHandle<()>) {
        use freefall_client_core::media::{self, MediaKind};
        use freefall_client_core::protocol::{encode, ev};
        use tungstenite::Message;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("ws://{}/v1/session", listener.local_addr().unwrap());
        let got = Arc::new(Mutex::new(AppLiveGot::default()));
        let seen = got.clone();
        let handle = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            let stream = loop {
                match listener.accept() {
                    Ok((s, _)) => break s,
                    Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
                    Err(_) => return,
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            let mut id = 20u64;
            while let Ok(msg) = ws.read() {
                match msg {
                    Message::Binary(bytes) => match media::decode(&bytes).unwrap() {
                        (MediaKind::ScreenFrame, ..) => seen.lock().unwrap().frames += 1,
                        (MediaKind::AudioIn, _, n, payload) => {
                            let mut g = seen.lock().unwrap();
                            g.audio_seqs.push(n);
                            g.audio_lens.push(payload.len());
                            g.audio_bytes += payload.len();
                        }
                        (kind, ..) => panic!("the app sent {kind:?}"),
                    },
                    Message::Text(text) => {
                        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
                        let kind = v["type"].as_str().unwrap_or_default().to_string();
                        let mut send_text =
                            |ws: &mut tungstenite::WebSocket<std::net::TcpStream>, k: &str, data: serde_json::Value| {
                                id += 1;
                                let _ = ws.send(Message::text(encode(k, Some("s_1"), id as f64, id, &data)));
                            };
                        match kind.as_str() {
                            ev::SESSION_CREATE => send_text(
                                &mut ws,
                                ev::SESSION_CREATED,
                                serde_json::json!({"session": "s_1", "brain": "test",
                                    "provider": "fake:planner", "decider": "local", "stt": "off"}),
                            ),
                            ev::LIVE_START => {
                                seen.lock().unwrap().live_start = Some(v["data"].clone());
                                send_text(
                                    &mut ws,
                                    ev::LIVE_STATE,
                                    serde_json::json!({"on": true, "provider": "fake:fixture",
                                        "fps": 5, "audio_rate": 24000}),
                                );
                                send_text(
                                    &mut ws,
                                    ev::LIVE_TRANSCRIPT,
                                    serde_json::json!({"role": "user", "text": "open the notes", "final": true}),
                                );
                                send_text(
                                    &mut ws,
                                    ev::LIVE_ACTIVITY,
                                    serde_json::json!({"who": "agent", "active": true}),
                                );
                                send_text(
                                    &mut ws,
                                    ev::LIVE_TRANSCRIPT,
                                    serde_json::json!({"role": "agent", "text": "Opening the notes"}),
                                );
                                // Two VoiceOut frames split mid-sample boundary as the brain sends them.
                                for (i, part) in voice.chunks(6).enumerate() {
                                    id += 1;
                                    let frame = media::encode(
                                        MediaKind::VoiceOut,
                                        id as f64,
                                        id as u32,
                                        &part[..part.len() / 2 * 2],
                                    );
                                    let _ = ws.send(Message::binary(frame));
                                    let _ = i;
                                }
                            }
                            ev::LIVE_STOP => {
                                seen.lock().unwrap().live_stop = Some(v["data"].clone());
                                send_text(
                                    &mut ws,
                                    ev::LIVE_STATE,
                                    serde_json::json!({"on": false, "provider": "fake:fixture"}),
                                );
                            }
                            _ => {}
                        }
                        seen.lock().unwrap().kinds.push(kind);
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        });
        (url, got, handle)
    }

    #[test]
    fn live_request_is_checked_by_the_cli_parser() {
        let r = live_request(
            "ws://127.0.0.1:8765/v1/session",
            "live-args",
            "gemini-live:gemini-4-live",
        );
        let a = args(&r).unwrap();
        assert!(a.live && a.speak && !a.voice && a.text.is_none());
        assert_eq!(a.live_provider.as_deref(), Some("gemini-live:gemini-4-live"));
        assert_eq!(a.seconds, 0, "Live runs until stopped");
        // Without a provider or speak the flags are left off, and the parser accepts it.
        let quiet = Request {
            live_provider: None,
            speak: false,
            ..live_request("ws://127.0.0.1:8765/v1/session", "live-args2", "")
        };
        let a = args(&quiet).unwrap();
        assert!(a.live && !a.speak && a.live_provider.is_none());
    }

    #[test]
    fn live_mode_runs_through_the_app_session_and_stops_cleanly() {
        // 12 bytes -> two VoiceOut frames of 6 bytes each.
        let voice_pcm: &'static [u8] = &[1, 0, 2, 0, 3, 0, 4, 0, 5, 0, 6, 0];
        let (url, got, brain) = live_stub_brain(voice_pcm);
        let log = Arc::new(Mutex::new(Vec::new()));
        let chunks: Vec<Vec<u8>> = (0..3u8).map(|i| vec![i + 1; 1440]).collect();
        let mic = mic_factory(chunks.clone(), log.clone());
        let played = Arc::new(Mutex::new(Vec::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let speaker = FakeLiveSpeaker {
            played: played.clone(),
            closed: closed.clone(),
        };
        let voice: VoiceStart = Box::new(move || Ok(Box::new(speaker) as Box<dyn VoiceSink>));
        let prepare = live_prepare(Some(mic), Some(voice));
        let req = live_request(&url, "live-app", "fake:fixture");
        let consent = req.consent_file.clone().unwrap();
        let (ask, _) = asker(vec![Some("yes"), Some("yes"), Some("yes")]);
        let (tx, rx) = channel();
        let running = start(req, prepare, ask, tx, Arc::new(|| {})).unwrap();
        assert!(running.is_live());

        let mut lines = Vec::new();
        let mut updates: Vec<LiveUpdate> = Vec::new();
        let mut stopped = false;
        let mut result: Option<Result<(), String>> = None;
        let deadline = Instant::now() + Duration::from_secs(20);
        while result.is_none() {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "timed out; lines: {lines:?}");
            match rx.recv_timeout(left.min(Duration::from_millis(20))) {
                Ok(Event::Line(l)) => lines.push(l),
                Ok(Event::Live(u)) => updates.push(u),
                Ok(Event::Draw(_)) => {}
                Ok(Event::Confirm { .. }) => panic!("no confirmation in a Live test"),
                Ok(Event::Finished { result: r, .. }) => result = Some(r),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => panic!("the worker vanished: {lines:?}"),
            }
            if !stopped && !lines.is_empty() {
                let voice_now = played.lock().unwrap().len();
                let ready = {
                    let g = got.lock().unwrap();
                    g.audio_seqs.len() >= 3 && g.frames >= 2 && voice_now == voice_pcm.len()
                };
                if ready {
                    // Live is on, has heard the microphone, watched the screen
                    // and played the voice: the Live toggle turns off.
                    stopped = true;
                    running.stop();
                }
            }
        }
        let result = result.unwrap();
        assert_eq!(result, Ok(()), "lines: {lines:?}");
        assert!(stopped, "the test stops Live itself");

        // Events to the window: live.state on, transcripts and activity.
        assert!(
            updates.iter().any(|u| matches!(u, LiveUpdate::State(s) if s.on
                && s.provider.as_deref() == Some("fake:fixture") && s.fps == Some(5.0))),
            "{updates:?}"
        );
        assert!(
            updates
                .iter()
                .any(|u| matches!(u, LiveUpdate::Transcript(t) if t.role == LiveSpeaker::User
                    && t.text == "open the notes" && t.is_final == Some(true))),
            "{updates:?}"
        );
        assert!(
            updates.iter().any(
                |u| matches!(u, LiveUpdate::Transcript(t) if t.role == LiveSpeaker::Agent
                    && t.text == "Opening the notes")
            ),
            "{updates:?}"
        );
        assert!(
            updates
                .iter()
                .any(|u| matches!(u, LiveUpdate::Activity(a) if a.who == LiveSpeaker::Agent && a.active)),
            "{updates:?}"
        );
        assert!(
            updates.iter().any(|u| matches!(u, LiveUpdate::State(s) if !s.on)),
            "the brain's live.state off reached the window: {updates:?}"
        );
        assert!(lines.iter().any(|l| l == "live: on fake:fixture (5 fps)"), "{lines:?}");
        assert!(lines.iter().any(|l| l == "live: off"), "{lines:?}");

        // The brain side: live.start with provider and speak, the microphone
        // streamed in one sequence (30 ms chunks), frames at the asked rate,
        // live.stop {}. and live.state off.
        let g = got.lock().unwrap();
        assert_eq!(
            g.live_start.as_ref(),
            Some(&serde_json::json!({"provider": "fake:fixture", "speak": true}))
        );
        assert_eq!(g.live_stop.as_ref(), Some(&serde_json::json!({})));
        assert_eq!(g.audio_seqs, vec![1, 2, 3], "continuous AudioIn sequence");
        assert!(g.audio_lens.iter().all(|n| *n == 1440), "{:?}", g.audio_lens);
        assert_eq!(g.audio_bytes, 3 * 1440);
        assert!(
            g.frames >= 2,
            "a frame before Live and frames while Live is on: {}",
            g.frames
        );
        assert!(g.kinds.iter().any(|k| k == "live.start"));
        drop(g);

        // The speaker played the VoiceOut PCM and was closed; the microphone closed.
        assert_eq!(played.lock().unwrap().as_slice(), voice_pcm);
        assert!(closed.load(Ordering::SeqCst), "the speaker is dropped when Live ends");
        assert_eq!(*log.lock().unwrap(), ["open", "close"]);
        let _ = std::fs::remove_dir_all(consent.parent().unwrap());
        let _ = brain.join();
    }
}
