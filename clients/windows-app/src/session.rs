//! One typed task, run through the shared client stack.
//!
//! The run is the CLI's (`runner::run_with_output`), on a worker thread: the
//! same arguments and checks, the same consent gate before the first frame
//! (its questions shown as dialogs by the window), the same session with the
//! Windows backends, and confirmations from the brain denied (the core
//! client's default; the app has no confirm dialog yet). Stop in the window
//! or the tray is Esc twice: the session stops everything and lets go of
//! anything it holds.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use freefall_client_core::backend::Backends;
use freefall_client_core::consent::Gate;
use freefall_client_core::privacy::TargetBinding;
use freefall_client_core::protocol::Mode;
use freefall_client_core::runner::{self, Args, FAKE_TARGET, RunHooks};
use freefall_client_core::session::UserMonitor;
use freefall_client_core::{fakes, safety::UserEvent};

use crate::mode::{self, Ask};

/// What the worker reports to the window.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// A line of the run: consent, sharing, results, replies, log.
    Line(String),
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

/// The backends of one run, built on the worker thread.
pub struct Prepared {
    pub backends: Backends,
    pub target: TargetBinding,
    pub monitor: Option<StartMonitor>,
}

pub type Prepare = Box<dyn FnOnce(&Args) -> Result<Prepared, String> + Send>;

#[derive(Debug, Clone)]
pub struct Request {
    pub brain_url: String,
    pub owner_token: Option<String>,
    pub mode: Mode,
    pub text: String,
    pub private_app: Option<String>,
    pub seconds: u64,
    /// The fake backends: the fixture frame, nothing on this computer.
    pub fake: bool,
    /// Where accepted recipients are kept (`~/.freefall/client-consent.json`).
    pub consent_file: Option<PathBuf>,
}

/// The CLI's arguments for `req`, checked by the CLI's own parser.
pub fn args(req: &Request) -> Result<Args, String> {
    mode::available(req.mode, req.private_app.as_deref())?;
    let mut v: Vec<String> = vec![
        "--brain".into(),
        req.brain_url.clone(),
        "--mode".into(),
        req.mode.as_str().into(),
        "--text".into(),
        req.text.clone(),
        "--seconds".into(),
        req.seconds.to_string(),
    ];
    if let Some(app) = &req.private_app {
        v.extend(["--private".to_string(), app.clone()]);
    }
    if req.fake {
        v.push("--fake".into());
    }
    runner::parse_args(&v).map_err(|e| e.lines().next().unwrap_or_default().to_string())
}

/// The fake backends (any OS).
pub fn fake_prepare() -> Prepare {
    Box::new(|a: &Args| {
        Ok(Prepared {
            backends: fakes::backends(a.private.as_ref().map(|_| FAKE_TARGET)).0,
            target: FAKE_TARGET,
            monitor: None,
        })
    })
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

/// A task running on its worker thread.
pub struct Running {
    pub mode: Mode,
    stop: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Running {
    /// Stop everything, as Esc twice does.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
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
    let mode = req.mode;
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
            let result = run(&a, req, prepare, ask, worker_stop, &send);
            worker_done.store(true, Ordering::SeqCst);
            send(Event::Finished { mode, result });
        })
        .map_err(|e| format!("cannot start the task: {e}"))?;
    Ok(Running {
        mode,
        stop,
        done,
        handle: Some(handle),
    })
}

fn run(
    a: &Args,
    req: Request,
    prepare: Prepare,
    mut ask: AskFn,
    stop: Arc<AtomicBool>,
    send: &(impl Fn(Event) + Clone + 'static),
) -> Result<(), String> {
    let prepared = prepare(a)?;
    let gate = Gate::new(
        req.consent_file.clone(),
        false,
        Box::new(move |q: &str| ask(Ask::of(q), q)),
    )
    .sharing(sharing_line(a));
    let hooks = RunHooks {
        target: prepared.target,
        user_events: stoppable(prepared.monitor, stop, send.clone()),
        consent: Some(gate),
        owner_token: req.owner_token.clone(),
        // Typed tasks only so far: the microphone and the press-Enter stop
        // belong to the desktop push-to-talk wiring.
        mic: None,
        enter: None,
    };
    runner::run_with_output(freefall_windows::CLIENT_NAME, a, prepared.backends, hooks, |line| {
        send(Event::Line(line))
    })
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
    use std::sync::Mutex;
    use std::sync::mpsc::{Receiver, channel};

    fn request(url: &str, mode: Mode, consent: &str) -> Request {
        let dir = std::env::temp_dir().join(format!("freefall-app-session-{consent}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Request {
            brain_url: url.into(),
            owner_token: None,
            mode,
            text: "open the notes".into(),
            private_app: None,
            seconds: 20,
            fake: true,
            consent_file: Some(dir.join("client-consent.json")),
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
        r.text = "   ".into();
        assert!(args(&r).is_err());
        let a = args(&request("ws://127.0.0.1:8765/v1/session", Mode::Drive, "args2")).unwrap();
        assert!(sharing_line(&a).contains("full screen") && sharing_line(&a).contains("Stop"));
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
                Event::Finished { result, .. } => return (lines, result),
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
}
