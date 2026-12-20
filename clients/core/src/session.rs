//! One client session with the brain: send frames and element tables, run the
//! brain's commands through the mode gate, answer confirmations and queries.
//!
//! Defaults are the safe ones: dry-run mode (plan, post nothing), full-screen
//! capture unless the user picks Private mode, confirmations denied by a
//! client without UI, Esc twice stops everything.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Value, json};

use crate::backend::{AxAction, Backends};
use crate::ink::{self, DrawUpdate, Ink};
use crate::lines::{self, Line};
use crate::live::LiveSession;
use crate::media::{self, MediaKind};
use crate::owner;
use crate::plan::{self, Mapping};
use crate::privacy::{self, CaptureScope, FrameGuard, TargetBinding};
use crate::protocol::*;
use crate::safety::{self, ConfirmPolicy, Decision, InputArbiter, UserEvent};
use crate::transport::{Incoming, Transport};

/// Answers a brain confirmation from a UI: true approves, false denies.
/// Only a client with a screen to ask on sets one; headless clients leave it
/// unset and keep [`ConfirmPolicy`] (Deny by default).
pub type ConfirmAsk = Box<dyn FnMut(&ConfirmRequest) -> bool + Send>;

/// Opens an app, folder or web address for an `open "..."` line in an acting
/// mode (Drive, Background): the Windows backend runs it through the shell.
/// The name and the session mode are passed; the client still checks Private
/// mode against the bound app and Dry-run never calls it.
pub type AppOpener = Box<dyn FnMut(&str, Mode) -> Result<String, String> + Send>;

pub struct ClientConfig {
    /// `client` in session.create, e.g. "freefall-windows/0.2".
    pub client_name: String,
    pub mode: Mode,
    pub scope: CaptureScope,
    pub drive_consent: bool,
    pub confirm: ConfirmPolicy,
    /// The UI's confirmation dialog. When set, it decides every
    /// `confirm.request` (a stopped session still answers no); when unset,
    /// `confirm` does (Deny by default).
    pub confirm_ask: Option<ConfirmAsk>,
    /// `confirmations` in session.create. None: not sent, the brain keeps
    /// its own setting. false asks for no confirmations; only the brain this
    /// client proved the owner token to honours it (without the token it is
    /// not sent), and quit and close shortcuts still ask.
    pub confirmations: Option<bool>,
    /// `platform` in session.create (macos, windows, linux): the brain plans
    /// ctrl shortcuts on Windows and Linux. From the client name by default.
    pub platform: Option<String>,
    /// The token the launcher started the brain with. Set: `start` sends
    /// the owner proof and fails unless the brain proves the same token, so
    /// nothing is captured for a program that only holds the port.
    pub owner_token: Option<String>,
    /// This client can show drawings on an overlay (the Windows desktop app).
    /// With a drawing sink installed ([`Client::set_draw_sink`]),
    /// `session.create` advertises the `draw` capability and draw lines and
    /// `ink.draw` events are handed to the sink. Off by default: the headless
    /// clients never advertise `draw` and accept draw lines as no-ops.
    pub overlay: bool,
}

impl ClientConfig {
    pub fn new(client_name: &str) -> Self {
        ClientConfig {
            client_name: client_name.to_string(),
            mode: Mode::DryRun,
            scope: CaptureScope::FullScreen { display: 1 },
            drive_consent: false,
            confirm: ConfirmPolicy::Deny,
            confirm_ask: None,
            confirmations: None,
            platform: platform_of(client_name).map(str::to_string),
            owner_token: None,
            overlay: false,
        }
    }
}

/// `confirmations` for session.create: false only goes out with the owner
/// proof (only the brain this client started honours it); true may be sent
/// by anyone (it only asks for more confirmations).
pub fn confirmations_field(requested: Option<bool>, owner_token: bool) -> Option<bool> {
    match requested {
        Some(false) if !owner_token => None,
        other => other,
    }
}

/// `start` with an owner token, when the brain did not prove it holds it.
pub const NOT_OURS: &str = "brain not verified: the program at the brain's address did not prove it is the brain \
     this launch started, so nothing was sent. Another program may hold the port; close Freefall and start it again";

/// The brain's close reason when it serves only the app that started it
/// (in the brain's server/__init__.py).
const OWNER_ONLY_REASON: &str = "serves only the app that started it";

/// Said instead of a bare close when another Freefall's brain holds the port.
pub const ANOTHER_FREEFALL: &str = "another Freefall is running, and its brain serves only the Freefall that started it, \
     so this run sent nothing. Close that Freefall first (on Windows, the \"Freefall brain\" window on the taskbar), \
     then start Freefall again";

fn closed(reason: Option<String>) -> String {
    match reason {
        Some(r) => format!("brain closed the session: {r}"),
        None => "brain closed the session".into(),
    }
}

/// A session refused because another Freefall started the brain gets the
/// plain words; any other error stays as it is.
fn another_freefall(error: String) -> String {
    if error.contains(OWNER_ONLY_REASON) {
        ANOTHER_FREEFALL.into()
    } else {
        error
    }
}

/// Drains the user's input since the last call (the OS monitor).
pub type UserMonitor = Box<dyn FnMut() -> Vec<UserEvent>>;

/// Receives every drawing change for the overlay (parsed ink with the frame
/// mapping it is drawn on, and [`DrawUpdate::Clear`] when the drawings go).
/// Called on the session's thread; the app forwards the updates to its UI
/// thread. Only used when [`ClientConfig::overlay`] is set.
pub type DrawSink = Box<dyn FnMut(DrawUpdate) + Send>;

/// Plays the Live model's voice (`VoiceOut` binary frames: PCM16, 24 kHz,
/// mono). `write` and `clear` are called on the session's thread and must
/// return at once (queue, never block): `write` hands over audio, `clear`
/// drops everything queued (barge-in: `live.activity` `interrupted`, or Live
/// ended). The speaker device is the sink's own; dropping it closes it.
pub trait VoiceSink: Send {
    fn write(&mut self, pcm: &[u8]);
    fn clear(&mut self);
}

const KEEP_FRAMES: usize = 16;
const KEEP_TABLES: usize = 8;

const POINTER_REFUSAL_HINT: &str =
    "Background pointer input refused. Check that the requested point is inside the target window and unobstructed.";
const KEYBOARD_REFUSAL_HINT: &str = "Background keyboard/text input refused. Check that the target window is still open and the intended field is selected.";

struct InputRefusal {
    cmd_id: String,
    hint: &'static str,
}

/// Only attribute refusals when the plan identifies exactly one input family.
fn refusal_hint(events: &[plan::PlannedEvent]) -> Option<&'static str> {
    let (mut pointer, mut keys) = (false, false);
    for e in events {
        match e {
            plan::PlannedEvent::MouseMove { .. }
            | plan::PlannedEvent::MouseDown { .. }
            | plan::PlannedEvent::MouseUp { .. }
            | plan::PlannedEvent::Scroll { .. } => pointer = true,
            plan::PlannedEvent::KeyDown { .. }
            | plan::PlannedEvent::KeyUp { .. }
            | plan::PlannedEvent::Unicode { .. } => keys = true,
            plan::PlannedEvent::Sleep { .. } => {}
        }
    }
    match (pointer, keys) {
        (true, false) => Some(POINTER_REFUSAL_HINT),
        (false, true) => Some(KEYBOARD_REFUSAL_HINT),
        _ => None,
    }
}

pub struct Client<T: Transport> {
    pub cfg: ClientConfig,
    t: T,
    b: Backends,
    started: Instant,
    ids: u64,
    pub session: Option<String>,
    seq: u32,
    /// Audio chunks sent so far (their own sequence, apart from frames).
    audio_seq: u32,
    frames: VecDeque<(u32, Mapping)>,
    guard: FrameGuard,
    tables: VecDeque<(String, Vec<AxElement>)>,
    last_table: Option<(Vec<AxElement>, [u32; 2])>,
    table_serial: u32,
    arbiter: InputArbiter,
    /// Commands not finished yet, the running one first.
    queue: VecDeque<WireCommand>,
    /// When the `wait` at the front of the queue is over.
    wake: Option<Instant>,
    /// Results not sent yet.
    finished: Vec<CommandResult>,
    stopped: bool,
    /// The OS user-input monitor (low-level hooks on Windows), polled between
    /// brain messages and before every command, so takeover and Esc twice
    /// fire while a batch runs.
    monitor: Option<UserMonitor>,
    /// Local-only notes (never sent to the brain or a model).
    pub log: Vec<String>,
    pub said: Vec<String>,
    pub labels: Vec<String>,
    pub results: Vec<CommandResult>,
    /// Local Windows diagnostics, kept separate from the session log and wire results.
    refusals: Vec<InputRefusal>,
    /// The overlay's sink: receives draw updates when `cfg.overlay` is set.
    draw_sink: Option<DrawSink>,
    /// Whether anything was drawn since the last clear (sent to the sink).
    has_ink: bool,
    /// Live mode on this session: driven by `live.state` (see [`live`]).
    live: LiveSession,
    /// Where the Live model's voice (`VoiceOut` frames) plays. Only installed
    /// when Live was asked to speak; cleared on barge-in and when Live ends.
    voice_sink: Option<Box<dyn VoiceSink>>,
    /// Opens apps, folders and web addresses for `open` lines (Windows shell).
    /// None: this client cannot open them yet.
    opener: Option<AppOpener>,
}

impl<T: Transport> Client<T> {
    pub fn new(cfg: ClientConfig, t: T, b: Backends) -> Self {
        let guard = FrameGuard::new(&cfg.scope);
        Client {
            cfg,
            t,
            b,
            started: Instant::now(),
            ids: 0,
            session: None,
            seq: 0,
            audio_seq: 0,
            frames: VecDeque::new(),
            guard,
            tables: VecDeque::new(),
            last_table: None,
            table_serial: 0,
            arbiter: InputArbiter::new(),
            queue: VecDeque::new(),
            wake: None,
            finished: Vec::new(),
            stopped: false,
            monitor: None,
            log: Vec::new(),
            said: Vec::new(),
            labels: Vec::new(),
            results: Vec::new(),
            refusals: Vec::new(),
            draw_sink: None,
            has_ink: false,
            live: LiveSession::default(),
            voice_sink: None,
            opener: None,
        }
    }

    /// Install the `open` backend of an OS client (None leaves `open` lines
    /// refused outside Dry-run).
    pub fn set_opener(&mut self, opener: AppOpener) {
        self.opener = Some(opener);
    }

    /// Install the speaker for the Live model's voice (`VoiceOut` frames,
    /// PCM16 24 kHz mono). Call it before [`Client::start_live`]: voice is
    /// written to the sink only while Live is on, and the sink is flushed on
    /// barge-in and as soon as Live ends or the session stops.
    pub fn set_voice_sink(&mut self, sink: Box<dyn VoiceSink>) {
        self.voice_sink = Some(sink);
    }

    /// Drop everything queued for the speaker but keep the device open (the
    /// user talked over the agent: barge-in).
    pub fn flush_voice(&mut self) {
        if let Some(sink) = self.voice_sink.as_mut() {
            sink.clear();
        }
    }

    /// Flush the speaker and forget it (Live ended, stop, session over).
    /// Dropping the sink stops the playback device.
    pub fn clear_voice(&mut self) {
        self.flush_voice();
        self.voice_sink = None;
    }

    /// Live's state on this session (the brain's `live.state` events).
    pub fn live_session(&self) -> &LiveSession {
        &self.live
    }

    /// The brain confirmed Live is on: microphone audio, frames at
    /// [`Client::live_fps`] and voice playback are active.
    pub fn live_active(&self) -> bool {
        self.live.on && !self.stopped
    }

    /// `live.start` was sent and the brain has not answered yet.
    pub fn live_wanted(&self) -> bool {
        self.live.wanted
    }

    /// Frames per second the brain asked for while Live is on.
    pub fn live_fps(&self) -> f64 {
        self.live.fps
    }

    /// Install the overlay's drawing sink (see [`ClientConfig::overlay`]).
    /// Call it before [`Client::start`] so `session.create` advertises `draw`.
    pub fn set_draw_sink(&mut self, sink: DrawSink) {
        self.draw_sink = Some(sink);
    }

    /// Whether drawings can be shown: the overlay is enabled and has a sink.
    fn drawing(&self) -> bool {
        self.cfg.overlay && self.draw_sink.is_some()
    }

    pub fn now(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }

    pub fn stopped(&self) -> bool {
        self.stopped
    }

    fn send(&mut self, kind: &str, data: &impl Serialize) -> Result<(), String> {
        self.ids += 1;
        let text = encode(kind, self.session.as_deref(), self.now(), self.ids, data);
        self.t.send_text(text)
    }

    fn binding(&self) -> Option<TargetBinding> {
        self.cfg.scope.binding()
    }

    /// Send `session.create` and wait for `session.created`.
    pub fn start(&mut self, timeout: Duration) -> Result<SessionCreated, String> {
        let mut modes = vec![Mode::DryRun];
        if self.cfg.mode != Mode::DryRun {
            modes.push(self.cfg.mode);
        }
        let target_app = match &self.cfg.scope {
            CaptureScope::Private { name, .. } => Some(name.clone()),
            CaptureScope::FullScreen { .. } => None,
        };
        let mut capabilities = vec![CAPABILITIES[0].to_string()];
        if target_app.is_some() {
            capabilities.push(CAPABILITIES[1].to_string()); // element tables need a bound target
        }
        if self.drawing() {
            capabilities.push(CAPABILITY_DRAW.to_string()); // only a client that can show drawings
        }
        // The brain uses the first display until the frame metadata arrives.
        let mut displays = self.b.capture.displays();
        if self.cfg.platform.as_deref() == Some("windows")
            && let CaptureScope::Private { display, .. } = self.cfg.scope
            && let Some(index) = displays.iter().position(|d| d.id == display)
        {
            displays[..=index].rotate_right(1);
        }
        let mut create = SessionCreate {
            client: self.cfg.client_name.clone(),
            displays,
            modes,
            mode: self.cfg.mode,
            input_backend: if self.cfg.mode.posts_nothing() {
                "dry-run".into()
            } else {
                self.b.input.name().into()
            },
            target_app,
            capabilities,
            drive_consent: (self.cfg.mode == Mode::Drive).then_some(self.cfg.drive_consent),
            confirmations: confirmations_field(self.cfg.confirmations, self.cfg.owner_token.is_some()),
            platform: self.cfg.platform.clone(),
            owner_nonce: None,
            owner_proof: None,
        };
        let mut expected = None;
        if let Some(token) = &self.cfg.owner_token {
            let nonce = owner::random_hex()?;
            create.owner_proof = Some(owner::proof(token, owner::Role::App, &nonce));
            expected = Some(owner::proof(token, owner::Role::Brain, &nonce));
            create.owner_nonce = Some(nonce);
        }
        self.send(ev::SESSION_CREATE, &create)?;
        let deadline = Instant::now() + timeout;
        let Some(expected) = expected else {
            // A brain this launch did not start is unverified: read only its
            // session.created and act on nothing sent before it, as in the
            // owner path below. A command sent before the handshake is dropped,
            // never queued.
            while Instant::now() < deadline {
                let text = match self.t.recv(deadline - Instant::now()) {
                    Ok(None) | Ok(Some(Incoming::Binary(_))) => continue,
                    Ok(Some(Incoming::Text(t))) => t,
                    Ok(Some(Incoming::Closed)) => return Err(another_freefall(closed(self.t.close_reason()))),
                    Err(e) => return Err(another_freefall(e)),
                };
                let Ok(BrainEvent::SessionCreated(c)) = BrainEvent::parse(&text) else {
                    continue;
                };
                self.handle(&BrainEvent::SessionCreated(c.clone()))?;
                return Ok(c);
            }
            return Err("no session.created from the brain".into());
        };
        // Until the brain proves the token, nothing it sends is acted on:
        // only session.created is read and every other event is dropped (no
        // command runs, no element table or confirmation reply goes out), as
        // in the Mac app. A brain started with a token closes a session that
        // does not prove it; one that does not answer is no more ours.
        while Instant::now() < deadline {
            let text = match self.t.recv(deadline - Instant::now()) {
                Ok(None) | Ok(Some(Incoming::Binary(_))) => continue,
                Ok(Some(Incoming::Text(t))) => t,
                Ok(Some(Incoming::Closed)) => {
                    let why = closed(self.t.close_reason());
                    return Err(another_freefall(format!("{NOT_OURS} ({why})")));
                }
                Err(e) => return Err(format!("{NOT_OURS} ({e})")),
            };
            let Ok(BrainEvent::SessionCreated(c)) = BrainEvent::parse(&text) else {
                continue;
            };
            if !c.owner_proof.as_deref().is_some_and(|p| owner::matches(p, &expected)) {
                return Err(NOT_OURS.into());
            }
            self.handle(&BrainEvent::SessionCreated(c.clone()))?;
            return Ok(c);
        }
        Err(format!("{NOT_OURS} (no session.created from the brain)"))
    }

    pub fn send_text(&mut self, text: &str) -> Result<(), String> {
        self.send(ev::INPUT_TEXT_APPEND, &json!({ "text": text }))
    }

    /// One chunk of the user's spoken request: PCM16, 24 kHz, mono
    /// (`voice`). Only inside a session; the brain transcribes the recording
    /// at [`Client::end_audio`].
    pub fn send_audio(&mut self, pcm: &[u8]) -> Result<(), String> {
        if self.session.is_none() {
            return Err("no session: audio is sent only after session.created".into());
        }
        if pcm.len() % 2 != 0 {
            return Err("audio chunk with an odd number of bytes is not PCM16".into());
        }
        self.audio_seq += 1;
        let frame = media::encode(MediaKind::AudioIn, self.now(), self.audio_seq, pcm);
        self.t.send_binary(frame)
    }

    /// The recording is over: the brain transcribes it and starts the task.
    pub fn end_audio(&mut self) -> Result<(), String> {
        self.send(ev::INPUT_AUDIO_END, &json!({}))
    }

    /// Start Live mode on the open session: `live.start` with the Live
    /// provider to use (None: the brain's own `live_provider`) and whether
    /// the agent's voice should be sent (`speak`; transcripts arrive either
    /// way). The brain answers with `live.state`: `on` carries the frame rate
    /// and voice rate, or `off` carries why Live did not start (for example a
    /// missing key). Only after `session.created`.
    pub fn start_live(&mut self, provider: Option<&str>, speak: bool) -> Result<(), String> {
        if self.session.is_none() {
            return Err("no session: live.start is sent only after session.created".into());
        }
        if self.stopped {
            return Err("session stopped: cannot start Live".into());
        }
        self.live = LiveSession {
            wanted: true,
            provider: provider.map(str::to_string),
            ..LiveSession::default()
        };
        let data = LiveStart {
            provider: provider.map(str::to_string),
            speak: Some(speak),
        };
        self.send(ev::LIVE_START, &data)
    }

    /// Stop Live: flush and drop the speaker at once, then `live.stop` when a
    /// start was still pending or Live was on. Nothing more is streamed or
    /// played after this returns. Returns whether `live.stop` was sent (the
    /// brain then answers `live.state off`).
    pub fn stop_live(&mut self) -> Result<bool, String> {
        let asked = self.live.wanted || self.live.on;
        self.live.reset();
        if !asked {
            return Ok(false);
        }
        self.clear_voice();
        self.send(ev::LIVE_STOP, &json!({}))?;
        Ok(true)
    }

    /// One binary frame from the brain. Only `VoiceOut` is for the client:
    /// agent voice, played while Live is on (never after a stop or once Live
    /// ended). Other kinds are ignored; malformed frames are noted in the log.
    fn on_media(&mut self, frame: &[u8]) {
        match media::decode(frame) {
            Ok((MediaKind::VoiceOut, _, _, payload)) => {
                if self.live.on
                    && !self.stopped
                    && let Some(sink) = self.voice_sink.as_mut()
                {
                    sink.write(payload);
                }
            }
            Ok(_) => {}
            Err(e) => self.log.push(format!("bad media frame: {e}")),
        }
    }

    /// Capture and send one frame if the scope allows it, then the target's
    /// element table (Private mode). Returns whether a frame was sent.
    pub fn capture_once(&mut self) -> Result<bool, String> {
        if self.stopped || self.guard.tripped().is_some() {
            return Ok(false);
        }
        // Live layout first (#748): bounds, windows and input must agree
        // with the OS right now, not with startup coordinates.
        self.b.capture.refresh();
        let display = self.cfg.scope.display();
        let bounds = self.b.capture.display_bounds(display).ok_or("unknown display")?;
        let windows = self.b.capture.windows();
        let plan = match privacy::plan_capture(&self.cfg.scope, bounds, &windows) {
            Ok(p) => p,
            Err(why) => {
                self.log.push(format!("no frame: {why:?}"));
                return Ok(false);
            }
        };
        // Commands run in this same loop, so every input acknowledged so far
        // was posted before this instant and none during the grab.
        let captured = self.now();
        let frame = self.b.capture.grab(display, &plan)?;
        if !self.guard.allow(frame.owner, self.b.probe.as_ref()) {
            self.log
                .push(format!("capture stopped: {}", self.guard.tripped().unwrap_or("guard")));
            return Ok(false);
        }
        self.seq += 1;
        let seq = self.seq;
        let size = [frame.width, frame.height];
        self.t
            .send_binary(media::encode(MediaKind::ScreenFrame, self.now(), seq, &frame.jpeg))?;
        let private = plan.keep.is_some();
        let meta = FrameMeta {
            seq,
            width: frame.width,
            height: frame.height,
            display,
            scale: frame.width as f64 / plan.region[2],
            changed_rect: None,
            region: private.then_some(plan.region),
            windows: plan.windows,
            captured: Some(captured),
        };
        self.send(ev::FRAME_META, &meta)?;
        self.frames.push_back((
            seq,
            Mapping {
                region: plan.region,
                frame: size,
            },
        ));
        while self.frames.len() > KEEP_FRAMES {
            self.frames.pop_front();
        }
        if let Some(target) = self.binding() {
            self.send_table(target, seq, plan.region, size)?;
        }
        Ok(true)
    }

    fn send_table(&mut self, target: TargetBinding, seq: u32, region: [f64; 4], size: [u32; 2]) -> Result<(), String> {
        let tree = self.b.ax.tree(target, region, size)?;
        let (elements, truncated) = privacy::element_table(&tree, target, size);
        if self.last_table.as_ref() == Some(&(elements.clone(), size))
            && let Some((table, _)) = self.tables.back()
        {
            let table = table.clone();
            return self.send(
                ev::AX_ELEMENTS,
                &AxElements {
                    table,
                    frame_seq: seq,
                    frame: size,
                    elements: None,
                    truncated: None,
                    unchanged: Some(true),
                },
            );
        }
        self.table_serial += 1;
        let table = format!("t{}", self.table_serial);
        self.tables.push_back((table.clone(), elements.clone()));
        while self.tables.len() > KEEP_TABLES {
            self.tables.pop_front();
        }
        self.last_table = Some((elements.clone(), size));
        self.send(
            ev::AX_ELEMENTS,
            &AxElements {
                table,
                frame_seq: seq,
                frame: size,
                elements: Some(elements),
                truncated: truncated.then_some(true),
                unchanged: None,
            },
        )
    }

    /// Receive and handle at most one message, and carry on after a `wait`
    /// that is over. Returns early when a `wait` ends before `timeout`.
    pub fn pump(&mut self, timeout: Duration) -> Result<Option<BrainEvent>, String> {
        let left = |t: Instant| t.saturating_duration_since(Instant::now());
        let timeout = self.wake.map_or(timeout, |t| timeout.min(left(t)));
        let text = match self.t.recv(timeout)? {
            // Only when nothing has arrived: a stop already sent comes first.
            None => return self.run_queue().map(|_| None),
            Some(Incoming::Binary(frame)) => {
                // Live agent voice (VoiceOut) goes to the speaker sink; other
                // binary kinds are ignored.
                self.on_media(&frame);
                return Ok(None);
            }
            Some(Incoming::Closed) => return Err(closed(self.t.close_reason())),
            Some(Incoming::Text(t)) => t,
        };
        let event = BrainEvent::parse(&text)?;
        self.handle(&event)?;
        Ok(Some(event))
    }

    fn handle(&mut self, event: &BrainEvent) -> Result<(), String> {
        match event {
            BrainEvent::SessionCreated(c) => self.session = Some(c.session.clone()),
            BrainEvent::Label(l) => {
                if matches!(l.label.as_str(), "Paused" | "Listening") {
                    // The task ended. As on macOS, what is left never runs and
                    // nothing stays held; the brain forgets its holds here too.
                    self.queue.clear();
                    self.wake = None;
                    self.release_input();
                    // The task is over: its drawings go too.
                    self.emit_clear();
                }
                self.labels.push(l.label.clone());
            }
            BrainEvent::Say(s) => self.said.push(s.text.clone()),
            BrainEvent::Error(e) => self.log.push(format!("brain error {}: {}", e.code, e.message)),
            BrainEvent::Commands(c) => {
                self.queue.extend(c.cmds.iter().cloned());
                self.run_queue()?;
            }
            BrainEvent::ConfirmRequest(r) => {
                // A stopped session never approves. A UI's callback is the
                // authority when set (it shows the dialog and answers no on
                // its own timeout, close or lost reply); otherwise the
                // policy does, which is Deny for every headless client.
                let approved = if self.stopped {
                    false
                } else if let Some(ask) = self.cfg.confirm_ask.as_mut() {
                    ask(r)
                } else {
                    self.cfg.confirm == ConfirmPolicy::Approve
                };
                self.log.push(format!("confirm {:?}: {}", approved, r.summary));
                self.send(
                    ev::CONFIRM_REPLY,
                    &ConfirmReply {
                        confirm_id: r.confirm_id.clone(),
                        approved,
                    },
                )?;
            }
            BrainEvent::AxQuery(q) => {
                // Only the bound target's elements; without one, nothing (no other app is read).
                let (elements, frame) = match (self.binding(), self.frames.back().map(|(_, m)| *m)) {
                    (Some(target), Some(m)) => {
                        let tree = self.b.ax.tree(target, m.region, m.frame)?;
                        (privacy::element_table(&tree, target, m.frame).0, Some(m.frame))
                    }
                    _ => (Vec::new(), None),
                };
                let app = match &self.cfg.scope {
                    CaptureScope::Private { name, .. } => Some(name.clone()),
                    CaptureScope::FullScreen { .. } => None,
                };
                self.send(
                    ev::AX_RESULT,
                    &AxResult {
                        query_id: q.query_id.clone(),
                        app,
                        elements,
                        frame,
                    },
                )?;
            }
            BrainEvent::InkDraw(i) => {
                // `ink.draw`: the brain's rect for `inspect`, or a companion
                // mark. Drawn on the latest frame; never input, never an error.
                if self.drawing()
                    && let Ok(ink) = ink::ink_from_event(i)
                    && let Some(mapping) = self.latest_mapping()
                {
                    self.emit_draw(DrawUpdate::Ink { ink, mapping });
                }
            }
            BrainEvent::TaskUpdated(t) => {
                if matches!(t.state.as_str(), "done" | "stopped") {
                    self.emit_clear();
                }
            }
            BrainEvent::LiveState(s) => {
                self.live.apply(s);
                // Live is off (stopped, ended, or refused): nothing more plays.
                if !self.live.on {
                    self.clear_voice();
                }
            }
            BrainEvent::LiveTranscript(_) => {}
            BrainEvent::LiveActivity(a) => {
                // Barge-in: the brain discarded its partial reply; the voice
                // queued for it is dropped at once.
                if a.who == LiveSpeaker::Agent && a.interrupted == Some(true) {
                    self.flush_voice();
                }
            }
            BrainEvent::Other(_) => {}
        }
        Ok(())
    }

    /// The mapping of the newest captured frame: what `ink.draw` events and
    /// `point` lines are drawn on (as on macOS).
    fn latest_mapping(&self) -> Option<ink::Mapping> {
        self.frames.back().map(|(_, m)| ink::Mapping::from(*m))
    }

    /// The mapping a draw command names (`frame_seq`, else the session's
    /// newest frame seq), falling back to the newest frame (as on macOS).
    fn draw_mapping(&self, c: &WireCommand) -> Option<ink::Mapping> {
        c.frame_seq
            .or(Some(self.seq))
            .and_then(|seq| self.frames.iter().find(|(s, _)| *s == seq).map(|(_, m)| *m))
            .map(ink::Mapping::from)
            .or_else(|| self.latest_mapping())
    }

    /// Hands one drawing change to the overlay sink. A `clear` ink becomes
    /// [`DrawUpdate::Clear`]; an empty clear sends nothing.
    fn emit_draw(&mut self, update: DrawUpdate) {
        if !self.drawing() {
            return;
        }
        if matches!(update, DrawUpdate::Clear) || matches!(&update, DrawUpdate::Ink { ink: Ink::Clear, .. }) {
            self.emit_clear();
            return;
        }
        self.has_ink = true;
        if let Some(sink) = self.draw_sink.as_mut() {
            sink(update);
        }
    }

    /// Tells the overlay to remove every mark, when anything was drawn since
    /// the last clear. Called when a task ends, the user stops (Esc twice,
    /// Stop) or the session exits.
    fn emit_clear(&mut self) {
        if !self.drawing() || !self.has_ink {
            return;
        }
        self.has_ink = false;
        if let Some(sink) = self.draw_sink.as_mut() {
            sink(DrawUpdate::Clear);
        }
    }

    /// Removes every drawing from the overlay (the runner calls it when a
    /// task ends, whatever the outcome).
    pub fn clear_drawings(&mut self) {
        self.emit_clear();
    }

    /// A draw line (`x-draw`): acknowledged `via: overlay` when the client
    /// can draw, else as a no-op. Never posts input, never weakens the mode
    /// gate for acting lines. Shapes the overlay does not draw (text, cards,
    /// labels, steps, ellipse, erase, answer, `#N` placement) and malformed
    /// lines are ignored with `via: noop`.
    fn draw_line(&mut self, c: &WireCommand) -> Result<Value, String> {
        let Ok(ink) = ink::parse_draw_line(&c.line) else {
            return Ok(json!({ "via": "noop" }));
        };
        if !self.drawing() {
            return Ok(json!({ "via": "noop" }));
        }
        match ink {
            Ink::Clear => self.deliver_ink(ink),
            Ink::Draw(_) => {
                let mapping = self.draw_mapping(c).ok_or("no_frame_mapping")?;
                self.emit_draw(DrawUpdate::Ink { ink, mapping });
                Ok(json!({ "via": "overlay" }))
            }
        }
    }

    /// A Guide `point` line: `point X Y ["label"]` or `point #N ["label"]`
    /// (the centre of element N from the command's table). Shows a marker ring
    /// on the overlay when the client can draw; otherwise a no-op.
    fn show_point(&mut self, c: &WireCommand) -> Result<Value, String> {
        if !self.drawing() {
            return Ok(json!({ "via": "noop" }));
        }
        let text = c.line.trim();
        let rest = text.get("point".len()..).unwrap_or("").trim_start();
        let ink = if rest.starts_with('#') {
            match self.point_element(c) {
                Some(draw) => Ink::Draw(draw),
                None => return Ok(json!({ "via": "noop" })),
            }
        } else {
            match ink::parse_draw_line(text) {
                Ok(ink) => ink,
                Err(_) => return Ok(json!({ "via": "noop" })),
            }
        };
        self.deliver_ink(ink)
    }

    /// `point #N`: a marker ring at the centre of element N in the command's
    /// table (frame pixels, as its table's frame).
    fn point_element(&self, c: &WireCommand) -> Option<ink::Draw> {
        let r = c.element.as_ref()?;
        let (_, table) = self.tables.iter().find(|(t, _)| *t == r.table)?;
        let el = table.iter().find(|e| e.n == Some(r.n))?;
        Some(ink::Draw {
            shape: ink::Shape::Point {
                x: el.x as f64 + el.w as f64 / 2.0,
                y: el.y as f64 + el.h as f64 / 2.0,
            },
            color: ink::GUIDE_COLOR,
            ttl_ms: None,
            keep: false,
            id: None,
            width: None,
        })
    }

    /// Delivers parsed ink with the newest frame's mapping (`via: overlay`).
    fn deliver_ink(&mut self, ink: Ink) -> Result<Value, String> {
        match ink {
            Ink::Clear => {
                self.emit_clear();
                Ok(json!({ "via": "overlay" }))
            }
            Ink::Draw(_) => {
                let mapping = self.latest_mapping().ok_or("no_frame_mapping")?;
                self.emit_draw(DrawUpdate::Ink { ink, mapping });
                Ok(json!({ "via": "overlay" }))
            }
        }
    }

    /// Run queued commands up to a `wait` that is not over, and send their
    /// results. It never sleeps: frames, queries and stop go on meanwhile.
    fn run_queue(&mut self) -> Result<(), String> {
        while let Some(c) = self.queue.front().cloned() {
            // The user moves first: a takeover or Esc twice since the last
            // command NACKs the rest, which then never run.
            if self.poll_user()? != Decision::Ignore {
                break;
            }
            if let Ok(Line::Wait { ms }) = lines::parse(&c.line)
                && !self.stopped
            {
                let now = Instant::now();
                if now < *self.wake.get_or_insert(now + Duration::from_millis(ms)) {
                    break;
                }
                self.wake = None;
            }
            let result = self.execute(&c);
            self.finished.push(result);
            self.queue.pop_front();
        }
        self.send_results()
    }

    fn send_results(&mut self) -> Result<(), String> {
        if self.finished.is_empty() {
            return Ok(());
        }
        let results = std::mem::take(&mut self.finished);
        self.results.extend(results.iter().cloned());
        self.send(ev::COMMAND_RESULTS, &CommandResults { results })
    }

    fn execute(&mut self, c: &WireCommand) -> CommandResult {
        let outcome = self.run(c);
        let at = self.now();
        match outcome {
            Ok(observed) => CommandResult {
                cmd_id: c.cmd_id.clone(),
                ok: true,
                at,
                error: None,
                observed: Some(observed),
            },
            Err(error) => CommandResult {
                cmd_id: c.cmd_id.clone(),
                ok: false,
                at,
                error: Some(error),
                observed: None,
            },
        }
    }

    fn run(&mut self, c: &WireCommand) -> Result<Value, String> {
        if self.stopped {
            return Err("bad_command: stopped by the user".into());
        }
        let line = lines::parse(&c.line).map_err(|e| format!("bad_command: {e}"))?;
        // Drawings and Guide points never post input and are allowed in every
        // mode (they never reach the mode gate or an input backend).
        if line.is_draw() {
            return if matches!(line, Line::Draw) {
                self.draw_line(c)
            } else {
                self.show_point(c)
            };
        }
        if !line.posts_input() {
            return Ok(json!({ "via": "noop" }));
        }
        let target = self.binding();
        safety::check_mode(self.cfg.mode, c.mode, self.cfg.drive_consent, target.is_some())?;
        if line.is_element() {
            return self.run_element(c, &line);
        }
        if matches!(&line, Line::Release { key } if key == "all") {
            if self.cfg.mode == Mode::DryRun {
                return Ok(json!({ "via": "dry-run", "planned": ["release all"] }));
            }
            // The brain's own `release all` ends a drag where the pointer is.
            let released = self.release(false);
            return Ok(json!({ "via": "hid-events", "released": released }));
        }
        if let Line::Open { target } = &line {
            return self.open(target);
        }
        let seq = c.frame_seq.or(c.seq).ok_or("no_frame_mapping")?;
        let mapping = self
            .frames
            .iter()
            .find(|(s, _)| *s == seq)
            .map(|(_, m)| *m)
            .ok_or("no_frame_mapping")?;
        let events = plan::plan(&line, &mapping)?;
        if self.cfg.mode == Mode::DryRun {
            let planned: Vec<String> = events.iter().map(ToString::to_string).collect();
            return Ok(json!({ "via": "dry-run", "planned": planned }));
        }
        match self.b.input.post(&events, self.cfg.mode, target) {
            Ok(via) => Ok(json!({ "via": via })),
            Err(e) => {
                // Part of the events may have gone out: let go of anything
                // the agent still holds before reporting the failure.
                let released = self.release_input();
                if !released.is_empty() {
                    self.log.push(format!("released after a failed post: {released:?}"));
                }
                if self.cfg.platform.as_deref() == Some("windows")
                    && self.cfg.mode == Mode::Background
                    && e == "off_target_window"
                    && let Some(hint) = refusal_hint(&events)
                {
                    self.refusals.push(InputRefusal {
                        cmd_id: c.cmd_id.clone(),
                        hint,
                    });
                }
                Err(e)
            }
        }
    }

    /// Let go of every key and button the agent holds (drive mode), as a stop
    /// does: a held mouse button goes back to where it went down first.
    /// Returns the names released; a failure is logged, never fatal.
    pub fn release_input(&mut self) -> Vec<String> {
        self.release(true)
    }

    fn release(&mut self, back: bool) -> Vec<String> {
        if self.cfg.mode.posts_nothing() {
            return Vec::new();
        }
        let res = if back {
            self.b.input.let_go()
        } else {
            self.b.input.release_all()
        };
        match res {
            Ok(names) => names,
            Err(e) => {
                self.log.push(format!("release failed: {e}"));
                Vec::new()
            }
        }
    }

    /// The OS user-input monitor, polled between brain messages and before
    /// every command.
    pub fn set_user_monitor(&mut self, monitor: UserMonitor) {
        self.monitor = Some(monitor);
    }

    /// Feed everything the user did since the last poll to the session.
    /// Returns the strongest decision (KillAll over Interrupt over Ignore).
    pub fn poll_user(&mut self) -> Result<Decision, String> {
        let events = match self.monitor.as_mut() {
            Some(m) => m(),
            None => return Ok(Decision::Ignore),
        };
        let mut strongest = Decision::Ignore;
        for e in events {
            match self.on_user_event(e)? {
                Decision::KillAll => strongest = Decision::KillAll,
                Decision::Interrupt if strongest == Decision::Ignore => strongest = Decision::Interrupt,
                _ => {}
            }
        }
        Ok(strongest)
    }

    /// `open "name"`: no input events. A session with a target app opens only
    /// that app (`Notepad` is `notepad.exe`). Dry-run plans it; the clients
    /// have no launcher yet, so acting says so instead of acknowledging it.
    fn open(&mut self, name: &str) -> Result<Value, String> {
        let app = |s: &str| s.trim().to_lowercase().trim_end_matches(".exe").to_string();
        if let CaptureScope::Private { name: target, .. } = &self.cfg.scope
            && app(name) != app(target)
        {
            return Err("off_target_app".into());
        }
        if self.cfg.mode == Mode::DryRun {
            return Ok(json!({ "via": "dry-run", "planned": ["open"] }));
        }
        let mode = self.cfg.mode;
        if let Some(opener) = self.opener.as_mut() {
            let via = opener(name, mode)?;
            return Ok(json!({ "via": via, "opened": name }));
        }
        Err("bad_command: this client cannot open apps or folders yet".into())
    }

    fn run_element(&mut self, c: &WireCommand, line: &Line) -> Result<Value, String> {
        let target = self.binding().ok_or("no_target_app")?;
        let r = c.element.as_ref().ok_or("bad_command: element line without a table")?;
        let n = match line {
            Line::PressElement { n } | Line::TypeElement { n, .. } | Line::FocusElement { n } => *n,
            _ => unreachable!(),
        };
        if n != r.n {
            return Err("bad_command: element id differs from the table reference".into());
        }
        let (_, table) = self.tables.iter().find(|(t, _)| *t == r.table).ok_or("stale_target")?;
        let el = table.iter().find(|e| e.n == Some(n)).cloned().ok_or("stale_target")?;
        // Re-read: the element must still be there with the same role, name and frame.
        let m = self.frames.back().map(|(_, m)| *m).ok_or("no_frame_mapping")?;
        let tree = self.b.ax.tree(target, m.region, m.frame)?;
        let (now, _) = privacy::element_table(&tree, target, m.frame);
        let same = |e: &AxElement| {
            e.role == el.role
                && (
                    e.title.as_ref(),
                    e.label.as_ref(),
                    e.placeholder.as_ref(),
                    e.id.as_ref(),
                ) == (
                    el.title.as_ref(),
                    el.label.as_ref(),
                    el.placeholder.as_ref(),
                    el.id.as_ref(),
                )
                && (e.x - el.x).abs() <= 1
                && (e.y - el.y).abs() <= 1
                && (e.w - el.w).abs() <= 1
                && (e.h - el.h).abs() <= 1
        };
        let current = now.into_iter().find(same).ok_or("stale_target")?;
        let action = match line {
            Line::PressElement { .. } => AxAction::Press,
            Line::FocusElement { .. } => AxAction::Focus,
            Line::TypeElement { text, .. } => AxAction::Insert(text.clone()),
            _ => unreachable!(),
        };
        if current.enabled == Some(false) && action != AxAction::Focus {
            return Err("element_disabled".into());
        }
        // Background mode must not steal foreground focus (#747): a Focus
        // action (or Press on a text field, which focuses) is refused
        // recoverably so the planner can use coordinates or ask for Drive.
        // Dry-run above already planned it without posting anything.
        if self.cfg.mode == Mode::Background
            && (matches!(action, AxAction::Focus)
                || (matches!(action, AxAction::Press)
                    && matches!(current.role.as_str(), "field" | "combobox" | "document")))
        {
            return Err(
                "background_focus: focusing would steal the foreground in Background mode; use coordinates or Drive mode"
                    .into(),
            );
        }
        let read_back = json!({ "role": current.role, "title": current.title, "label": current.label });
        if self.cfg.mode == Mode::DryRun {
            let verb = match action {
                AxAction::Press => "press",
                AxAction::Focus => "focus",
                AxAction::Insert(_) => "insert",
            };
            return Ok(json!({ "via": "dry-run", "planned": [format!("ax {verb} #{n}")], "element": read_back }));
        }
        let via = self.b.ax.act(target, &current, &action)?;
        Ok(json!({ "via": via, "element": read_back }))
    }

    /// Feed one user input event from the OS monitor. Esc twice stops the
    /// session for good; other user input NACKs what is in flight.
    ///
    /// Takeover follows the macOS client: it applies while commands are in
    /// flight or the agent holds a key or button, and not in background or
    /// guide mode (the user keeps working elsewhere there). Esc twice applies
    /// in every mode. Both let go of whatever the agent holds.
    pub fn on_user_event(&mut self, e: UserEvent) -> Result<Decision, String> {
        // One Esc clears the drawings, as on macOS; Esc twice still stops
        // everything (the second Esc finds nothing left to clear).
        if e.tag != safety::EVENT_TAG && matches!(e.kind, crate::safety::UserEventKind::KeyDown { escape: true }) {
            self.emit_clear();
        }
        let interrupts = !matches!(self.cfg.mode, Mode::Background | Mode::Guide);
        let busy = interrupts && (!self.queue.is_empty() || !self.b.input.held().is_empty());
        let d = self.arbiter.observe(e, busy);
        let scope = match d {
            Decision::Ignore => return Ok(d),
            Decision::Interrupt => NackScope::UserInput,
            Decision::KillAll => {
                // Esc twice stops everything: Live ends with it, the speaker
                // is flushed and dropped, and the brain ends Live on the NACK.
                self.stopped = true;
                self.live.reset();
                self.clear_voice();
                self.emit_clear();
                NackScope::Escape
            }
        };
        let released = self.release_input();
        self.wake = None;
        let cmd_ids: Vec<String> = self.queue.drain(..).map(|c| c.cmd_id).collect();
        let at = self.now();
        self.finished.extend(cmd_ids.iter().map(|id| CommandResult {
            cmd_id: id.clone(),
            ok: false,
            at,
            error: Some("bad_command: interrupted by the user".into()),
            observed: None,
        }));
        let nack = InputNack {
            scope,
            cmd_ids,
            released,
        };
        self.send(ev::INPUT_NACK, &nack)?;
        self.send_results()?;
        Ok(d)
    }

    /// `client.state` with the pointer and held keys. `frontmost` is the
    /// frontmost app instance; only the target's name is ever sent.
    pub fn send_state(
        &mut self,
        held: Vec<String>,
        pointer: Point,
        frontmost: Option<TargetBinding>,
    ) -> Result<(), String> {
        let state = ClientState {
            held,
            frontmost_app: privacy::frontmost_for_wire(frontmost, &self.cfg.scope),
            pointer,
            drive_consent: (self.cfg.mode == Mode::Drive).then_some(self.cfg.drive_consent),
        };
        self.send(ev::CLIENT_STATE, &state)
    }

    /// The CLI prints these once at exit, after releasing input.
    pub fn refusal_hints(&self) -> impl Iterator<Item = String> + '_ {
        self.refusals.iter().map(|r| format!("{}: {}", r.cmd_id, r.hint))
    }
}

/// Exit, an error or a panic: never leave a key or button down, and never
/// leave the speaker running.
impl<T: Transport> Drop for Client<T> {
    fn drop(&mut self) {
        self.clear_voice();
        self.emit_clear();
        let _ = self.release_input();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn audio_goes_only_into_a_session_with_its_own_sequence() {
        use crate::transport::mem_pair;
        let (transport, mut brain) = mem_pair();
        let mut c = Client::new(ClientConfig::new("test"), transport, crate::fakes::backends(None).0);
        assert!(c.send_audio(&[0, 0]).unwrap_err().contains("no session"));
        let created = json!({"session": "s_1", "brain": "test"});
        brain
            .send_text(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created))
            .unwrap();
        c.start(Duration::from_secs(1)).unwrap();
        let _create = brain.recv(Duration::from_secs(1)).unwrap();
        assert!(c.send_audio(&[1, 2, 3]).unwrap_err().contains("odd"));
        c.send_audio(&[1, 2]).unwrap();
        c.send_audio(&[3, 4, 5, 6]).unwrap();
        c.end_audio().unwrap();
        let mut got = Vec::new();
        while let Ok(Some(m)) = brain.recv(Duration::from_millis(100)) {
            got.push(m);
        }
        let audio: Vec<(u32, Vec<u8>)> = got
            .iter()
            .filter_map(|m| match m {
                Incoming::Binary(b) => {
                    let (kind, _, seq, payload) = media::decode(b).unwrap();
                    assert_eq!(kind, MediaKind::AudioIn);
                    Some((seq, payload.to_vec()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(audio, [(1, vec![1, 2]), (2, vec![3, 4, 5, 6])]);
        assert!(matches!(got.last(), Some(Incoming::Text(t)) if t.contains("\"input.audio.end\"")));
    }

    #[derive(Default)]
    struct FakeVoice {
        written: Vec<Vec<u8>>,
        flushed: usize,
        live: Arc<AtomicBool>,
    }

    impl VoiceSink for FakeVoice {
        fn write(&mut self, pcm: &[u8]) {
            self.written.push(pcm.to_vec());
        }
        fn clear(&mut self) {
            self.flushed += 1;
        }
    }

    impl Drop for FakeVoice {
        fn drop(&mut self) {
            self.live.store(false, Ordering::SeqCst);
        }
    }

    fn live_brain_setup() -> (
        Client<crate::transport::MemTransport>,
        crate::transport::MemTransport,
        Arc<AtomicBool>,
    ) {
        use crate::transport::mem_pair;
        let (transport, mut brain) = mem_pair();
        let created = json!({"session": "s_1", "brain": "test"});
        brain
            .send_text(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created))
            .unwrap();
        let mut c = Client::new(ClientConfig::new("test"), transport, crate::fakes::backends(None).0);
        assert!(c.start_live(None, false).unwrap_err().contains("no session"));
        assert!(!c.stop_live().unwrap(), "nothing asked: no live.stop is sent");
        c.start(Duration::from_secs(1)).unwrap();
        let _create = brain.recv(Duration::from_secs(1)).unwrap();
        let alive = Arc::new(AtomicBool::new(true));
        let mut voice = FakeVoice::default();
        voice.live = alive.clone();
        c.set_voice_sink(Box::new(voice));
        (c, brain, alive)
    }

    fn next_text(brain: &mut crate::transport::MemTransport) -> Value {
        match brain.recv(Duration::from_secs(1)).unwrap() {
            Some(Incoming::Text(t)) => serde_json::from_str(&t).unwrap(),
            other => panic!("expected a text frame, got {other:?}"),
        }
    }

    fn voice_out(payload: &[u8]) -> Vec<u8> {
        media::encode(MediaKind::VoiceOut, 0.5, 1, payload)
    }

    #[test]
    fn live_start_stop_send_the_protocol_and_only_live_plays_voice() {
        let (mut c, mut brain, alive) = {
            let (mut c, brain, alive) = live_brain_setup();
            // A fresh session with no Live asked for: stop_live sends nothing.
            assert!(!c.stop_live().unwrap(), "nothing asked: no live.stop is sent");
            (c, brain, alive)
        };

        c.start_live(Some("fake:fixture"), true).unwrap();
        assert!(c.live_wanted() && !c.live_active());
        let start = next_text(&mut brain);
        assert_eq!(start["type"], json!("live.start"));
        assert_eq!(start["data"], json!({"provider": "fake:fixture", "speak": true}));

        // live.state on: frames at 2 fps, audio rate 24000.
        let on = json!({"on": true, "provider": "fake:fixture", "fps": 2, "audio_rate": 24000});
        brain
            .send_text(encode(ev::LIVE_STATE, Some("s_1"), 1.0, 2, &on))
            .unwrap();
        assert!(matches!(
            c.pump(Duration::from_secs(1)).unwrap(),
            Some(BrainEvent::LiveState(_))
        ));
        assert!(c.live_active() && !c.live_wanted());
        assert_eq!(c.live_fps(), 2.0);
        assert_eq!(c.live_session().provider.as_deref(), Some("fake:fixture"));

        // VoiceOut reaches the speaker only while Live is on.
        brain.send_binary(voice_out(&[1, 0, 2, 0])).unwrap();
        assert_eq!(c.pump(Duration::from_secs(1)).unwrap(), None);
        brain.send_binary(voice_out(&[3, 0])).unwrap();
        assert_eq!(c.pump(Duration::from_secs(1)).unwrap(), None);

        // Barge-in flushes queued voice but keeps the speaker.
        let interrupted = json!({"who": "agent", "active": false, "interrupted": true});
        brain
            .send_text(encode(ev::LIVE_ACTIVITY, Some("s_1"), 2.0, 3, &interrupted))
            .unwrap();
        assert!(matches!(
            c.pump(Duration::from_secs(1)).unwrap(),
            Some(BrainEvent::LiveActivity(_))
        ));
        assert!(alive.load(Ordering::SeqCst), "the speaker stays open during Live");
        brain.send_binary(voice_out(&[5, 0])).unwrap();
        let _ = c.pump(Duration::from_secs(1)).unwrap();

        // live.state off: Live is off, the speaker is dropped, voice is dropped.
        let off = json!({"on": false, "provider": "fake:fixture"});
        brain
            .send_text(encode(ev::LIVE_STATE, Some("s_1"), 3.0, 4, &off))
            .unwrap();
        assert!(matches!(
            c.pump(Duration::from_secs(1)).unwrap(),
            Some(BrainEvent::LiveState(_))
        ));
        assert!(!c.live_active() && !alive.load(Ordering::SeqCst));
        brain.send_binary(voice_out(&[7, 0])).unwrap();
        let _ = c.pump(Duration::from_secs(1)).unwrap();
        // The brain already ended Live: stop_live sends nothing.
        assert!(!c.stop_live().unwrap());

        // A second start and a user stop: live.stop goes out and flushes.
        c.start_live(None, false).unwrap();
        assert_eq!(next_text(&mut brain)["data"], json!({"speak": false}));
        let on = json!({"on": true, "provider": "fake:fixture", "fps": 1});
        brain
            .send_text(encode(ev::LIVE_STATE, Some("s_1"), 4.0, 5, &on))
            .unwrap();
        let _ = c.pump(Duration::from_secs(1)).unwrap();
        assert!(c.stop_live().unwrap());
        let stop = next_text(&mut brain);
        assert_eq!(stop["type"], json!("live.stop"));
        assert_eq!(stop["data"], json!({}));
        assert!(!c.live_active() && !c.stop_live().unwrap(), "one live.stop per Live");
    }

    #[test]
    fn esc_twice_and_live_errors_end_live_and_release_voice() {
        let (mut c, mut brain, alive) = live_brain_setup();
        c.start_live(Some("fake:fixture"), true).unwrap();
        let _ = next_text(&mut brain);
        let on = json!({"on": true, "provider": "fake:fixture", "fps": 1});
        brain
            .send_text(encode(ev::LIVE_STATE, Some("s_1"), 1.0, 2, &on))
            .unwrap();
        let _ = c.pump(Duration::from_secs(1)).unwrap();
        brain.send_binary(voice_out(&[1, 0])).unwrap();
        let _ = c.pump(Duration::from_secs(1)).unwrap();

        // Esc twice (KillAll): the session stops, Live is off at once, the
        // speaker is dropped and the NACK goes out with scope escape.
        let esc = |t: f64| UserEvent {
            kind: crate::safety::UserEventKind::KeyDown { escape: true },
            tag: 0,
            t,
        };
        assert_eq!(c.on_user_event(esc(0.1)).unwrap(), Decision::Ignore);
        assert!(c.live_active());
        assert_eq!(c.on_user_event(esc(0.4)).unwrap(), Decision::KillAll);
        assert!(c.stopped() && !c.live_active() && !c.live_wanted() && !alive.load(Ordering::SeqCst));
        let nack = next_text(&mut brain);
        assert_eq!(nack["type"], json!("computer.input.nack"));
        assert_eq!(nack["data"]["scope"], json!("escape"));
        // After the stop a late VoiceOut plays nothing and stop_live sends nothing.
        brain.send_binary(voice_out(&[9, 0])).unwrap();
        let _ = c.pump(Duration::from_millis(50));
        assert!(!c.stop_live().unwrap());
        assert!(
            c.start_live(Some("fake:fixture"), true).is_err(),
            "a stopped session never starts Live"
        );

        // An error on live.state (missing key) is kept and ends Live.
        let (mut c, mut brain, alive) = live_brain_setup();
        c.start_live(Some("gemini-live:gemini-live-1"), true).unwrap();
        let _ = next_text(&mut brain);
        let failed = json!({"on": false, "provider": "gemini-live:gemini-live-1",
            "error": "no Gemini API key (set GEMINI_API_KEY)"});
        brain
            .send_text(encode(ev::LIVE_STATE, Some("s_1"), 1.0, 2, &failed))
            .unwrap();
        assert!(matches!(
            c.pump(Duration::from_secs(1)).unwrap(),
            Some(BrainEvent::LiveState(_))
        ));
        assert!(!c.live_active() && !c.live_wanted() && !alive.load(Ordering::SeqCst));
        assert_eq!(
            c.live_session().error.as_deref(),
            Some("no Gemini API key (set GEMINI_API_KEY)")
        );
    }

    #[test]
    fn confirmations_off_goes_out_only_with_an_owner_token() {
        assert_eq!(confirmations_field(None, false), None);
        assert_eq!(confirmations_field(None, true), None);
        assert_eq!(
            confirmations_field(Some(true), false),
            Some(true),
            "anyone may ask for more"
        );
        assert_eq!(
            confirmations_field(Some(false), false),
            None,
            "unverified brains keep them on"
        );
        assert_eq!(confirmations_field(Some(false), true), Some(false));
    }

    #[test]
    fn a_refusal_hint_needs_one_unambiguous_input_family() {
        use crate::lines::parse;
        use crate::plan::plan;
        let m = Mapping {
            region: [0.0, 0.0, 10.0, 10.0],
            frame: [10, 10],
        };
        let planned = |l: &str| plan(&parse(l).unwrap(), &m).unwrap();
        assert_eq!(refusal_hint(&planned("click 1 1")), Some(POINTER_REFUSAL_HINT));
        assert_eq!(refusal_hint(&planned(r#"type "x""#)), Some(KEYBOARD_REFUSAL_HINT));
        assert_eq!(refusal_hint(&planned("press a")), Some(KEYBOARD_REFUSAL_HINT));
        assert_eq!(refusal_hint(&planned("wait 10")), None, "sleeps only");
        assert_eq!(refusal_hint(&[]), None, "nothing to post");
        let mixed = [planned("click 1 1"), planned("press a")].concat();
        assert_eq!(refusal_hint(&mixed), None, "both families: no guess");
    }
}
