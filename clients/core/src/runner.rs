//! The command line both client binaries share.
//!
//! ```text
//! freefall-windows --fake [--brain ws://127.0.0.1:8765/v1/session]
//!                  [--text "..." | --voice | --voice-file PATH]
//!                  [--mode dry-run|background|drive] [--private NAME] [--seconds N]
//! ```
//!
//! Dry-run is the default. `--fake` uses the fake backends (fixture frame,
//! scripted accessibility tree, input recorder): nothing on this machine is
//! captured or touched. Without `--fake` the OS backends are used once they
//! exist. A headless client denies every confirmation.
//!
//! One request per run: typed (`--text`), spoken into the microphone until
//! Enter (`--voice`, Windows only, needs a terminal) or read from a 16-bit
//! PCM WAV file (`--voice-file`). Speech goes to the brain as 24 kHz PCM16
//! chunks and `input.audio.end`; the brain transcribes it and starts the task.
//! Nothing is recorded or sent before the user accepted the recipients,
//! which include the speech-to-text service. A run with no request only
//! checks the connection. A real `--mode drive` run with a request asks the
//! user to type `drive` before it connects, so the brain never hears a Drive
//! consent that was not typed; the Linux binary refuses Drive for now.

use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use crate::backend::Backends;
use crate::consent;
use crate::disclosure;
use crate::fakes;
use crate::live::{self, LiveControls, LiveUpdate};
use crate::owner;
use crate::privacy::{CaptureScope, TargetBinding, private_display};
use crate::protocol::{BrainEvent, DEFAULT_BRAIN_URL, Mode};
use crate::session::{ANOTHER_FREEFALL, AppOpener, Client, ClientConfig, ConfirmAsk, DrawSink, UserMonitor, VoiceSink};
use crate::transport::{Transport, WsTransport};
use crate::voice;

#[derive(Debug, Clone, PartialEq)]
pub struct Args {
    pub brain: String,
    pub text: Option<String>,
    /// Speak the request into the microphone until Enter.
    pub voice: bool,
    /// Send the request from a 16-bit PCM WAV file.
    pub voice_file: Option<String>,
    /// Live mode: one always-on voice + screen session (no typed or recorded
    /// request of its own).
    pub live: bool,
    /// `live.start` provider spec (`gemini-live:<model>`, `openai-realtime:<model>`);
    /// None: the brain's own `live_provider`.
    pub live_provider: Option<String>,
    /// Ask the brain to send the Live model's voice (`live.start` `speak`).
    pub speak: bool,
    pub mode: Mode,
    pub private: Option<String>,
    pub fake: bool,
    pub seconds: u64,
    /// Accept the recipients the run names without being asked (real runs
    /// ask in the terminal before the first frame).
    pub yes: bool,
}

impl Args {
    /// Whether the run asks the brain something (typed, spoken or Live).
    /// Without a request a run only checks the connection.
    pub fn has_request(&self) -> bool {
        self.text.is_some() || self.voice || self.voice_file.is_some() || self.live
    }
}

pub fn parse_args(args: &[String]) -> Result<Args, String> {
    let mut a = Args {
        brain: DEFAULT_BRAIN_URL.into(),
        text: None,
        voice: false,
        voice_file: None,
        live: false,
        live_provider: None,
        speak: false,
        mode: Mode::DryRun,
        private: None,
        fake: false,
        seconds: 30,
        yes: false,
    };
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut value = || it.next().cloned().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--brain" => a.brain = value()?,
            "--text" => a.text = Some(value()?),
            "--voice" => a.voice = true,
            "--voice-file" => a.voice_file = Some(value()?),
            "--live" => a.live = true,
            "--live-provider" => {
                let spec = value()?;
                if spec.trim().is_empty() {
                    return Err("--live-provider needs a provider spec, for example gemini-live:gemini-live-1".into());
                }
                a.live_provider = Some(spec.trim().to_string());
            }
            "--speak" => a.speak = true,
            "--mode" => a.mode = Mode::parse(&value()?).ok_or("mode is dry-run, background, guide or drive")?,
            "--private" => a.private = Some(value()?),
            "--seconds" => a.seconds = value()?.parse().map_err(|_| "seconds must be a number")?,
            "--fake" => a.fake = true,
            "--yes" => a.yes = true,
            "--help" | "-h" => return Err(USAGE.into()),
            other => return Err(format!("unknown argument {other}\n{USAGE}")),
        }
    }
    // Drive (real mouse and keys) is accepted here; a real run asks the user
    // to type `drive` in the terminal before the first frame
    // (`consent::Gate::allow_drive`), and `--fake` runs post nothing.
    // Background acts only on a bound app, and only --private binds one: a full
    // screen session would answer every acting line with no_target_app (#1155).
    if a.mode == Mode::Background && a.private.is_none() {
        return Err("background mode acts on one app: add --private APP, for example --private notepad".into());
    }
    if a.text.as_ref().is_some_and(|text| text.trim().is_empty()) {
        return Err("--text needs a non-empty request".into());
    }
    if a.voice_file.as_ref().is_some_and(|path| path.trim().is_empty()) {
        return Err("--voice-file needs the path of a WAV file".into());
    }
    let requests = [a.text.is_some(), a.voice, a.voice_file.is_some(), a.live];
    if requests.iter().filter(|&&r| r).count() > 1 {
        return Err("--text, --voice, --voice-file and --live each give the request: use only one".into());
    }
    if !a.live && (a.live_provider.is_some() || a.speak) {
        return Err("--live-provider and --speak go with --live".into());
    }
    Ok(a)
}

pub const USAGE: &str = "usage: --fake [--brain URL] [--text TEXT | --voice | --voice-file WAV | --live [--live-provider SPEC] [--speak]] [--mode dry-run|background|guide|drive] [--private NAME] [--seconds N] [--yes]";

/// The fake app instance `--private` binds to in fake runs.
pub const FAKE_TARGET: TargetBinding = TargetBinding {
    pid: 4242,
    start_time: 1,
};
const TASK_TIMEOUT: &str = "timed out before the task ended";
/// Brain errors that refuse the request itself: the model has no key, a
/// scripted demo model was asked to act outside dry-run, or the spoken
/// request could not be transcribed (none, empty, or still busy).
const REFUSED_REQUEST: [&str; 5] = ["missing_key", "dry_run_only", "audio", "audio_empty", "audio_busy"];
/// What a run without a request prints: it captured nothing.
pub const NO_SCREEN_SENT: &str = "connected, no screen sent (no --text or --voice: connection check only)";
/// `--voice` in a client without a microphone backend (Linux, `--fake`).
pub const NO_MIC: &str = "microphone is not available in this client: use --voice-file or --text";
/// `--voice` without a terminal to press Enter in.
pub const VOICE_NEEDS_TERMINAL: &str = "--voice needs a terminal: it records until you press Enter there. \
     Use --voice-file WAV or --text instead";
/// Output line while the microphone records (the desktop app shows it while
/// push to talk listens).
pub const LISTENING: &str = "Listening: speak now, press Enter to stop...";
/// Printed for a brain this launch did not start: it holds no token we
/// gave it, so it cannot prove what it is.
pub const NOT_VERIFIED: &str = "brain not verified: this launch did not start the brain";

/// The binaries' exit code for a run: 0 when the task finished (or there was
/// no task, only a connection check), 3 when another Freefall's brain refused
/// the run, 1 with the reason on stderr otherwise.
/// Lines already went to stdout, so a failed task still shows its results.
pub fn exit_code(result: Result<(), String>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("error: {e}");
            if e.starts_with(ANOTHER_FREEFALL) {
                ANOTHER_FREEFALL_EXIT
            } else {
                1
            }
        }
    }
}

/// The exit code when another Freefall's brain refused this run: the Start
/// menu entry tells the user to close that Freefall instead of starting a
/// second brain that cannot get the port.
pub const ANOTHER_FREEFALL_EXIT: i32 = 3;

pub fn main(client_name: &str, real: fn() -> Result<Backends, String>) -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let a = match parse_args(&args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let backends = if a.fake {
        fakes::backends(a.private.as_ref().map(|_| FAKE_TARGET)).0
    } else {
        match real() {
            Ok(b) => b,
            Err(e) => {
                eprintln!("{e}");
                return 2;
            }
        }
    };
    let mut hooks = RunHooks::fake();
    if !a.fake {
        hooks.consent = Some(consent::Gate::terminal(a.yes));
    }
    exit_code(run_with_output(client_name, &a, backends, hooks, |line| {
        println!("{line}")
    }))
}

/// What an OS binary adds to [`run`]: the real Private-mode target and the
/// user-input monitor (low-level hooks on Windows).
pub struct RunHooks {
    /// The app instance `--private NAME` binds to.
    pub target: TargetBinding,
    /// User input from the OS monitor. The session owns it and polls it
    /// between brain messages and before every command (Esc twice stops
    /// everything, other input takes over).
    pub user_events: UserMonitor,
    /// The consent step before the first frame. None only for `--fake`
    /// runs, which send the fixture frame, never this computer's screen.
    pub consent: Option<consent::Gate>,
    /// The owner token of the brain this run started itself (Windows starts
    /// the bundled brain). None: the token a launcher put in the environment
    /// for this brain URL, if any (`owner::from_env`).
    pub owner_token: Option<String>,
    /// Opens the microphone for `--voice` (Windows: WASAPI). None: this
    /// client cannot record, and `--voice` is refused before connecting.
    pub mic: Option<MicStart>,
    /// Blocks until the user presses Enter. None: stdin is not a terminal,
    /// and `--voice` is refused before connecting.
    pub enter: Option<WaitEnter>,
    /// Shows a brain confirmation and returns the user's answer. None (the
    /// CLI and every headless run): the core client's policy decides, which
    /// is Deny.
    pub confirm: Option<ConfirmAsk>,
    /// `confirmations` in session.create. None: not sent. The app sends
    /// Some(false) when the user turned safety confirmations off, only for
    /// the brain it started (which proved the owner token).
    pub confirmations: Option<bool>,
    /// The overlay's drawing sink. Some: the client can draw, so
    /// `session.create` advertises the `draw` capability and `ink.draw`
    /// events and draw lines reach the sink. None (the headless clients): no
    /// `draw` capability; draw lines are acknowledged as no-ops.
    pub draw: Option<DrawSink>,
    /// Opens an app, folder or web address for `open` lines outside Dry-run.
    /// Some on Windows (the shell); None (tests, other OSes): refused as
    /// "cannot open apps or folders yet".
    pub open: Option<AppOpener>,
    /// Live mode's devices and controls. None (the headless CLI's `--live`):
    /// no microphone, no speaker (Live sees the screen but does not hear you,
    /// as the README says), no Stop or mute switches. Only read for `--live`.
    pub live: Option<LiveRunHooks>,
    /// Live updates for the UI (state, transcript, activity) as they arrive.
    /// None: only the output lines.
    pub on_live: Option<LiveListener>,
}

/// Live updates to the UI, called on the session's worker thread.
pub type LiveListener = Box<dyn FnMut(&LiveUpdate) + Send>;

/// Opens the speaker for the Live model's voice (`speak` was requested).
pub type VoiceStart = Box<dyn FnOnce() -> Result<Box<dyn VoiceSink>, String> + Send>;

/// What the app adds to a Live run: the microphone and speaker devices and
/// the stop and mute switches the window holds.
pub struct LiveRunHooks {
    /// Microphone for Live: 24 kHz PCM16 30 ms chunks, opened when Live
    /// starts and closed as soon as it ends. None: no microphone (headless).
    pub mic: Option<MicStart>,
    /// The speaker for the agent's voice. None: voice frames are dropped.
    pub voice: Option<VoiceStart>,
    /// Stop (toggle off, Stop, mode change, window close) and mute.
    pub controls: LiveControls,
}

impl Default for LiveRunHooks {
    fn default() -> Self {
        LiveRunHooks {
            mic: None,
            voice: None,
            controls: LiveControls::new(),
        }
    }
}

/// A microphone recording: 24 kHz PCM16 mono chunks (`voice::CHUNK_BYTES`
/// each, the last one maybe shorter) arrive on `chunks` while it runs.
/// `stop` closes the microphone and ends the channel.
pub struct Recording {
    pub chunks: Receiver<Vec<u8>>,
    pub stop: Box<dyn FnOnce() -> Result<(), String>>,
}

/// Opens the microphone, called once the user accepted the recipients.
pub type MicStart = Box<dyn FnOnce() -> Result<Recording, String>>;

/// An open [`Recording`] whose microphone is closed when it is dropped, so
/// leaving [`record`] early after the microphone opened (for example when the
/// Enter thread cannot start) never leaves the recording on.
struct MicGuard {
    chunks: Receiver<Vec<u8>>,
    /// Taken by [`MicGuard::stop`] or by `Drop`, so the closer runs once.
    stop: Option<Box<dyn FnOnce() -> Result<(), String>>>,
}

impl MicGuard {
    fn new(rec: Recording) -> Self {
        MicGuard {
            chunks: rec.chunks,
            stop: Some(rec.stop),
        }
    }

    /// Closes the microphone (once) and reports why not.
    fn stop(&mut self) -> Result<(), String> {
        match self.stop.take() {
            Some(stop) => stop(),
            None => Ok(()),
        }
    }
}

impl Drop for MicGuard {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            // The early error path is already reporting why the run is ending;
            // the microphone is closed whatever its closer says.
            let _ = stop();
        }
    }
}

/// Waits for Enter; runs on a thread of its own while the session goes on.
pub type WaitEnter = Box<dyn FnOnce() -> Result<(), String> + Send>;

/// Enter in this process's terminal; None when stdin is not a terminal (a
/// menu entry, a pipe).
pub fn terminal_enter() -> Option<WaitEnter> {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() {
        return None;
    }
    Some(Box::new(|| {
        let mut line = String::new();
        std::io::stdin()
            .read_line(&mut line)
            .map(|_| ())
            .map_err(|e| format!("cannot read Enter: {e}"))
    }))
}

impl RunHooks {
    /// The hooks of a `--fake` run: the fake target, no user input, no
    /// consent step, no microphone.
    pub fn fake() -> Self {
        RunHooks {
            target: FAKE_TARGET,
            user_events: Box::new(Vec::new),
            consent: None,
            owner_token: None,
            mic: None,
            enter: None,
            confirm: None,
            confirmations: None,
            draw: None,
            open: None,
            live: None,
            on_live: None,
        }
    }
}

/// What the run asks the brain, ready before anything is sent.
enum Request {
    Text(String),
    /// A WAV file, already 24 kHz PCM16 chunks.
    Audio(Vec<Vec<u8>>),
    Mic(MicStart, WaitEnter),
    /// Live mode: one always-on voice + screen session.
    Live,
}

/// Read and check the request before connecting: a bad WAV file, or
/// `--voice` without a microphone or a terminal, stops the run with
/// nothing asked or sent.
fn prepare_request(a: &Args, hooks: &mut RunHooks) -> Result<Option<Request>, String> {
    if a.live {
        return Ok(Some(Request::Live));
    }
    if let Some(text) = &a.text {
        return Ok(Some(Request::Text(text.clone())));
    }
    if let Some(path) = &a.voice_file {
        let bytes = std::fs::read(path).map_err(|e| format!("cannot read {path}: {e}"))?;
        let chunks = voice::wav_chunks(&bytes).map_err(|e| format!("{path}: {e}"))?;
        return Ok(Some(Request::Audio(chunks)));
    }
    if a.voice {
        let mic = hooks.mic.take().ok_or(NO_MIC)?;
        let enter = hooks.enter.take().ok_or(VOICE_NEEDS_TERMINAL)?;
        return Ok(Some(Request::Mic(mic, enter)));
    }
    Ok(None)
}

/// Send every chunk, then `input.audio.end`. Returns the bytes sent.
fn send_audio<T: Transport>(c: &mut Client<T>, chunks: &[Vec<u8>]) -> Result<usize, String> {
    for chunk in chunks {
        c.send_audio(chunk)?;
    }
    c.end_audio()?;
    Ok(chunks.iter().map(Vec::len).sum())
}

/// The most audio one spoken request may send: [`voice::MAX_TALK_S`] seconds
/// of 24 kHz PCM16, the brain's own cap. A chunk that would go past it is
/// not sent and capture ends there, so the brain never sees an overflow and
/// drops the whole recording.
fn talk_limit_bytes() -> usize {
    voice::MAX_TALK_S as usize * 1000 * voice::BYTES_PER_MS
}

/// Record until Enter, sending each chunk as it comes, while the session
/// keeps reading the brain (it closes a socket that leaves its pings
/// unanswered). Esc twice also ends the recording, and then nothing more
/// is sent. Returns the bytes sent.
fn record<T: Transport>(
    c: &mut Client<T>,
    start: MicStart,
    enter: WaitEnter,
    printed_says: &mut usize,
    output: &mut impl FnMut(String),
) -> Result<usize, String> {
    record_capped(c, start, enter, printed_says, output, talk_limit_bytes())
}

/// [`record`] with the byte limit passed in, so tests can reach the limit
/// without holding a microphone for two minutes.
fn record_capped<T: Transport>(
    c: &mut Client<T>,
    start: MicStart,
    enter: WaitEnter,
    printed_says: &mut usize,
    output: &mut impl FnMut(String),
    limit: usize,
) -> Result<usize, String> {
    // A guard, not a bare Recording: if anything below returns early (the
    // Enter thread cannot start), dropping it closes the microphone.
    let mut rec = MicGuard::new(start()?);
    let (done_tx, done_rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("freefall-voice-enter".into())
        .spawn(move || {
            let _ = done_tx.send(enter());
        })
        .map_err(|e| format!("cannot wait for Enter: {e}"))?;
    // One output line like every other status line: the CLI prints it and the
    // desktop app shows "Listening" when it arrives, after the mic really opened.
    output(LISTENING.to_string());
    let mut sent = 0;
    let mut limited = false;
    let mut live = || -> Result<(), String> {
        loop {
            for chunk in rec.chunks.try_iter() {
                if sent + chunk.len() > limit {
                    limited = true;
                    return Ok(());
                }
                c.send_audio(&chunk)?;
                sent += chunk.len();
                if sent >= limit {
                    limited = true;
                    return Ok(());
                }
            }
            match done_rx.try_recv() {
                Ok(result) => return result,
                Err(TryRecvError::Disconnected) => return Err("stopped waiting for Enter".into()),
                Err(TryRecvError::Empty) => {}
            }
            c.poll_user()?;
            if c.stopped() {
                return Ok(());
            }
            c.pump(Duration::from_millis(20))?;
            print_new_says(c, printed_says, output);
        }
    };
    let recorded = live();
    // The microphone closes whatever happened; the rest of the audio goes
    // out only when the recording ended well and under the limit.
    let stopped = rec.stop();
    recorded?;
    stopped?;
    if c.stopped() {
        return Ok(sent);
    }
    if limited {
        // The limit is the brain's own cap: send what was captured and the
        // end; anything after the limit would make the brain drop it all.
        output(format!(
            "voice: reached the {} s limit; recording stopped and the audio so far sent",
            voice::MAX_TALK_S
        ));
        c.end_audio()?;
        return Ok(sent);
    }
    let rest: Vec<Vec<u8>> = rec.chunks.try_iter().collect();
    if sent == 0 && rest.is_empty() {
        return Err("the microphone recorded no audio".into());
    }
    Ok(sent + send_audio(c, &rest)?)
}

/// Connect, send one request, answer the brain until the task ends or time is up.
/// A timeout or a task the brain stopped is an error; its lines are dropped
/// (the binaries use [`run_with_output`], which prints them first).
pub fn run(client_name: &str, a: &Args, backends: Backends) -> Result<Vec<String>, String> {
    run_with(client_name, a, backends, RunHooks::fake())
}

/// [`run`] with a real target and a user-input monitor.
pub fn run_with(client_name: &str, a: &Args, backends: Backends, hooks: RunHooks) -> Result<Vec<String>, String> {
    let mut lines = Vec::new();
    run_with_output(client_name, a, backends, hooks, |line| lines.push(line))?;
    Ok(lines)
}

/// [`run_with`] that hands each line to `output` as it comes, so command
/// results and replies stay visible even when the task fails.
pub fn run_with_output(
    client_name: &str,
    a: &Args,
    backends: Backends,
    mut hooks: RunHooks,
    mut output: impl FnMut(String),
) -> Result<(), String> {
    // Don't submit a task the client would abandon at once. For Live,
    // `--seconds 0` means "until stopped" (the desktop app's Live toggle).
    if a.has_request() && !a.live && a.seconds == 0 {
        return Err(TASK_TIMEOUT.into());
    }
    let mut cfg = ClientConfig::new(client_name);
    // A brain this launch started proves its token before anything is sent
    // (Session::start fails otherwise); any other brain is named unverified.
    cfg.owner_token = hooks.owner_token.clone().or_else(|| owner::from_env(&a.brain));
    let verified = cfg.owner_token.is_some();
    cfg.confirmations = hooks.confirmations;
    cfg.confirm_ask = hooks.confirm.take();
    cfg.mode = a.mode;
    // Drive is a Windows client mode for now: the shared runner keeps the
    // Linux client on dry-run, background and guide.
    if a.mode == Mode::Drive && cfg.platform.as_deref() == Some("linux") {
        return Err(LINUX_NO_DRIVE.into());
    }
    let request = prepare_request(a, &mut hooks)?;
    // A real Drive run asks for its own yes before it connects, so the brain
    // never hears drive_consent from a user who did not type `drive`
    // (`Gate::allow_drive`); without it the run stops and nothing is sent. A
    // bare launch (no request) only checks the connection: it asks nothing,
    // claims no Drive and sends no frame. `--fake` runs post nothing and do
    // not ask.
    let drive = a.mode == Mode::Drive && request.is_some();
    if a.mode == Mode::Drive && !drive {
        cfg.mode = Mode::DryRun;
    }
    if let Some(name) = &a.private {
        // Select once. Capture still checks the bound instance on every frame.
        let display = if cfg.platform.as_deref() == Some("windows") {
            match backends.capture.displays().as_slice() {
                [] => return Err("no display".into()),
                [only] => only.id,
                displays => private_display(hooks.target, displays, &backends.capture.windows())
                    .ok_or_else(|| format!("no visible window of {name:?} on any display"))?,
            }
        } else {
            1
        };
        cfg.scope = CaptureScope::Private {
            display,
            binding: hooks.target,
            name: name.clone(),
        };
    }
    // The typed Drive yes comes before the session exists; `--fake` runs have
    // no gate and post nothing.
    if drive {
        if let Some(gate) = &mut hooks.consent {
            gate.allow_drive(&mut output)?;
        }
        cfg.drive_consent = true;
    }
    let t = WsTransport::connect(&a.brain, Duration::from_secs(5))?;
    // A drawing sink (the desktop app's overlay) is what makes this client
    // able to draw: only then does session.create advertise `draw`.
    cfg.overlay = hooks.draw.is_some();
    let mut c = Client::new(cfg, t, backends);
    // Move the monitor out without moving `hooks` (Live still needs it).
    c.set_user_monitor(std::mem::replace(&mut hooks.user_events, Box::new(Vec::new)));
    if let Some(draw) = hooks.draw.take() {
        c.set_draw_sink(draw);
    }
    if let Some(open) = hooks.open.take() {
        c.set_opener(open);
    }
    let created = c
        .start(Duration::from_secs(5))
        .map_err(|e| drive_refused_hint(a, verified, e))?;
    output(format!("session {} with {}", created.session, created.brain));
    if verified {
        output("brain verified: it is the brain this launch started".into());
    } else {
        output(format!("{NOT_VERIFIED} at {}", a.brain));
    }
    output(disclosure::line(&created, &disclosure::env_base_url));
    // No request, no frame: a bare launch (the Linux menu entry, the Windows
    // Start menu check) only checks the connection and sends no frame. The
    // binaries give such a run the fake backends, so no screen backend (on
    // Wayland, the screen-share dialog) is even opened.
    let Some(request) = request else {
        output(NO_SCREEN_SENT.into());
        return Ok(());
    };
    // Real runs: the user accepts the recipients (the speech-to-text service
    // among them) before the first frame and before any audio.
    if let Some(gate) = &mut hooks.consent {
        // A brain on another machine receives the screen itself.
        let mut recipients = disclosure::recipients(&created, &disclosure::env_base_url);
        recipients.extend(disclosure::brain_recipient(&a.brain));
        // Live streams the screen and the microphone to the Live model's
        // company: name it before Live starts, not only the planner's.
        if a.live {
            let spec = a.live_provider.as_deref().unwrap_or(live::DEFAULT_PROVIDER);
            recipients.extend(disclosure::live_recipient(spec));
        }
        gate.check(&recipients, &mut output)?;
    }
    let sent = c.capture_once()?;
    for line in log_lines("capture", c.log.drain(..)) {
        output(line);
    }
    if !sent {
        // A refused first capture (Private-mode plan or guard) used to leave
        // no trace: the run exited 0 with nothing on screen (#793).
        output("first capture sent no frame".into());
    }
    if matches!(request, Request::Live) {
        let mut printed_says = 0usize;
        let outcome = run_live(&mut c, a, &mut hooks, &mut printed_says, &mut output);
        finish_run(&mut c, &mut printed_says, &mut output);
        return outcome;
    }
    let voice = !matches!(request, Request::Text(_));
    // Replies already printed as they arrived; the rest (if any came in
    // outside the task loop) are printed once below, in arrival order.
    let mut printed_says = 0usize;
    let audio = match request {
        Request::Text(text) => {
            c.send_text(&text)?;
            None
        }
        Request::Audio(chunks) => Some(send_audio(&mut c, &chunks)?),
        Request::Mic(start, enter) => Some(record(&mut c, start, enter, &mut printed_says, &mut output)?),
        Request::Live => unreachable!("Live returned above"),
    };
    if let Some(bytes) = audio
        && !c.stopped()
    {
        output(format!("voice: sent {} ms of audio", bytes / voice::BYTES_PER_MS));
    }
    let start = Instant::now();
    let mut heard = false;
    let outcome = wait_for_task(
        &mut c,
        Duration::from_secs(a.seconds),
        || start.elapsed(),
        |event| match event {
            BrainEvent::TaskUpdated(t) => {
                // The brain names the task after what it heard.
                if voice && !heard && !t.title.trim().is_empty() {
                    heard = true;
                    output(format!("heard: {}", t.title));
                }
            }
            // Stream each reply the moment it arrives, so the app can show
            // and speak it while the task still runs; printed exactly once.
            BrainEvent::Say(s) => {
                printed_says += 1;
                output(format!("say: {}", s.text));
            }
            _ => {}
        },
    );
    // The task is over (done, stopped, timed out or failed): its drawings go
    // from the overlay, and the overlay sink hides.
    finish_run(&mut c, &mut printed_says, &mut output);
    outcome
}

/// The end of every run: drawings cleared, held input released (the Drop
/// does it too, for error paths; this reports what was released), results,
/// replies, refusal hints and the rest of the session log.
fn finish_run<T: Transport>(c: &mut Client<T>, printed_says: &mut usize, output: &mut impl FnMut(String)) {
    c.clear_drawings();
    let released = c.release_input();
    for r in &c.results {
        output(format!(
            "{} ok={} {}",
            r.cmd_id,
            r.ok,
            r.error.as_deref().unwrap_or_default()
        ));
    }
    print_new_says(c, printed_says, output);
    if c.stopped() {
        output("stopped: Esc pressed twice".into());
    }
    if !released.is_empty() {
        output(format!("released: {}", released.join(", ")));
    }
    // Windows Background input refusals, one hint per command (public #900).
    for hint in c.refusal_hints() {
        output(hint);
    }
    // The rest of the session log: capture refusals, brain errors,
    // confirmations and release failures (public #907, #806).
    for line in log_lines("log", c.log.drain(..)) {
        output(line);
    }
}

/// Live mode on an open session (after consent and the first frame):
///
/// - sends `live.start` with the provider and whether to speak the voice;
/// - while `live.state on` holds: streams the microphone's 24 kHz PCM16
///   chunks as `AudioIn` (continuous, one sequence; paused when muted),
///   captures and sends a frame every `1 / fps` seconds at the rate the brain
///   asked for, and answers brain events (commands, confirmations, AX
///   queries, `say`) through the session as usual; `VoiceOut` frames go to
///   the speaker sink installed by the session;
/// - ends at once on Stop ([`LiveControls::stop`]), Esc twice (the session's
///   monitor), `live.state off` (ended by the brain, or an error such as a
///   missing key), the time budget (`--seconds`; 0 = until stopped);
/// - on the way out closes the microphone first, flushes and drops the
///   speaker (`live.stop`), and when it sent `live.stop` itself reads the
///   brain's `live.state off` (up to a second) so the caller sees it.
///
/// Esc twice, Stop and a live `live.state off` are `Ok`: the user's stop is
/// not an error. A `live.state off` with an `error` is `Err("Live: <why>")`.
fn run_live<T: Transport>(
    c: &mut Client<T>,
    a: &Args,
    hooks: &mut RunHooks,
    printed_says: &mut usize,
    output: &mut impl FnMut(String),
) -> Result<(), String> {
    let live = hooks.live.take().unwrap_or_default();
    let controls = live.controls;
    // The microphone opens now (Live needs it; a missing or blocked
    // microphone refuses Live before anything is sent) unless no microphone
    // is hooked (the headless CLI, whose Live sees the screen only).
    let mic = match live.mic {
        Some(start) => Some(start().map_err(|e| format!("Live: microphone unavailable: {e}"))?),
        None => None,
    };
    // Spoken replies are opt-in: only when --speak was asked. A speaker that
    // cannot open is reported once and Live carries on without its voice.
    if a.speak
        && let Some(make) = live.voice
    {
        match make() {
            Ok(sink) => c.set_voice_sink(sink),
            Err(e) => output(format!("speaker: {e} (Live voice is off)")),
        }
    }
    let provider = a.live_provider.clone();
    if let Err(e) = c.start_live(provider.as_deref(), a.speak) {
        if let Some(rec) = mic {
            let _ = (rec.stop)();
        }
        c.clear_voice();
        return Err(e);
    }
    output(format!(
        "live: starting{}",
        provider.as_ref().map(|p| format!(" {p}")).unwrap_or_default()
    ));
    let started = Instant::now();
    let timeout = (a.seconds > 0).then(|| Duration::from_secs(a.seconds));
    let mut last_frame: Option<Instant> = Some(Instant::now());
    let mut ended: Option<Result<(), String>> = None;
    while ended.is_none() {
        // One pass of the loop. An error here (a closed connection, a failed
        // capture) still falls through to the cleanup below, so the
        // microphone and the speaker are never left running.
        let tick = (|| -> Result<Option<Result<(), String>>, String> {
            if controls.stopped() {
                return Ok(Some(Ok(())));
            }
            c.poll_user()?;
            if c.stopped() {
                return Ok(Some(Ok(())));
            }
            if let Some(limit) = timeout
                && started.elapsed() >= limit
            {
                return Ok(Some(Err(TASK_TIMEOUT.into())));
            }
            let event = c.pump(Duration::from_millis(10))?;
            // The microphone streams continuously while Live is on (paused
            // when muted); the chunks are already 30 ms of 24 kHz PCM16 mono.
            if let Some(rec) = &mic {
                for chunk in rec.chunks.try_iter() {
                    if c.live_active() && !controls.muted() {
                        c.send_audio(&chunk)?;
                    }
                }
            }
            // Screen frames at the brain's requested rate, only while Live is on.
            if c.live_active() && last_frame.is_none_or(|t| t.elapsed() >= live::frame_interval(c.live_fps())) {
                c.capture_once()?;
                last_frame = Some(Instant::now());
            }
            let Some(event) = event else {
                return Ok(None);
            };
            match event {
                BrainEvent::LiveState(s) => {
                    if let Some(listener) = hooks.on_live.as_mut() {
                        listener(&LiveUpdate::State(s.clone()));
                    }
                    if s.on {
                        output(format!(
                            "live: on {} ({} fps)",
                            s.provider.as_deref().unwrap_or("live"),
                            live::fps(s.fps)
                        ));
                        last_frame = Some(Instant::now());
                    } else if let Some(why) = s.error.as_deref().filter(|e| !e.trim().is_empty()) {
                        output(format!("live: off: {why}"));
                        return Ok(Some(Err(format!("Live: {why}"))));
                    } else {
                        output("live: off".into());
                        return Ok(Some(Ok(())));
                    }
                }
                BrainEvent::LiveTranscript(t) => {
                    if let Some(listener) = hooks.on_live.as_mut() {
                        listener(&LiveUpdate::Transcript(t.clone()));
                    }
                    if t.is_final == Some(true) {
                        output(format!("live {}: {}", t.role.as_str(), t.text));
                    }
                }
                BrainEvent::LiveActivity(act) => {
                    if let Some(listener) = hooks.on_live.as_mut() {
                        listener(&LiveUpdate::Activity(act.clone()));
                    }
                }
                BrainEvent::Say(s) => {
                    *printed_says += 1;
                    output(format!("say: {}", s.text));
                }
                _ => {}
            }
            Ok(None)
        })();
        match tick {
            Ok(Some(r)) => ended = Some(r),
            Ok(None) => {}
            Err(e) => ended = Some(Err(e)),
        }
    }
    let mut result = ended.unwrap_or(Ok(()));
    // Stop everything first: the microphone closes, the speaker is flushed
    // and dropped, and the brain is told (unless Esc twice already told it
    // through the input NACK).
    if let Some(rec) = mic
        && let Err(e) = (rec.stop)()
        && result.is_ok()
    {
        result = Err(e);
    }
    let asked = c.live_wanted() || c.live_active();
    if let Err(e) = c.stop_live()
        && result.is_ok()
    {
        result = Err(e);
    }
    // We sent live.stop: read the brain's live.state off (and the last words)
    // so the caller and the window see Live end. Esc twice sent the input NACK
    // instead: read the brain's answer for a moment too, so it receives the
    // NACK before the socket closes (a close with unread frames can reset it).
    let waiting_on = if asked && !c.stopped() && result.is_ok() {
        Some(Duration::from_millis(800))
    } else if c.stopped() && result.is_ok() {
        Some(Duration::from_millis(500))
    } else {
        None
    };
    if let Some(wait) = waiting_on {
        let deadline = Instant::now() + wait;
        while Instant::now() < deadline {
            match c.pump(Duration::from_millis(10)) {
                Ok(Some(BrainEvent::LiveState(s))) => {
                    if let Some(listener) = hooks.on_live.as_mut() {
                        listener(&LiveUpdate::State(s.clone()));
                    }
                    if !s.on {
                        output("live: off".into());
                        break;
                    }
                }
                Ok(Some(BrainEvent::LiveTranscript(t))) => {
                    if let Some(listener) = hooks.on_live.as_mut() {
                        listener(&LiveUpdate::Transcript(t.clone()));
                    }
                }
                Ok(Some(BrainEvent::LiveActivity(act))) => {
                    if let Some(listener) = hooks.on_live.as_mut() {
                        listener(&LiveUpdate::Activity(act.clone()));
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
    }
    c.clear_voice();
    result
}

/// The Linux client's refusal for `--mode drive`: its backends have not run
/// the typed-consent Drive flow on a real desktop yet.
pub const LINUX_NO_DRIVE: &str =
    "drive mode is not available in the Linux client yet; use dry-run, background or guide";

/// A brain started by hand (no owner token) refuses a Drive session whose
/// consent it does not grant (`drive_allowed` is off by default): say how to
/// allow it instead of only "brain closed the session". Only that refusal of
/// a real Drive run gets the hint: a brain this run started (`brain_is_ours`),
/// any other error (a brain that is not ours, another Freefall's brain, a
/// timeout), other modes and runs without a request are left as they are.
pub fn drive_refused_hint(a: &Args, brain_is_ours: bool, error: String) -> String {
    if a.mode != Mode::Drive
        || !a.has_request()
        || a.fake
        || brain_is_ours
        || !error.starts_with("brain closed the session")
    {
        return error;
    }
    format!(
        "{error}\nDrive mode needs the brain this Freefall started: run freefall-windows from a \
         terminal without --brain (close any other Freefall first) so it starts its own brain, or \
         set drive_allowed = true in the config of a brain started by hand. Dry-run, Background and \
         Guide work with any brain."
    )
}

/// Session log lines for the terminal, each with `prefix`. A run whose
/// target stays hidden logs the same refusal on every capture, so repeats
/// in a row print once with a count.
pub fn log_lines(prefix: &str, log: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut runs: Vec<(String, usize)> = Vec::new();
    for line in log {
        match runs.last_mut() {
            Some((last, n)) if *last == line => *n += 1,
            _ => runs.push((line, 1)),
        }
    }
    runs.into_iter()
        .map(|(line, n)| match n {
            1 => format!("{prefix}: {line}"),
            n => format!("{prefix}: {line} (x{n})"),
        })
        .collect()
}

/// Print every `say: <text>` reply not printed yet, in arrival order.
fn print_new_says<T: Transport>(c: &Client<T>, printed: &mut usize, output: &mut impl FnMut(String)) {
    for s in c.said.iter().skip(*printed) {
        output(format!("say: {s}"));
    }
    *printed = c.said.len();
}

/// Answer the brain until the task ends. `Ok` when it is done or the user
/// pressed Esc twice (their own stop, reported as a line); an error when the
/// brain stopped it or `budget` ran out. Polls take the remaining budget, so a
/// huge `--seconds` never overflows an `Instant`.
/// `on_event` gets every brain event as it is handled (task titles for a
/// spoken request, replies to stream).
fn wait_for_task<T: Transport>(
    c: &mut Client<T>,
    budget: Duration,
    mut elapsed: impl FnMut() -> Duration,
    mut on_event: impl FnMut(&BrainEvent),
) -> Result<(), String> {
    let mut last_frame = Duration::ZERO;
    loop {
        let remaining = budget.saturating_sub(elapsed());
        if remaining.is_zero() {
            break;
        }
        c.poll_user()?;
        if c.stopped() {
            return Ok(());
        }
        let event = c.pump(remaining.min(Duration::from_millis(100)))?;
        if let Some(event) = &event {
            on_event(event);
        }
        if c.stopped() {
            return Ok(()); // Esc twice while a batch ran
        }
        match event {
            Some(BrainEvent::TaskUpdated(t)) => match t.state.as_str() {
                "done" => return Ok(()),
                "stopped" => return Err("task stopped".into()),
                _ => {}
            },
            // The brain refused the request before any task existed: no task
            // will ever end, so stop now with its words instead of waiting
            // out --seconds and saying "timed out".
            Some(BrainEvent::Error(e)) if REFUSED_REQUEST.contains(&e.code.as_str()) => return Err(e.message),
            _ => {}
        }
        // A read can cross both the refresh interval and the task timeout.
        let now = elapsed();
        if now >= budget {
            break;
        }
        if now.saturating_sub(last_frame) >= Duration::from_secs(1) {
            c.capture_once()?;
            last_frame = elapsed();
        }
    }
    Err(TASK_TIMEOUT.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_lines_prefix_each_line_and_count_repeats() {
        // public #907: a hidden Private-mode target logs one refusal per
        // capture; the exit print says it once with a count.
        let log = [
            "no frame: NoTargetWindow",
            "no frame: NoTargetWindow",
            "brain error x: y",
            "no frame: NoTargetWindow",
        ];
        assert_eq!(
            log_lines("log", log.map(String::from)),
            [
                "log: no frame: NoTargetWindow (x2)",
                "log: brain error x: y",
                "log: no frame: NoTargetWindow",
            ]
        );
        assert!(log_lines("capture", Vec::new()).is_empty());
    }

    #[test]
    fn a_session_with_an_owner_token_needs_the_brains_matching_proof() {
        use crate::protocol::{encode, ev};
        use crate::transport::{Incoming, mem_pair};
        use serde_json::{Value, json};

        let token = "k".repeat(64);
        // `answer`: what the brain puts in owner_proof for the nonce it got.
        let start = |answer: fn(&str, &str) -> Option<String>| {
            let (transport, mut brain) = mem_pair();
            let brain_token = token.clone();
            let brain_side = std::thread::spawn(move || {
                let Ok(Some(Incoming::Text(create))) = brain.recv(Duration::from_secs(5)) else {
                    panic!("no session.create");
                };
                let create: Value = serde_json::from_str(&create).unwrap();
                let data = &create["data"];
                let nonce = data["owner_nonce"].as_str().unwrap().to_string();
                assert_eq!(nonce.len(), 64);
                assert_eq!(
                    data["owner_proof"].as_str().unwrap(),
                    owner::proof(&brain_token, owner::Role::App, &nonce),
                    "the client proves the token, never sends it"
                );
                assert!(!create.to_string().contains(&brain_token));
                let mut created = json!({"session": "s_1", "brain": "test"});
                if let Some(p) = answer(&brain_token, &nonce) {
                    created["owner_proof"] = p.into();
                }
                brain
                    .send_text(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created))
                    .unwrap();
            });
            let mut cfg = ClientConfig::new("test");
            cfg.owner_token = Some(token.clone());
            let mut c = Client::new(cfg, transport, fakes::backends(None).0);
            let result = c.start(Duration::from_secs(5)).map(|_| ());
            brain_side.join().unwrap();
            result
        };
        assert_eq!(start(|t, n| Some(owner::proof(t, owner::Role::Brain, n))), Ok(()));
        let not_ours = Err(crate::session::NOT_OURS.to_string());
        assert_eq!(start(|_, _| None), not_ours, "a brain without the token");
        // The app's proof sent back (a replay) is not the brain's.
        assert_eq!(start(|t, n| Some(owner::proof(t, owner::Role::App, n))), not_ours);
    }

    #[test]
    fn nothing_the_brain_sends_before_its_proof_is_acted_on() {
        use crate::protocol::{encode, ev};
        use crate::transport::{Incoming, mem_pair};
        use serde_json::{Value, json};

        let token = "k".repeat(64);
        let (transport, mut brain) = mem_pair();
        let brain_token = token.clone();
        let brain_side = std::thread::spawn(move || {
            let Ok(Some(Incoming::Text(create))) = brain.recv(Duration::from_secs(5)) else {
                panic!("no session.create");
            };
            let create: Value = serde_json::from_str(&create).unwrap();
            let nonce = create["data"]["owner_nonce"].as_str().unwrap().to_string();
            // Before session.created: a click, an element query and a
            // confirmation. A brain that is not ours must not get any of them run.
            let click = json!({"cmds": [{"cmd_id": "c_1", "line": "click 10 10", "mode": "background"}]});
            brain
                .send_text(encode(ev::COMMANDS, Some("s_1"), 0.0, 1, &click))
                .unwrap();
            let query = json!({"query_id": "q_1"});
            brain
                .send_text(encode(ev::AX_QUERY, Some("s_1"), 0.0, 2, &query))
                .unwrap();
            let confirm = json!({"confirm_id": "k_1", "summary": "send it", "countdown_s": 5.0});
            brain
                .send_text(encode(ev::CONFIRM_REQUEST, Some("s_1"), 0.0, 3, &confirm))
                .unwrap();
            let proof = owner::proof(&brain_token, owner::Role::Brain, &nonce);
            let created = json!({"session": "s_1", "brain": "test", "owner_proof": proof});
            brain
                .send_text(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 4, &created))
                .unwrap();
            // Everything the client sent after its session.create.
            let mut sent = Vec::new();
            while let Ok(Some(Incoming::Text(t))) = brain.recv(Duration::from_millis(300)) {
                sent.push(t);
            }
            sent
        });
        let (backends, h) = fakes::backends(Some(FAKE_TARGET));
        let mut cfg = ClientConfig::new("test");
        cfg.owner_token = Some(token);
        cfg.mode = Mode::Background;
        cfg.confirm = crate::safety::ConfirmPolicy::Approve;
        let mut c = Client::new(cfg, transport, backends);
        let created = c.start(Duration::from_secs(5)).unwrap();
        assert_eq!(created.session, "s_1");
        drop(c);
        let sent = brain_side.join().unwrap();
        assert!(sent.is_empty(), "nothing went back to the brain: {sent:?}");
        assert!(h.posted.borrow().is_empty(), "no input was posted");
        assert!(h.ax_reads.borrow().is_empty(), "no element table was read");
    }

    #[test]
    fn an_unverified_brain_cannot_run_commands_sent_before_session_created() {
        use crate::protocol::{encode, ev};
        use crate::transport::{Incoming, mem_pair};
        use serde_json::json;

        let (transport, mut brain) = mem_pair();
        let brain_side = std::thread::spawn(move || {
            let Ok(Some(Incoming::Text(create))) = brain.recv(Duration::from_secs(5)) else {
                panic!("no session.create");
            };
            assert!(create.contains("\"session.create\""));
            // Before session.created: a command, an element query and a confirmation.
            let cmd = json!({"cmds": [{"cmd_id": "c_1", "line": "open \"Safari\"", "mode": "background"}]});
            brain
                .send_text(encode(ev::COMMANDS, Some("s_1"), 0.0, 1, &cmd))
                .unwrap();
            let query = json!({"query_id": "q_1"});
            brain
                .send_text(encode(ev::AX_QUERY, Some("s_1"), 0.0, 2, &query))
                .unwrap();
            let confirm = json!({"confirm_id": "k_1", "summary": "send it", "countdown_s": 5.0});
            brain
                .send_text(encode(ev::CONFIRM_REQUEST, Some("s_1"), 0.0, 3, &confirm))
                .unwrap();
            let created = json!({"session": "s_1", "brain": "test"});
            brain
                .send_text(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 4, &created))
                .unwrap();
            // Everything the client sent after its session.create.
            let mut sent = Vec::new();
            while let Ok(Some(Incoming::Text(t))) = brain.recv(Duration::from_millis(300)) {
                sent.push(t);
            }
            sent
        });
        let (backends, h) = fakes::backends(None);
        let mut cfg = ClientConfig::new("test");
        cfg.mode = Mode::Drive;
        cfg.drive_consent = true;
        let mut c = Client::new(cfg, transport, backends);
        let created = c.start(Duration::from_secs(5)).unwrap();
        assert_eq!(created.session, "s_1");
        assert!(
            c.results.is_empty(),
            "a command sent before session.created never ran: {:?}",
            c.results
        );
        drop(c);
        let sent = brain_side.join().unwrap();
        assert!(sent.is_empty(), "nothing went back to the brain: {sent:?}");
        assert!(h.posted.borrow().is_empty(), "no input was posted");
    }

    #[test]
    fn a_brain_that_serves_another_freefall_is_named_plainly() {
        use crate::session::ANOTHER_FREEFALL;
        assert_eq!(exit_code(Err(ANOTHER_FREEFALL.into())), ANOTHER_FREEFALL_EXIT);
        assert_eq!(exit_code(Err("cannot reach the brain: refused".into())), 1);
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    /// What a stub brain received: whether anything connected at all, frames,
    /// the kinds of text messages, and the data of every `session.create`.
    struct Received {
        connected: bool,
        /// Screen frames.
        frames: usize,
        kinds: Vec<String>,
        creates: Vec<serde_json::Value>,
        /// Audio chunks: their sequence numbers and their bytes in order.
        audio_seqs: Vec<u32>,
        audio: Vec<u8>,
        /// The requests and media in the order they came: 's' screen frame,
        /// 'a' audio chunk, 'e' input.audio.end, 't' input.text.append.
        order: String,
    }

    /// A WebSocket brain on a free loopback port that answers
    /// `session.created` with `created` and ends any task at once: a typed one
    /// at `input.text.append`, a spoken one at `input.audio.end` (titled with
    /// what it "heard"). It gives up after a second without a connection, so a
    /// run refused before it connects does not hang the test.
    fn stub_brain(created: serde_json::Value) -> (String, std::thread::JoinHandle<Received>) {
        use crate::media::{self, MediaKind};
        use crate::protocol::{encode, ev};
        use tungstenite::Message;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("ws://{}/v1/session", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let mut got = Received {
                connected: false,
                frames: 0,
                kinds: Vec::new(),
                creates: Vec::new(),
                audio_seqs: Vec::new(),
                audio: Vec::new(),
                order: String::new(),
            };
            let deadline = Instant::now() + Duration::from_secs(1);
            let stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
                    Err(_) => return got,
                }
            };
            got.connected = true;
            stream.set_nonblocking(false).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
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
                        let done = |title: &str| {
                            let task = serde_json::json!({"task_id": 1, "state": "done", "title": title});
                            Some(encode(ev::TASK_UPDATED, Some("s_1"), 1.0, 2, &task))
                        };
                        let reply = match kind.as_str() {
                            ev::SESSION_CREATE => Some(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created)),
                            ev::INPUT_TEXT_APPEND => {
                                got.order.push('t');
                                done("t")
                            }
                            ev::INPUT_AUDIO_END => {
                                assert_eq!(v["data"], serde_json::json!({}));
                                got.order.push('e');
                                done("open the notes")
                            }
                            _ => None,
                        };
                        got.kinds.push(kind);
                        if let Some(reply) = reply {
                            ws.send(Message::text(reply)).unwrap();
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

    /// What [`scripted_brain`] received and when it ended the task.
    struct Scripted {
        connected: bool,
        creates: Vec<serde_json::Value>,
        confirm_replies: Vec<serde_json::Value>,
        done_at: Option<Instant>,
    }

    /// A WebSocket brain on loopback: answers `session.created`; after the
    /// request it sends `confirm.request` (when `confirm` is Some, with that
    /// `countdown_s`) and waits for `confirm.reply`, then sends each of
    /// `says` and, after `hold`, ends the task. `done_at` records when the
    /// done event went out.
    fn scripted_brain(
        confirm: Option<f64>,
        says: &'static [&'static str],
        hold: Duration,
    ) -> (String, std::thread::JoinHandle<Scripted>) {
        use crate::protocol::{encode, ev};
        use serde_json::{Value, json};
        use tungstenite::Message;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("ws://{}/v1/session", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let mut got = Scripted {
                connected: false,
                creates: Vec::new(),
                confirm_replies: Vec::new(),
                done_at: None,
            };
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
            stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            let mut seq = 0u64;
            let mut waiting_confirm = false;
            let finish = |ws: &mut tungstenite::WebSocket<std::net::TcpStream>, seq: &mut u64| {
                *seq += 1;
                let task = json!({"task_id": 1, "state": "done", "title": "t"});
                ws.send(Message::text(encode(ev::TASK_UPDATED, Some("s_1"), 1.0, *seq, &task)))
                    .unwrap();
            };
            while let Ok(msg) = ws.read() {
                let Message::Text(text) = msg else {
                    if matches!(msg, Message::Close(_)) {
                        break;
                    }
                    continue;
                };
                let v: Value = serde_json::from_str(&text).unwrap();
                let kind = v["type"].as_str().unwrap_or_default().to_string();
                if kind == ev::SESSION_CREATE {
                    got.creates.push(v["data"].clone());
                    seq += 1;
                    let created = json!({"session": "s_1", "brain": "test",
                        "provider": "anthropic:claude-sonnet-5", "decider": "local", "stt": "off"});
                    ws.send(Message::text(encode(
                        ev::SESSION_CREATED,
                        Some("s_1"),
                        0.0,
                        seq,
                        &created,
                    )))
                    .unwrap();
                } else if kind == ev::INPUT_TEXT_APPEND && confirm.is_some() {
                    waiting_confirm = true;
                    seq += 1;
                    let req = json!({"confirm_id": "k1", "cmd_id": "c1",
                        "summary": "press return (send)", "countdown_s": confirm.unwrap()});
                    ws.send(Message::text(encode(ev::CONFIRM_REQUEST, Some("s_1"), 0.5, seq, &req)))
                        .unwrap();
                } else if kind == ev::CONFIRM_REPLY && waiting_confirm {
                    got.confirm_replies.push(v["data"].clone());
                    waiting_confirm = false;
                    for say in says {
                        seq += 1;
                        let s = json!({"text": say});
                        ws.send(Message::text(encode(ev::SAY, Some("s_1"), 0.6, seq, &s)))
                            .unwrap();
                    }
                    if !hold.is_zero() {
                        std::thread::sleep(hold);
                    }
                    finish(&mut ws, &mut seq);
                    got.done_at = Some(Instant::now());
                } else if kind == ev::INPUT_TEXT_APPEND {
                    for say in says {
                        seq += 1;
                        let s = json!({"text": say});
                        ws.send(Message::text(encode(ev::SAY, Some("s_1"), 0.6, seq, &s)))
                            .unwrap();
                    }
                    if !hold.is_zero() {
                        std::thread::sleep(hold);
                    }
                    finish(&mut ws, &mut seq);
                    got.done_at = Some(Instant::now());
                }
            }
            got
        });
        (url, handle)
    }

    #[test]
    fn a_ui_confirm_callback_decides_and_no_answer_is_denied() {
        let run = |hooks: RunHooks| -> (Vec<String>, Scripted) {
            let (url, brain) = scripted_brain(Some(60.0), &[], Duration::ZERO);
            let a = parse_args(&s(&["--fake", "--brain", &url, "--text", "hi", "--seconds", "5"])).unwrap();
            let mut out = Vec::new();
            run_with_output("test", &a, fakes::backends(None).0, hooks, |l| out.push(l)).unwrap();
            (out, brain.join().unwrap())
        };
        // Headless (no callback): denied as before.
        let (_, got) = run(RunHooks::fake());
        assert_eq!(
            got.confirm_replies,
            [serde_json::json!({"confirm_id": "k1", "approved": false})]
        );
        // The UI callback says yes or no; the approval is its answer.
        for approve in [true, false] {
            let mut hooks = RunHooks::fake();
            let asked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let count = asked.clone();
            hooks.confirm = Some(Box::new(move |r| {
                assert_eq!(r.confirm_id, "k1");
                assert_eq!(r.summary, "press return (send)");
                assert_eq!(r.countdown_s, 60.0);
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                approve
            }));
            let (out, got) = run(hooks);
            assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(
                got.confirm_replies,
                [serde_json::json!({"confirm_id": "k1", "approved": approve})],
                "{out:?}"
            );
        }
        // No answer (the UI's reply channel is dropped or times out): denied.
        let mut hooks = RunHooks::fake();
        let (tx, rx) = mpsc::channel::<bool>();
        hooks.confirm = Some(Box::new(move |_| {
            rx.recv_timeout(Duration::from_millis(40)).unwrap_or(false)
        }));
        drop(tx);
        let (out, got) = run(hooks);
        assert_eq!(
            got.confirm_replies,
            [serde_json::json!({"confirm_id": "k1", "approved": false})],
            "{out:?}"
        );
    }

    #[test]
    fn replies_stream_once_as_they_arrive_before_the_task_ends() {
        let (url, brain) = scripted_brain(None, &["First reply.", "Second reply."], Duration::from_millis(150));
        let a = parse_args(&s(&["--fake", "--brain", &url, "--text", "hi", "--seconds", "5"])).unwrap();
        let mut out = Vec::new();
        let mut seen_at: Vec<Instant> = Vec::new();
        run_with_output("test", &a, fakes::backends(None).0, RunHooks::fake(), |l| {
            if l.starts_with("say: ") {
                seen_at.push(Instant::now());
            }
            out.push(l);
        })
        .unwrap();
        let got = brain.join().unwrap();
        let says: Vec<&String> = out.iter().filter(|l| l.starts_with("say: ")).collect();
        assert_eq!(
            says,
            ["say: First reply.", "say: Second reply."],
            "each reply once, in arrival order: {out:?}"
        );
        assert_eq!(seen_at.len(), 2, "printed as they arrived, not again at the end");
        let done = got.done_at.expect("the task ended");
        assert!(
            seen_at.iter().all(|t| *t < done),
            "both replies reached the output before the task ended: {seen_at:?} vs {done:?}"
        );
        let last_say = out.iter().rposition(|l| l.starts_with("say: ")).unwrap();
        assert!(
            out.iter().skip(last_say + 1).all(|l| !l.starts_with("say: ")),
            "no reply is printed twice: {out:?}"
        );
    }

    fn anthropic_brain() -> serde_json::Value {
        serde_json::json!({
            "session": "s_1", "brain": "freefall/0.2",
            "provider": "anthropic:claude-sonnet-5", "decider": "local", "stt": "off", "voice_local": false
        })
    }

    /// The hooks of a real run, with a consent gate that answers `answers`
    /// in order and records each question.
    fn real_hooks(
        path: &std::path::Path,
        answers: &[Option<&str>],
    ) -> (RunHooks, std::rc::Rc<std::cell::RefCell<Vec<String>>>) {
        real_hooks_with(path, false, answers)
    }

    /// [`real_hooks`] with `yes` as the gate's `--yes`.
    fn real_hooks_with(
        path: &std::path::Path,
        yes: bool,
        answers: &[Option<&str>],
    ) -> (RunHooks, std::rc::Rc<std::cell::RefCell<Vec<String>>>) {
        let asked = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let log = asked.clone();
        let mut answers: Vec<Option<String>> = answers.iter().rev().map(|a| a.map(String::from)).collect();
        let gate = consent::Gate::new(
            Some(path.to_path_buf()),
            yes,
            Box::new(move |q: &str| {
                log.borrow_mut().push(q.to_string());
                answers.pop().flatten()
            }),
        );
        let hooks = RunHooks {
            consent: Some(gate),
            ..RunHooks::fake()
        };
        (hooks, asked)
    }

    fn consent_file(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("freefall-runner-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join(consent::FILE)
    }

    #[test]
    fn a_bare_launch_connects_and_sends_no_frame() {
        // The Linux menu entry runs `freefall` with no arguments: it used to
        // send one full-screen frame before looking at --text.
        let (url, brain) = stub_brain(anthropic_brain());
        let a = parse_args(&s(&["--brain", &url])).unwrap();
        let path = consent_file("bare");
        let (hooks, asked) = real_hooks(&path, &[]);
        let mut out = Vec::new();
        run_with_output("test", &a, fakes::backends(None).0, hooks, |l| out.push(l)).unwrap();
        let got = brain.join().unwrap();
        assert_eq!(got.frames, 0, "{out:?}");
        assert_eq!(got.kinds, [crate::protocol::ev::SESSION_CREATE]);
        assert!(
            out.iter().any(|l| l.starts_with("connected, no screen sent")),
            "{out:?}"
        );
        assert!(asked.borrow().is_empty(), "nothing to consent to");
    }

    #[test]
    fn a_real_run_names_the_recipients_and_waits_for_a_yes_before_the_first_frame() {
        let path = consent_file("ask");
        let args = |url: &str| parse_args(&s(&["--brain", url, "--text", "hi", "--seconds", "5"])).unwrap();

        // No one answers (no terminal): no frame, no request.
        let (url, brain) = stub_brain(anthropic_brain());
        let (hooks, asked) = real_hooks(&path, &[None]);
        let err = run_with_output("test", &args(&url), fakes::backends(None).0, hooks, |_| {}).unwrap_err();
        let got = brain.join().unwrap();
        assert!(err.starts_with("no screen sent"), "{err}");
        assert_eq!(got.frames, 0);
        assert_eq!(got.kinds, [crate::protocol::ev::SESSION_CREATE]);
        assert!(asked.borrow()[0].contains("to Anthropic"), "{:?}", asked.borrow());
        assert!(!path.exists());

        // Enter: the frame and the request go out, and the yes is kept.
        let (url, brain) = stub_brain(anthropic_brain());
        let (hooks, _) = real_hooks(&path, &[Some("\n")]);
        let mut out = Vec::new();
        run_with_output("test", &args(&url), fakes::backends(None).0, hooks, |l| out.push(l)).unwrap();
        let got = brain.join().unwrap();
        assert!(got.frames >= 1, "{out:?}");
        assert!(out.contains(&"consent: accepted for Anthropic".to_string()), "{out:?}");
        assert!(got.audio.is_empty() && got.order.ends_with('t'), "{}", got.order);
        assert!(
            out.iter().all(|l| !l.starts_with("heard:") && !l.starts_with("voice:")),
            "typed: {out:?}"
        );

        // The same recipients on the next run: no question.
        let (url, brain) = stub_brain(anthropic_brain());
        let (hooks, asked) = real_hooks(&path, &[]);
        run_with_output("test", &args(&url), fakes::backends(None).0, hooks, |_| {}).unwrap();
        assert!(brain.join().unwrap().frames >= 1);
        assert!(asked.borrow().is_empty());

        // A hosted safety check adds OpenAI: ask again before any frame.
        let mut more = anthropic_brain();
        more["decider"] = "openai:gpt-6-luna".into();
        let (url, brain) = stub_brain(more);
        let (hooks, asked) = real_hooks(&path, &[Some("n\n")]);
        let err = run_with_output("test", &args(&url), fakes::backends(None).0, hooks, |_| {}).unwrap_err();
        assert_eq!(err, "no screen sent: you did not accept");
        assert_eq!(brain.join().unwrap().frames, 0);
        assert!(asked.borrow()[0].contains("OpenAI is new"), "{:?}", asked.borrow());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_real_drive_run_types_drive_before_it_connects() {
        let path = consent_file("drive");
        let args = |url: &str| {
            parse_args(&s(&[
                "--brain",
                url,
                "--mode",
                "drive",
                "--text",
                "hi",
                "--seconds",
                "5",
            ]))
            .unwrap()
        };

        // --yes accepts the recipients, not Drive mode: a wrong word stops the
        // run before it connects, so the brain hears nothing at all.
        let (url, brain) = stub_brain(anthropic_brain());
        let (hooks, asked) = real_hooks_with(&path, true, &[Some("yes\n")]);
        let err = run_with_output("test", &args(&url), fakes::backends(None).0, hooks, |_| {}).unwrap_err();
        let got = brain.join().unwrap();
        assert_eq!(err, "drive mode not allowed: you did not type drive");
        assert!(!got.connected, "nothing reached the brain before the typed word");
        assert_eq!(asked.borrow().len(), 1);
        assert!(
            asked.borrow()[0].contains("moves your real mouse"),
            "{:?}",
            asked.borrow()
        );

        // No terminal: refused before connecting too, and nothing is kept.
        let (url, brain) = stub_brain(anthropic_brain());
        let (hooks, asked) = real_hooks(&path, &[]);
        let err = run_with_output("test", &args(&url), fakes::backends(None).0, hooks, |_| {}).unwrap_err();
        assert!(
            err.starts_with("drive mode not allowed") && err.contains("no terminal"),
            "{err}"
        );
        assert!(!brain.join().unwrap().connected);
        assert_eq!(asked.borrow().len(), 1);
        assert!(!path.exists(), "a refused Drive answer keeps nothing");

        // Typed drive first, then the recipients Enter; the session claims
        // drive_consent only now, and the frame goes out after both.
        let (url, brain) = stub_brain(anthropic_brain());
        let (hooks, asked) = real_hooks(&path, &[Some("drive\n"), Some("\n")]);
        let mut out = Vec::new();
        run_with_output("test", &args(&url), fakes::backends(None).0, hooks, |l| out.push(l)).unwrap();
        let got = brain.join().unwrap();
        assert!(got.connected && got.frames >= 1, "{out:?}");
        assert_eq!(
            got.kinds.first().map(String::as_str),
            Some(crate::protocol::ev::SESSION_CREATE)
        );
        assert_eq!(got.creates[0]["mode"], "drive");
        assert_eq!(got.creates[0]["drive_consent"], true);
        assert!(
            out.contains(&"consent: drive mode allowed for this run".to_string()),
            "{out:?}"
        );
        assert!(out.contains(&"consent: accepted for Anthropic".to_string()), "{out:?}");
        assert_eq!(asked.borrow().len(), 2, "{:?}", asked.borrow());
        assert!(
            asked.borrow()[0].contains("Type drive"),
            "Drive is asked first: {:?}",
            asked.borrow()
        );
        assert!(
            asked.borrow()[1].contains("Press Enter to accept"),
            "{:?}",
            asked.borrow()
        );

        // The recipients yes was kept, the Drive yes was not: the next run
        // asks only the Drive question again and goes ahead on one answer.
        let (url, brain) = stub_brain(anthropic_brain());
        let (hooks, asked) = real_hooks(&path, &[Some("drive\n")]);
        let mut out = Vec::new();
        run_with_output("test", &args(&url), fakes::backends(None).0, hooks, |l| out.push(l)).unwrap();
        assert!(brain.join().unwrap().frames >= 1, "{out:?}");
        assert_eq!(
            asked.borrow().len(),
            1,
            "only the drive question again: {:?}",
            asked.borrow()
        );
        assert!(asked.borrow()[0].contains("Type drive"), "{:?}", asked.borrow());
        assert!(out.iter().any(|l| l.contains("accepted on an earlier run")), "{out:?}");

        // Without an answer the next run stops before connecting.
        let (url, brain) = stub_brain(anthropic_brain());
        let (hooks, _) = real_hooks(&path, &[]);
        let err = run_with_output("test", &args(&url), fakes::backends(None).0, hooks, |_| {}).unwrap_err();
        assert!(
            err.starts_with("drive mode not allowed") && err.contains("no terminal"),
            "{err}"
        );
        assert!(!brain.join().unwrap().connected);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_real_drive_run_that_refuses_the_recipients_sends_nothing() {
        let path = consent_file("drive-refuse-recipients");
        let args = |url: &str| {
            parse_args(&s(&[
                "--brain",
                url,
                "--mode",
                "drive",
                "--text",
                "hi",
                "--seconds",
                "5",
            ]))
            .unwrap()
        };
        let (url, brain) = stub_brain(anthropic_brain());
        let (hooks, asked) = real_hooks(&path, &[Some("drive\n"), Some("n\n")]);
        let err = run_with_output("test", &args(&url), fakes::backends(None).0, hooks, |_| {}).unwrap_err();
        let got = brain.join().unwrap();
        assert_eq!(err, "no screen sent: you did not accept");
        assert!(got.connected, "the typed Drive opened the session");
        assert_eq!(got.kinds, [crate::protocol::ev::SESSION_CREATE]);
        assert_eq!(got.frames, 0, "no frame without the recipients yes");
        assert_eq!(got.creates[0]["mode"], "drive");
        assert_eq!(asked.borrow().len(), 2, "{:?}", asked.borrow());
        assert!(!path.exists(), "nothing is kept");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_bare_drive_launch_checks_the_connection_without_asking_or_claiming_drive() {
        let (url, brain) = stub_brain(anthropic_brain());
        let a = parse_args(&s(&["--brain", &url, "--mode", "drive"])).unwrap();
        let path = consent_file("bare-drive");
        let (hooks, asked) = real_hooks(&path, &[]);
        let mut out = Vec::new();
        run_with_output("test", &a, fakes::backends(None).0, hooks, |l| out.push(l)).unwrap();
        let got = brain.join().unwrap();
        assert!(got.connected);
        assert_eq!(got.frames, 0, "{out:?}");
        assert_eq!(got.kinds, [crate::protocol::ev::SESSION_CREATE]);
        assert_eq!(got.creates[0]["mode"], "dry-run", "a connection check claims no Drive");
        assert_ne!(got.creates[0]["drive_consent"], true, "{}", got.creates[0]);
        assert!(asked.borrow().is_empty(), "nothing to consent to");
        assert!(
            out.iter().any(|l| l.starts_with("connected, no screen sent")),
            "{out:?}"
        );
    }

    #[test]
    fn a_fake_drive_run_runs_without_asking() {
        let (url, brain) = stub_brain(anthropic_brain());
        let a = parse_args(&s(&[
            "--fake",
            "--brain",
            &url,
            "--mode",
            "drive",
            "--text",
            "hi",
            "--seconds",
            "5",
        ]))
        .unwrap();
        let mut out = Vec::new();
        run_with_output("test", &a, fakes::backends(None).0, RunHooks::fake(), |l| out.push(l)).unwrap();
        let got = brain.join().unwrap();
        assert!(got.connected && got.frames >= 1, "{out:?}");
        assert_eq!(got.creates[0]["mode"], "drive");
        assert_eq!(got.creates[0]["drive_consent"], true);
        assert!(
            out.iter().all(|l| !l.starts_with("consent:")),
            "fake runs do not ask: {out:?}"
        );
    }

    #[test]
    fn the_linux_client_still_refuses_drive() {
        let (url, brain) = stub_brain(anthropic_brain());
        let a = parse_args(&s(&["--brain", &url, "--mode", "drive", "--text", "hi"])).unwrap();
        let path = consent_file("linux-drive");
        let (hooks, asked) = real_hooks(&path, &[]);
        let err = run_with_output("freefall-linux/0.3", &a, fakes::backends(None).0, hooks, |_| {}).unwrap_err();
        assert_eq!(err, LINUX_NO_DRIVE);
        assert!(
            !brain.join().unwrap().connected,
            "refused before anything is asked or sent"
        );
        assert!(asked.borrow().is_empty());
    }

    #[test]
    fn a_brain_that_does_not_grant_drive_says_how_to_allow_it() {
        let url = "ws://127.0.0.1:8765/v1/session";
        let closed = "brain closed the session: invalid session.create or missing consent".to_string();
        let drive = parse_args(&s(&["--mode", "drive", "--text", "hi", "--brain", url])).unwrap();
        let hinted = drive_refused_hint(&drive, false, closed.clone());
        assert!(hinted.starts_with(&closed), "{hinted}");
        assert!(hinted.contains("drive_allowed = true"), "{hinted}");
        assert!(
            hinted.contains("run freefall-windows from a terminal without --brain"),
            "{hinted}"
        );
        assert!(!hinted.contains("Start menu"), "{hinted}");
        // A brain this run started, other modes, a bare launch, fake runs and
        // any other error are left as they are.
        let bare = parse_args(&s(&["--mode", "drive", "--brain", url])).unwrap();
        let fake = parse_args(&s(&["--fake", "--mode", "drive", "--text", "hi", "--brain", url])).unwrap();
        let dry = parse_args(&s(&["--text", "hi", "--brain", url])).unwrap();
        for (a, ours, error) in [
            (&drive, true, closed.clone()),
            (&bare, false, closed.clone()),
            (&fake, false, closed.clone()),
            (&dry, false, closed.clone()),
            (&drive, false, "cannot reach the brain: refused".to_string()),
            (&drive, false, crate::session::ANOTHER_FREEFALL.to_string()),
        ] {
            assert_eq!(drive_refused_hint(a, ours, error.clone()), error);
        }
    }

    #[test]
    fn yes_is_a_flag() {
        assert!(parse_args(&s(&["--yes"])).unwrap().yes);
        assert!(!parse_args(&s(&[])).unwrap().yes);
    }

    #[test]
    fn one_request_per_run_typed_or_spoken() {
        let voice = parse_args(&s(&["--voice"])).unwrap();
        assert!(voice.voice && voice.has_request());
        let file = parse_args(&s(&["--voice-file", "a.wav"])).unwrap();
        assert_eq!(file.voice_file.as_deref(), Some("a.wav"));
        assert!(file.has_request());
        assert!(
            !parse_args(&s(&[])).unwrap().has_request(),
            "a bare launch asks nothing"
        );
        for conflict in [
            &["--text", "hi", "--voice"][..],
            &["--voice", "--voice-file", "a.wav"],
            &["--voice-file", "a.wav", "--text", "hi"],
            &["--text", "hi", "--voice", "--voice-file", "a.wav"],
        ] {
            let err = parse_args(&s(conflict)).unwrap_err();
            assert!(err.contains("use only one"), "{conflict:?}: {err}");
        }
        assert!(parse_args(&s(&["--voice-file", " "])).unwrap_err().contains("path"));
        assert!(parse_args(&s(&["--voice-file"])).unwrap_err().contains("needs a value"));
        assert!(USAGE.contains("--voice-file"));
    }

    fn wav_file(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("freefall-runner-{name}-{}.wav", std::process::id()));
        std::fs::write(&path, bytes).unwrap();
        path
    }

    /// 0.1 s of a ramp at 8 kHz: 2,400 samples at 24 kHz, four chunks.
    fn short_wav() -> Vec<u8> {
        let samples: Vec<i16> = (0..800).map(|i| (i * 30 - 12_000) as i16).collect();
        voice::wav_bytes(8_000, 1, &samples)
    }

    #[test]
    fn a_voice_file_run_sends_its_audio_only_after_the_recipients_yes() {
        let path = consent_file("voice-file");
        let wav = short_wav();
        let file = wav_file("voice-file", &wav);
        let args = |url: &str| {
            parse_args(&s(&[
                "--brain",
                url,
                "--voice-file",
                file.to_str().unwrap(),
                "--seconds",
                "5",
            ]))
            .unwrap()
        };

        // No yes: no frame, no audio, no request.
        let (url, brain) = stub_brain(anthropic_brain());
        let (hooks, asked) = real_hooks(&path, &[Some("n\n")]);
        let err = run_with_output("test", &args(&url), fakes::backends(None).0, hooks, |_| {}).unwrap_err();
        let got = brain.join().unwrap();
        assert_eq!(err, "no screen sent: you did not accept");
        assert_eq!(got.kinds, [crate::protocol::ev::SESSION_CREATE]);
        assert_eq!((got.frames, got.audio.len(), got.order.as_str()), (0, 0, ""));
        assert_eq!(asked.borrow().len(), 1);

        // Enter: the first frame, then every chunk in order, then the end once.
        let (url, brain) = stub_brain(anthropic_brain());
        let (hooks, _) = real_hooks(&path, &[Some("\n")]);
        let mut out = Vec::new();
        run_with_output("test", &args(&url), fakes::backends(None).0, hooks, |l| out.push(l)).unwrap();
        let got = brain.join().unwrap();
        let chunks = voice::wav_chunks(&wav).unwrap();
        assert_eq!(chunks.len(), 4);
        assert_eq!(got.audio, chunks.concat(), "the 24 kHz PCM16 of the file");
        assert_eq!(got.audio_seqs, [1, 2, 3, 4]);
        assert_eq!(got.order, "saaaae", "{out:?}");
        let kinds = |k: &str| got.kinds.iter().filter(|x| *x == k).count();
        assert_eq!(kinds(crate::protocol::ev::INPUT_AUDIO_END), 1);
        assert_eq!(kinds(crate::protocol::ev::INPUT_TEXT_APPEND), 0);
        assert!(out.contains(&"voice: sent 100 ms of audio".to_string()), "{out:?}");
        assert_eq!(
            out.iter().filter(|l| l.starts_with("heard:")).collect::<Vec<_>>(),
            ["heard: open the notes"]
        );

        // A file that is not a WAV stops the run before it connects.
        let bad = wav_file("voice-file-bad", b"not audio");
        let (url, brain) = stub_brain(anthropic_brain());
        let a = parse_args(&s(&["--brain", &url, "--voice-file", bad.to_str().unwrap()])).unwrap();
        let (hooks, asked) = real_hooks(&path, &[]);
        let err = run_with_output("test", &a, fakes::backends(None).0, hooks, |_| {}).unwrap_err();
        assert!(err.contains("not a WAV file"), "{err}");
        assert!(!brain.join().unwrap().connected);
        assert!(asked.borrow().is_empty());
        let missing = parse_args(&s(&["--voice-file", "no-such-file.wav"])).unwrap();
        let err = run_with_output("test", &missing, fakes::backends(None).0, RunHooks::fake(), |_| {}).unwrap_err();
        assert!(err.starts_with("cannot read no-such-file.wav"), "{err}");
        for f in [file, bad] {
            let _ = std::fs::remove_file(f);
        }
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_fake_voice_file_run_sends_the_file_without_asking() {
        let file = wav_file("fake-voice", &short_wav());
        let (url, brain) = stub_brain(anthropic_brain());
        let a = parse_args(&s(&["--fake", "--brain", &url, "--voice-file", file.to_str().unwrap()])).unwrap();
        let mut out = Vec::new();
        run_with_output("test", &a, fakes::backends(None).0, RunHooks::fake(), |l| out.push(l)).unwrap();
        let got = brain.join().unwrap();
        assert_eq!(got.order, "saaaae", "{out:?}");
        assert!(out.iter().all(|l| !l.starts_with("consent:")), "{out:?}");
        assert!(out.contains(&"heard: open the notes".to_string()), "{out:?}");
        // --fake never opens a microphone.
        let (url, brain) = stub_brain(anthropic_brain());
        let a = parse_args(&s(&["--fake", "--brain", &url, "--voice"])).unwrap();
        let err = run_with_output("test", &a, fakes::backends(None).0, RunHooks::fake(), |_| {}).unwrap_err();
        assert_eq!(err, NO_MIC);
        assert!(!brain.join().unwrap().connected);
        let _ = std::fs::remove_file(file);
    }

    /// A microphone that hands out `chunks` and records when it was opened
    /// and closed.
    fn fake_mic(chunks: Vec<Vec<u8>>, log: std::rc::Rc<std::cell::RefCell<Vec<&'static str>>>) -> MicStart {
        Box::new(move || {
            log.borrow_mut().push("open");
            let (tx, rx) = mpsc::channel();
            for chunk in chunks {
                tx.send(chunk).unwrap();
            }
            Ok(Recording {
                chunks: rx,
                stop: Box::new(move || {
                    log.borrow_mut().push("close");
                    drop(tx);
                    Ok(())
                }),
            })
        })
    }

    #[test]
    fn a_recording_dropped_early_stops_the_microphone() {
        // The Enter-thread spawn in `record` failing returns before the
        // explicit stop: dropping the guard must close the microphone.
        let log = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let open = fake_mic(Vec::new(), log.clone());
        let mic = MicGuard::new(open().unwrap());
        drop(mic);
        assert_eq!(*log.borrow(), ["open", "close"], "drop closes the microphone");

        // The normal path stops it once, and the guard does not stop it again.
        log.borrow_mut().clear();
        let open = fake_mic(Vec::new(), log.clone());
        let mut mic = MicGuard::new(open().unwrap());
        assert!(mic.stop().is_ok());
        assert_eq!(*log.borrow(), ["open", "close"], "stop closes the microphone once");
    }

    #[test]
    fn the_microphone_opens_only_after_the_recipients_yes_and_with_a_terminal() {
        let path = consent_file("mic");
        let args = |url: &str| parse_args(&s(&["--brain", url, "--voice", "--seconds", "5"])).unwrap();
        let chunks = vec![vec![1u8; voice::CHUNK_BYTES], vec![2; voice::CHUNK_BYTES], vec![3; 100]];
        let log = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));

        // No terminal to press Enter in: refused before connecting.
        let (url, brain) = stub_brain(anthropic_brain());
        let (mut hooks, asked) = real_hooks(&path, &[Some("\n")]);
        hooks.mic = Some(fake_mic(chunks.clone(), log.clone()));
        let err = run_with_output("test", &args(&url), fakes::backends(None).0, hooks, |_| {}).unwrap_err();
        assert_eq!(err, VOICE_NEEDS_TERMINAL);
        assert!(!brain.join().unwrap().connected, "nothing sent");
        assert!(asked.borrow().is_empty() && log.borrow().is_empty());

        // No microphone in this client (Linux): refused before connecting.
        let (url, brain) = stub_brain(anthropic_brain());
        let (mut hooks, asked) = real_hooks(&path, &[Some("\n")]);
        hooks.enter = Some(Box::new(|| Ok(())));
        let err = run_with_output("test", &args(&url), fakes::backends(None).0, hooks, |_| {}).unwrap_err();
        assert_eq!(err, NO_MIC);
        assert!(!brain.join().unwrap().connected);
        assert!(asked.borrow().is_empty());

        // Recipients refused: the microphone never opens.
        let (url, brain) = stub_brain(anthropic_brain());
        let (mut hooks, _) = real_hooks(&path, &[Some("n\n")]);
        hooks.mic = Some(fake_mic(chunks.clone(), log.clone()));
        hooks.enter = Some(Box::new(|| Ok(())));
        assert!(run_with_output("test", &args(&url), fakes::backends(None).0, hooks, |_| {}).is_err());
        let got = brain.join().unwrap();
        assert_eq!((got.frames, got.order.as_str()), (0, ""));
        assert!(log.borrow().is_empty(), "{:?}", log.borrow());

        // Accepted: frame, the recording, Enter closes the microphone, the end once.
        let (url, brain) = stub_brain(anthropic_brain());
        let (mut hooks, _) = real_hooks(&path, &[Some("\n")]);
        hooks.mic = Some(fake_mic(chunks.clone(), log.clone()));
        hooks.enter = Some(Box::new(|| {
            std::thread::sleep(Duration::from_millis(50));
            Ok(())
        }));
        let mut out = Vec::new();
        run_with_output("test", &args(&url), fakes::backends(None).0, hooks, |l| out.push(l)).unwrap();
        let got = brain.join().unwrap();
        assert_eq!(*log.borrow(), ["open", "close"]);
        assert_eq!(got.order, "saaae", "{out:?}");
        assert_eq!(got.audio, chunks.concat());
        assert_eq!(got.audio_seqs, [1, 2, 3]);
        assert!(out.contains(&LISTENING.to_string()), "{out:?}");
        assert!(out.contains(&"voice: sent 62 ms of audio".to_string()), "{out:?}");
        assert!(out.contains(&"heard: open the notes".to_string()), "{out:?}");
        // The listening line comes from the microphone hook, not a terminal:
        // the recording opens before it and the audio follows it.
        let listening = out.iter().position(|l| l == LISTENING).unwrap();
        assert!(out.iter().skip(listening).any(|l| l.starts_with("voice: sent")));

        // A silent microphone: closed again, nothing to transcribe.
        log.borrow_mut().clear();
        let (url, brain) = stub_brain(anthropic_brain());
        let (mut hooks, _) = real_hooks(&path, &[]);
        hooks.mic = Some(fake_mic(Vec::new(), log.clone()));
        hooks.enter = Some(Box::new(|| Ok(())));
        let err = run_with_output("test", &args(&url), fakes::backends(None).0, hooks, |_| {}).unwrap_err();
        assert_eq!(err, "the microphone recorded no audio");
        assert_eq!(brain.join().unwrap().order, "s");
        assert_eq!(*log.borrow(), ["open", "close"]);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn holding_the_microphone_to_the_limit_stops_capture_and_ends_the_audio() {
        use crate::media::{self, MediaKind};
        use crate::protocol::{encode, ev};
        use crate::transport::{Incoming, mem_pair};
        use serde_json::json;

        assert_eq!(voice::MAX_TALK_S, 120, "the brain's MAX_TALK_S");
        assert_eq!(talk_limit_bytes(), 24_000 * 2 * 120, "the brain's byte cap");

        // A brain that answers session.created and records what audio arrived
        // before input.audio.end.
        let (transport, mut brain) = mem_pair();
        let brain_side = std::thread::spawn(move || {
            let Ok(Some(Incoming::Text(create))) = brain.recv(Duration::from_secs(5)) else {
                panic!("no session.create");
            };
            assert!(create.contains(ev::SESSION_CREATE), "{create}");
            let created = json!({"session": "s_1", "brain": "test"});
            brain
                .send_text(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created))
                .unwrap();
            let mut audio = 0usize;
            let mut chunks = 0usize;
            let mut ended = false;
            while let Ok(Some(msg)) = brain.recv(Duration::from_secs(5)) {
                match msg {
                    Incoming::Binary(b) => {
                        let (kind, _, _, payload) = media::decode(&b).unwrap();
                        assert_eq!(kind, MediaKind::AudioIn);
                        chunks += 1;
                        audio += payload.len();
                    }
                    Incoming::Text(t) => {
                        let v: serde_json::Value = serde_json::from_str(&t).unwrap();
                        if v["type"] == ev::INPUT_AUDIO_END {
                            ended = true;
                            break;
                        }
                    }
                    Incoming::Closed => break,
                }
            }
            (audio, chunks, ended)
        });
        let mut c = Client::new(ClientConfig::new("test"), transport, fakes::backends(None).0);
        c.start(Duration::from_secs(5)).unwrap();
        // A microphone with ten 40-byte chunks ready and an Enter that never
        // comes: only the 100-byte limit can end this recording.
        let log = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mic = fake_mic(vec![vec![7u8; 40]; 10], log.clone());
        let enter: WaitEnter = Box::new(|| {
            std::thread::sleep(Duration::from_secs(2));
            Ok(())
        });
        let mut printed = 0usize;
        let mut out = Vec::new();
        let sent = record_capped(&mut c, mic, enter, &mut printed, &mut |l| out.push(l), 100).unwrap();
        assert_eq!(sent, 80, "two 40-byte chunks fit; the third would pass the limit");
        assert!(out.contains(&LISTENING.to_string()), "{out:?}");
        assert!(
            out.iter()
                .any(|l| l.contains("limit") && l.contains(&voice::MAX_TALK_S.to_string())),
            "the limit is reported clearly: {out:?}"
        );
        assert_eq!(*log.borrow(), ["open", "close"], "the microphone closed at the limit");
        let (audio, chunks, ended) = brain_side.join().unwrap();
        assert_eq!(
            (audio, chunks, ended),
            (80, 2, true),
            "only audio under the limit was sent, then input.audio.end"
        );
    }

    #[test]
    fn a_voice_file_longer_than_the_limit_is_refused_before_connecting() {
        // 121 s at 1 Hz mono PCM16 is a tiny file the duration check refuses.
        let long = voice::wav_bytes(1, 1, &vec![0i16; voice::MAX_TALK_S as usize + 1]);
        let file = wav_file("voice-file-long", &long);
        let a = parse_args(&s(&[
            "--fake",
            "--brain",
            "ws://127.0.0.1:1/v1/session",
            "--voice-file",
            file.to_str().unwrap(),
        ]))
        .unwrap();
        let err = run_with_output("test", &a, fakes::backends(None).0, RunHooks::fake(), |_| {}).unwrap_err();
        assert!(
            err.contains("121.0 s") && err.contains("longer than the 120 s limit"),
            "{err}"
        );
        let _ = std::fs::remove_file(file);
    }

    #[test]
    fn a_real_drive_voice_run_types_drive_before_it_connects() {
        let path = consent_file("drive-voice");
        let file = wav_file("drive-voice", &short_wav());
        let args = |url: &str| {
            parse_args(&s(&[
                "--brain",
                url,
                "--mode",
                "drive",
                "--voice-file",
                file.to_str().unwrap(),
            ]))
            .unwrap()
        };
        let (url, brain) = stub_brain(anthropic_brain());
        let (hooks, asked) = real_hooks_with(&path, true, &[Some("yes\n")]);
        let err = run_with_output("test", &args(&url), fakes::backends(None).0, hooks, |_| {}).unwrap_err();
        assert_eq!(err, "drive mode not allowed: you did not type drive");
        assert!(!brain.join().unwrap().connected);
        assert!(asked.borrow()[0].contains("Type drive"), "{:?}", asked.borrow());

        let (url, brain) = stub_brain(anthropic_brain());
        let (hooks, asked) = real_hooks(&path, &[Some("drive\n"), Some("\n")]);
        run_with_output("test", &args(&url), fakes::backends(None).0, hooks, |_| {}).unwrap();
        let got = brain.join().unwrap();
        assert_eq!(got.creates[0]["drive_consent"], true);
        assert_eq!(got.order, "saaaae");
        assert_eq!(asked.borrow().len(), 2);
        // The Linux client refuses Drive for a spoken request too.
        let err = run_with_output(
            "freefall-linux/0.3",
            &args(&url),
            fakes::backends(None).0,
            RunHooks::fake(),
            |_| {},
        )
        .unwrap_err();
        assert_eq!(err, LINUX_NO_DRIVE);
        let _ = std::fs::remove_file(file);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_refused_request_ends_at_once_with_the_brains_words() {
        use crate::protocol::{encode, ev};
        use crate::transport::mem_pair;
        use serde_json::json;

        let cases = [
            (
                "freefall-windows/0.2",
                "missing_key",
                "No key for OpenRouter. Run setx OPENROUTER_API_KEY <your key> in a terminal, then start Freefall again.",
            ),
            (
                "freefall-linux/0.2",
                "missing_key",
                "No key for OpenRouter. Run export OPENROUTER_API_KEY=<your key>, then start Freefall from that terminal.",
            ),
            (
                "freefall-linux/0.2",
                "dry_run_only",
                "The demo model only runs in dry run.",
            ),
            // A spoken request the brain could not turn into a task.
            ("freefall-windows/0.2", "audio", "No speech heard"),
            ("freefall-windows/0.2", "audio_empty", "No audio: hold the talk keys"),
            ("freefall-windows/0.2", "audio_busy", "Still transcribing, try again"),
        ];
        for (client, code, message) in cases {
            let (transport, mut brain) = mem_pair();
            let mut c = Client::new(ClientConfig::new(client), transport, fakes::backends(None).0);
            let created = json!({"session": "s_1", "brain": "test"});
            brain
                .send_text(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created))
                .unwrap();
            c.start(Duration::from_secs(1)).unwrap();
            let error = json!({"code": code, "message": message});
            brain.send_text(encode(ev::ERROR, Some("s_1"), 1.0, 2, &error)).unwrap();
            // The clock stands still for a few reads: without the fix the
            // loop waits out the whole budget and says "timed out".
            let budget = Duration::from_secs(30);
            let mut clock = [0, 0, 0, 0].into_iter().map(Duration::from_secs);
            let outcome = wait_for_task(&mut c, budget, || clock.next().unwrap_or(budget), |_| {});
            assert_eq!(outcome, Err(message.to_string()), "{client} {code}");
        }
    }

    #[test]
    fn refresh_only_while_the_task_is_pending() {
        use crate::protocol::{encode, ev};
        use crate::transport::mem_pair;
        use serde_json::json;

        let check = |states: &[&str], seconds, expected, frames| {
            let (transport, mut brain) = mem_pair();
            let (backends, h) = fakes::backends(Some(FAKE_TARGET));
            let mut cfg = ClientConfig::new("test");
            cfg.scope = CaptureScope::Private {
                display: 1,
                binding: FAKE_TARGET,
                name: "Fixture".into(),
            };
            let mut c = Client::new(cfg, transport, backends);
            let created = json!({"session": "s_1", "brain": "test"});
            brain
                .send_text(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created))
                .unwrap();
            c.start(Duration::from_secs(1)).unwrap();
            c.capture_once().unwrap();
            for (i, state) in states.iter().enumerate() {
                let task = json!({"task_id": 1, "state": state, "title": "test"});
                brain
                    .send_text(encode(ev::TASK_UPDATED, Some("s_1"), 1.0, i as u64 + 2, &task))
                    .unwrap();
            }
            // The first read reaches the one-second refresh boundary.
            let budget = Duration::from_secs(seconds);
            let mut clock = [0, 1, 1, 1].into_iter().map(Duration::from_secs);
            let outcome = wait_for_task(&mut c, budget, || clock.next().unwrap_or(budget), |_| {});
            assert_eq!(outcome, expected);
            assert_eq!(*h.grabs.borrow(), frames);
            assert_eq!(h.ax_reads.borrow().len(), frames as usize);
        };
        check(&["done"], u64::MAX, Ok(()), 1);
        check(&["stopped"], 2, Err("task stopped".into()), 1);
        check(&["active"], 1, Err(TASK_TIMEOUT.into()), 1);
        check(&["active", "done"], 2, Ok(()), 2);
    }

    #[test]
    fn dry_run_is_the_default_and_drive_is_accepted_with_its_own_consent() {
        let a = parse_args(&s(&["--fake", "--text", "hi"])).unwrap();
        assert_eq!(
            (a.mode, a.fake, a.brain.as_str()),
            (Mode::DryRun, true, DEFAULT_BRAIN_URL)
        );
        assert!(parse_args(&s(&["--text", "  "])).is_err());
        assert_eq!(
            parse_args(&s(&["--fake", "--mode", "drive", "--text", "hi"]))
                .unwrap()
                .mode,
            Mode::Drive
        );
        assert!(
            parse_args(&s(&["--mode", "background"]))
                .unwrap_err()
                .contains("--private"),
            "full screen binds no app, so background could never act"
        );
        for mode in ["dry-run", "guide"] {
            assert!(parse_args(&s(&["--mode", mode])).is_ok(), "{mode} needs no --private");
        }
        assert!(parse_args(&s(&["--mode"])).is_err());
        assert!(parse_args(&s(&["--bogus"])).is_err());
        assert_eq!(
            parse_args(&s(&["--mode", "background", "--private", "FixtureApp"]))
                .unwrap()
                .private
                .as_deref(),
            Some("FixtureApp")
        );
    }

    #[test]
    fn live_flags_belong_to_live_only() {
        let a = parse_args(&s(&["--live", "--live-provider", "fake:fixture", "--speak"])).unwrap();
        assert!(a.live && a.has_request());
        assert_eq!(a.live_provider.as_deref(), Some("fake:fixture"));
        assert!(a.speak);
        let plain = parse_args(&s(&["--live"])).unwrap();
        assert!(plain.live && plain.live_provider.is_none() && !plain.speak);
        assert!(parse_args(&s(&["--live", "--text", "hi"])).is_err());
        assert!(parse_args(&s(&["--live", "--voice"])).is_err());
        assert!(parse_args(&s(&["--speak", "--text", "hi"])).is_err());
        assert!(parse_args(&s(&["--live-provider", "fake:x"])).is_err());
        assert!(parse_args(&s(&["--live", "--live-provider", "  "])).is_err());
    }

    use std::sync::{Arc, Mutex};

    /// What the Live stub brain received.
    #[derive(Default)]
    struct LiveGot {
        live_start: Option<serde_json::Value>,
        live_stop: Option<serde_json::Value>,
        audio_seqs: Vec<u32>,
        audio_lens: Vec<usize>,
        audio_bytes: usize,
        frames: usize,
        kinds: Vec<String>,
        nack: Option<serde_json::Value>,
    }

    /// A WebSocket brain on loopback for Live: answers session.created; on
    /// live.start answers live.state on (with `fps`) and then a transcript,
    /// activity and two VoiceOut frames, or live.state off with `refuse`; on
    /// live.stop answers live.state off. Records what it got.
    fn live_brain(
        fps: f64,
        refuse: Option<&'static str>,
        voice: &'static [u8],
    ) -> (String, Arc<Mutex<LiveGot>>, std::thread::JoinHandle<()>) {
        use crate::live::AUDIO_RATE;
        use crate::media::{self, MediaKind};
        use crate::protocol::{LiveActivity, LiveSpeaker, LiveTranscript, encode, ev};
        use tungstenite::Message;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("ws://{}/v1/session", listener.local_addr().unwrap());
        let got = Arc::new(Mutex::new(LiveGot::default()));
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
            stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            let mut seq = 10u64;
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
                        (kind, ..) => panic!("the client sent {kind:?}"),
                    },
                    Message::Text(text) => {
                        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
                        let kind = v["type"].as_str().unwrap_or_default().to_string();
                        let mut send =
                            |ws: &mut tungstenite::WebSocket<std::net::TcpStream>, k: &str, data: serde_json::Value| {
                                seq += 1;
                                let _ = ws.send(Message::text(encode(k, Some("s_1"), seq as f64, seq, &data)));
                            };
                        match kind.as_str() {
                            ev::SESSION_CREATE => {
                                let created = serde_json::json!({"session": "s_1", "brain": "test",
                                    "provider": "fake:planner", "decider": "local", "stt": "off"});
                                send(&mut ws, ev::SESSION_CREATED, created);
                            }
                            ev::LIVE_START => {
                                seen.lock().unwrap().live_start = Some(v["data"].clone());
                                match refuse {
                                    Some(why) => send(
                                        &mut ws,
                                        ev::LIVE_STATE,
                                        serde_json::json!({"on": false,
                                            "provider": "gemini-live:gemini-live-1", "error": why}),
                                    ),
                                    None => {
                                        send(
                                            &mut ws,
                                            ev::LIVE_STATE,
                                            serde_json::json!({"on": true,
                                            "provider": "fake:fixture", "fps": fps, "audio_rate": AUDIO_RATE}),
                                        );
                                        send(
                                            &mut ws,
                                            ev::LIVE_TRANSCRIPT,
                                            serde_json::to_value(LiveTranscript {
                                                role: LiveSpeaker::User,
                                                text: "open the search field".into(),
                                                is_final: Some(true),
                                            })
                                            .unwrap(),
                                        );
                                        send(
                                            &mut ws,
                                            ev::LIVE_ACTIVITY,
                                            serde_json::to_value(LiveActivity {
                                                who: LiveSpeaker::Agent,
                                                active: true,
                                                interrupted: None,
                                            })
                                            .unwrap(),
                                        );
                                        for part in voice.chunks(voice.len().max(1) / 2 + 1) {
                                            if part.is_empty() {
                                                continue;
                                            }
                                            seq += 1;
                                            let frame =
                                                media::encode(MediaKind::VoiceOut, seq as f64, seq as u32, part);
                                            let _ = ws.send(Message::binary(frame));
                                        }
                                    }
                                }
                            }
                            ev::LIVE_STOP => {
                                seen.lock().unwrap().live_stop = Some(v["data"].clone());
                                send(
                                    &mut ws,
                                    ev::LIVE_STATE,
                                    serde_json::json!({"on": false, "provider": "fake:fixture"}),
                                );
                            }
                            ev::INPUT_NACK => {
                                seen.lock().unwrap().nack = Some(v["data"].clone());
                                send(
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

    /// A fake microphone whose chunks the test feeds; `stop` closes it.
    fn live_mic(log: Arc<Mutex<Vec<&'static str>>>) -> (MicStart, mpsc::Sender<Vec<u8>>) {
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let start: MicStart = Box::new(move || {
            log.lock().unwrap().push("mic-open");
            let log = log.clone();
            Ok(crate::runner::Recording {
                chunks: rx,
                stop: Box::new(move || {
                    log.lock().unwrap().push("mic-closed");
                    Ok(())
                }),
            })
        });
        (start, tx)
    }

    /// A fake speaker sink that records what was played and when it closed.
    struct RecordingVoice {
        played: Arc<Mutex<Vec<u8>>>,
        flushes: Arc<Mutex<usize>>,
        closed: Arc<std::sync::atomic::AtomicBool>,
    }

    impl VoiceSink for RecordingVoice {
        fn write(&mut self, pcm: &[u8]) {
            self.played.lock().unwrap().extend_from_slice(pcm);
        }
        fn clear(&mut self) {
            *self.flushes.lock().unwrap() += 1;
        }
    }

    impl Drop for RecordingVoice {
        fn drop(&mut self) {
            self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    fn live_args(url: &str, seconds: u64) -> Args {
        parse_args(&s(&[
            "--fake",
            "--brain",
            url,
            "--live",
            "--live-provider",
            "fake:fixture",
            "--speak",
            "--seconds",
            &seconds.to_string(),
        ]))
        .unwrap()
    }

    /// Everything a Live run test observes from outside the worker.
    struct LiveTest {
        controls: LiveControls,
        log: Arc<Mutex<Vec<&'static str>>>,
        voice: Arc<Mutex<Vec<u8>>>,
        voice_flushes: Arc<Mutex<usize>>,
        voice_closed: Arc<std::sync::atomic::AtomicBool>,
        output: Arc<Mutex<Vec<String>>>,
    }

    impl LiveTest {
        fn new() -> LiveTest {
            LiveTest {
                controls: LiveControls::new(),
                log: Arc::new(Mutex::new(Vec::new())),
                voice: Arc::new(Mutex::new(Vec::new())),
                voice_flushes: Arc::new(Mutex::new(0)),
                voice_closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                output: Arc::new(Mutex::new(Vec::new())),
            }
        }

        /// The hooks of one run and the sender feeding the fake microphone's
        /// chunks, plus the recording speaker, with this test's controls.
        fn hooks(&mut self) -> (RunHooks, mpsc::Sender<Vec<u8>>) {
            let (mic, tx) = live_mic(self.log.clone());
            let voice = RecordingVoice {
                played: self.voice.clone(),
                flushes: self.voice_flushes.clone(),
                closed: self.voice_closed.clone(),
            };
            let hooks = RunHooks {
                live: Some(LiveRunHooks {
                    mic: Some(mic),
                    voice: Some(Box::new(move || Ok(Box::new(voice) as Box<dyn VoiceSink>))),
                    controls: self.controls.clone(),
                }),
                ..RunHooks::fake()
            };
            (hooks, tx)
        }

        fn output(&self) -> Vec<String> {
            self.output.lock().unwrap().clone()
        }

        /// Runs the worker on this thread: the hooks are not `Send` (the OS
        /// monitor and consent gate are not), so a helper thread drives the
        /// interactions while this thread runs the session.
        fn run(&self, a: &Args, hooks: RunHooks, drive: impl FnOnce() + Send + 'static) -> Result<(), String> {
            let driver = std::thread::spawn(drive);
            let result = run_with_output("freefall-test/0.1", a, fakes::backends(None).0, hooks, |line| {
                self.output.lock().unwrap().push(line)
            });
            driver.join().expect("the test driver panicked");
            result
        }
    }

    fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if cond() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("timed out waiting for {what}");
    }

    #[test]
    fn live_streams_mic_chunks_frames_and_voice_then_stops_cleanly() {
        use crate::voice::CHUNK_BYTES;
        let voice_pcm: &'static [u8] = &[1, 0, 2, 0, 3, 0, 4, 0];
        let (url, got, brain) = live_brain(10.0, None, voice_pcm);
        let mut test = LiveTest::new();
        let (hooks, mic) = test.hooks();
        let a = live_args(&url, 10);
        let (controls, voice, log) = (test.controls.clone(), test.voice.clone(), test.log.clone());
        let closed = test.voice_closed.clone();
        let drive_got = got.clone();
        let driver = move || {
            // live.start with the provider and speak: true.
            wait_until("live.start", || drive_got.lock().unwrap().live_start.is_some());
            assert_eq!(
                drive_got.lock().unwrap().live_start.clone().unwrap(),
                serde_json::json!({"provider": "fake:fixture", "speak": true})
            );
            // The microphone streams continuously, one sequence, 30 ms chunks.
            for _ in 0..5 {
                mic.send(vec![7u8; CHUNK_BYTES]).unwrap();
            }
            wait_until("five microphone chunks", || {
                drive_got.lock().unwrap().audio_seqs.len() >= 5
            });
            {
                let g = drive_got.lock().unwrap();
                assert_eq!(g.audio_seqs, vec![1, 2, 3, 4, 5], "one continuous audio sequence");
                assert!(g.audio_lens.iter().all(|n| *n == CHUNK_BYTES), "{:?}", g.audio_lens);
                assert_eq!(g.audio_bytes, 5 * CHUNK_BYTES);
            }
            // Muted: microphone audio pauses, Live stays on; unmuted it resumes.
            controls.set_muted(true);
            mic.send(vec![8u8; CHUNK_BYTES]).unwrap();
            std::thread::sleep(Duration::from_millis(120));
            assert_eq!(drive_got.lock().unwrap().audio_seqs.len(), 5, "muted: nothing is sent");
            controls.set_muted(false);
            mic.send(vec![9u8; CHUNK_BYTES]).unwrap();
            wait_until("audio after unmute", || drive_got.lock().unwrap().audio_seqs.len() >= 6);
            assert_eq!(drive_got.lock().unwrap().audio_seqs, vec![1, 2, 3, 4, 5, 6]);
            // Screen frames at the requested 10 fps while Live is on (one
            // before live.start for consent, at least two more while on).
            wait_until("screen frames while Live is on", || {
                drive_got.lock().unwrap().frames >= 3
            });
            // Agent voice reached the speaker; the sink is still open.
            wait_until("voice at the speaker", || !voice.lock().unwrap().is_empty());
            assert_eq!(voice.lock().unwrap().as_slice(), voice_pcm);
            assert!(!closed.load(std::sync::atomic::Ordering::SeqCst));

            // The Live toggle turned off: the run ends, live.stop goes out, the
            // brain's live.state off is read, and the devices are released.
            controls.stop();
            drop(mic);
        };
        let result = test.run(&a, hooks, driver);
        assert_eq!(result, Ok(()), "{:?}", test.output());
        {
            let g = got.lock().unwrap();
            assert_eq!(g.live_stop.as_ref(), Some(&serde_json::json!({})));
            assert!(g.kinds.iter().any(|k| k == "live.stop"));
        }
        drop(got);
        assert!(
            test.voice_closed.load(std::sync::atomic::Ordering::SeqCst),
            "speaker closed"
        );
        assert_eq!(*log.lock().unwrap(), ["mic-open", "mic-closed"]);
        assert_eq!(*test.voice.lock().unwrap(), voice_pcm);
        let out = test.output();
        assert!(out.iter().any(|l| l == "live: on fake:fixture (10 fps)"), "{out:?}");
        assert!(out.iter().any(|l| l == "live: off"), "{out:?}");
        assert!(out.iter().any(|l| l == "live user: open the search field"), "{out:?}");
        let _ = brain.join();
    }

    #[test]
    fn a_refused_live_start_reports_why_and_releases_the_microphone() {
        let why = "no Gemini API key (set GEMINI_API_KEY)";
        let (url, got, brain) = live_brain(1.0, Some(why), &[]);
        let mut test = LiveTest::new();
        let (hooks, _mic) = test.hooks();
        let a = live_args(&url, 10);
        let result = test.run(&a, hooks, || {});
        assert_eq!(result, Err(format!("Live: {why}")));
        {
            let g = got.lock().unwrap();
            assert!(g.live_stop.is_none(), "the brain already ended Live: no live.stop");
            assert!(g.audio_seqs.is_empty(), "no audio after the refusal");
        }
        drop(got);
        assert!(
            test.voice_closed.load(std::sync::atomic::Ordering::SeqCst),
            "speaker dropped"
        );
        assert_eq!(*test.log.lock().unwrap(), ["mic-open", "mic-closed"]);
        let out = test.output();
        assert!(out.iter().any(|l| l == &format!("live: off: {why}")), "{out:?}");
        let _ = brain.join();
    }

    #[test]
    fn esc_twice_ends_live_and_releases_the_microphone_and_speaker() {
        use crate::safety::{UserEvent, UserEventKind};
        let voice_pcm: &'static [u8] = &[5, 0, 6, 0];
        let (url, got, brain) = live_brain(1.0, None, voice_pcm);
        let mut test = LiveTest::new();
        let (mut hooks, _mic) = test.hooks();
        // Once the brain confirmed Live is on, the user presses Esc twice and
        // the OS monitor reports it on its next poll.
        let on = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen_on = on.clone();
        hooks.on_live = Some(Box::new(move |u| {
            if matches!(u, LiveUpdate::State(s) if s.on) {
                seen_on.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }));
        let esc = |t| UserEvent {
            kind: UserEventKind::KeyDown { escape: true },
            tag: 0,
            t,
        };
        let mut presses = 0;
        hooks.user_events = Box::new(move || {
            if !on.load(std::sync::atomic::Ordering::SeqCst) || presses >= 2 {
                return vec![];
            }
            presses += 1;
            vec![esc(1.0 + presses as f64 * 0.2)]
        });
        let a = live_args(&url, 10);
        let result = test.run(&a, hooks, || {});
        assert_eq!(result, Ok(()), "{:?}", test.output());
        assert!(
            test.output().iter().any(|l| l == "live: on fake:fixture (1 fps)"),
            "{:?}",
            test.output()
        );
        // The NACK is read by the brain thread after the worker returns.
        wait_until("the escape NACK at the brain", || got.lock().unwrap().nack.is_some());
        {
            let g = got.lock().unwrap();
            // Esc twice is the input NACK with scope escape; the brain ends
            // Live on it, so the client does not send a second live.stop.
            assert_eq!(g.nack.as_ref().unwrap()["scope"], "escape");
            assert!(g.live_stop.is_none(), "Esc twice ends Live through the NACK");
        }
        drop(got);
        assert!(
            test.voice_closed.load(std::sync::atomic::Ordering::SeqCst),
            "speaker dropped"
        );
        assert_eq!(*test.log.lock().unwrap(), ["mic-open", "mic-closed"]);
        let out = test.output();
        assert!(out.iter().any(|l| l == "stopped: Esc pressed twice"), "{out:?}");
        let _ = brain.join();
    }
}
