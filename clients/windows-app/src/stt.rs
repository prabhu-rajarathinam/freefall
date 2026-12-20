//! Local speech models in Settings: the four on-device models the brain runs
//! (`src/freefall/audio/local_speech.py`), what is installed, and the
//! operations that install, remove or use one.
//!
//! The brain owns the downloads, the hashes and the model folder; the app
//! never duplicates them. It runs the brain's own CLI on the Python it starts
//! the brain with (`-I -B -m freefall.cli speech-model status|install|remove
//! <spec>`, the same command `python -m freefall` reaches) and reads its short
//! lines (`needs-runtime`, `unavailable`, `<spec> ready|missing`,
//! `progress 0.42`, `ready`, `missing`, `error <why>`). Only catalog models
//! can become arguments, and only as separate argv entries, never a shell.
//!
//! Everything that decides something is pure and tested on any OS: the
//! catalog, the `stt` setting mapping, output parsing, the error shortening
//! and the operation state machine ([`Ops`]). [`run`] is the worker-thread
//! glue (`ui.rs` calls it off the window thread; no console window opens).

use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Command, Stdio};

/// One local speech model, as in `local_speech.MODELS` and the README.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Model {
    /// The spec, which is also the `stt` setting value (`FREEFALL_STT`).
    pub spec: &'static str,
    /// Download size, as the README lists it.
    pub size: &'static str,
    /// What it is good for, in a few words.
    pub note: &'static str,
}

/// The four local models, in the brain's order (`local_speech.MODELS`).
pub const MODELS: [Model; 4] = [
    Model {
        spec: "parakeet:v3",
        size: "670 MB",
        note: "recommended, 25 European languages",
    },
    Model {
        spec: "canary:180m-flash",
        size: "580 MB",
        note: "English, French, German or Spanish",
    },
    Model {
        spec: "whisper:small",
        size: "250 MB",
        note: "99 languages, weaker on single words",
    },
    Model {
        spec: "whisper:turbo",
        size: "1.1 GB",
        note: "99 languages, largest and slowest",
    },
];

/// The longest error text shown in the window log or the status line; the
/// brain's own messages fit whole.
pub const MAX_ERROR: usize = 240;

/// Default explanations when the CLI's stderr is empty (it normally prints
/// `local_speech.UNSUPPORTED` / `local_speech.NO_RUNTIME` there).
pub const NEEDS_RUNTIME: &str = "On-device speech is not part of this brain (the local-stt extra).";
pub const UNSUPPORTED: &str = "On-device speech needs Python 3.12 or 3.13.";

/// The catalog index of `spec`, if it is one of the four.
pub fn index_of(spec: &str) -> Option<usize> {
    let spec = spec.trim();
    MODELS.iter().position(|m| m.spec == spec)
}

/// The local model an `stt` setting names, if any.
pub fn stt_model(stt: &str) -> Option<&'static str> {
    index_of(stt).map(|i| MODELS[i].spec)
}

/// The `stt` setting value "Use" writes for `spec`: the spec itself, as
/// `FREEFALL_STT` and the brain's config expect it. None for anything not in
/// the catalog.
pub fn use_value(spec: &str) -> Option<&'static str> {
    stt_model(spec)
}

/// How Settings names the current speech-to-text value.
pub fn stt_label(stt: &str) -> String {
    let stt = stt.trim();
    if stt.is_empty() {
        "the brain's own setting".into()
    } else if let Some(spec) = stt_model(stt) {
        format!("{spec} (on this PC)")
    } else {
        stt.to_string()
    }
}

/// The "now" line of the speech panel.
pub fn now_text(stt: &str) -> String {
    format!("Speech-to-text now: {}.", stt_label(stt))
}

/// One `speech-model` command the app can run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    /// `speech-model status`: which models are ready and whether the
    /// on-device runtime is there.
    Status,
    /// `speech-model install <spec>`.
    Install(&'static str),
    /// `speech-model remove <spec>`.
    Remove(&'static str),
}

impl Request {
    /// Install `spec`, if it is in the catalog.
    pub fn install(spec: &str) -> Option<Request> {
        index_of(spec).map(|i| Request::Install(MODELS[i].spec))
    }

    /// Remove `spec`, if it is in the catalog.
    pub fn remove(spec: &str) -> Option<Request> {
        index_of(spec).map(|i| Request::Remove(MODELS[i].spec))
    }

    /// The catalog spec this request names (None for [`Request::Status`]).
    pub fn spec(self) -> Option<&'static str> {
        match self {
            Request::Status => None,
            Request::Install(spec) | Request::Remove(spec) => Some(spec),
        }
    }

    /// The command word the brain CLI takes.
    pub fn action(self) -> &'static str {
        match self {
            Request::Status => "status",
            Request::Install(_) => "install",
            Request::Remove(_) => "remove",
        }
    }

    /// The arguments after the Python: the brain's own isolated CLI, as the
    /// app starts the brain (`-I -B -m freefall.cli`).
    pub fn args(self) -> Vec<String> {
        let mut args: Vec<String> = ["-I", "-B", "-m", "freefall.cli", "speech-model", self.action()]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        if let Some(spec) = self.spec() {
            args.push(spec.to_string());
        }
        args
    }

    /// What the operation is doing, e.g. "Installing parakeet:v3".
    pub fn doing(self) -> String {
        match self {
            Request::Status => "Checking local speech models".into(),
            Request::Install(spec) => format!("Installing {spec}"),
            Request::Remove(spec) => format!("Removing {spec}"),
        }
    }

    /// What a finished operation did, e.g. "Installed parakeet:v3".
    pub fn done(self) -> String {
        match self {
            Request::Status => "Local speech models checked".into(),
            Request::Install(spec) => format!("Installed {spec}"),
            Request::Remove(spec) => format!("Removed {spec}"),
        }
    }
}

/// Whether the brain's Python can run local speech models.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Runtime {
    /// The `local-stt` extra is installed: the models can run on this PC.
    Ready,
    /// The Python is not 3.12 or 3.13 (`unavailable`); the text says why.
    Unsupported(String),
    /// The `local-stt` extra is missing (`needs-runtime`); the text says why.
    Missing(String),
}

/// What `speech-model status` reported. When the runtime is missing the CLI
/// reports no model as `ready`, so [`Status::installed`] is false for all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub runtime: Runtime,
    /// Per catalog index: ready to use now (`<spec> ready`).
    pub installed: [bool; MODELS.len()],
}

impl Status {
    pub fn installed(&self, index: usize) -> bool {
        self.installed.get(index).copied().unwrap_or(false)
    }

    /// The installed catalog specs, in catalog order.
    pub fn installed_specs(&self) -> Vec<&'static str> {
        MODELS
            .iter()
            .enumerate()
            .filter(|(i, _)| self.installed(*i))
            .map(|(_, m)| m.spec)
            .collect()
    }

    /// Whether the on-device models can run now.
    pub fn runtime_ready(&self) -> bool {
        self.runtime == Runtime::Ready
    }

    /// The runtime problem as the CLI printed it, if any.
    pub fn runtime_problem(&self) -> Option<&str> {
        match &self.runtime {
            Runtime::Ready => None,
            Runtime::Unsupported(why) | Runtime::Missing(why) => Some(why),
        }
    }
}

/// Collapse `text` to one line of at most `max_chars` characters, with an
/// ellipsis when cut. Never splits a UTF-8 character.
pub fn shorten(text: &str, max_chars: usize) -> String {
    let one = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() <= max_chars {
        return one;
    }
    if max_chars == 0 {
        return String::new();
    }
    let mut out: String = one.chars().take(max_chars - 1).collect();
    let trimmed = out.trim_end().len();
    out.truncate(trimmed);
    out.push('…');
    out
}

/// The one line worth showing from a failed command's stderr: its last
/// non-empty line (for a Python traceback, the exception), shortened. Empty
/// when stderr is empty.
pub fn error_text(stderr: &str) -> String {
    let last = stderr
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .unwrap_or_default();
    shorten(last, MAX_ERROR)
}

/// A `progress 0.42` line from `speech-model install`: a whole percent.
pub fn parse_progress(line: &str) -> Option<u8> {
    let rest = line.trim().strip_prefix("progress ")?;
    let p: f64 = rest.trim().parse().ok()?;
    if !p.is_finite() {
        return None;
    }
    Some((p.clamp(0.0, 1.0) * 100.0).round() as u8)
}

/// What one line of a running `speech-model` command means to the app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Line {
    /// `progress 0.42`
    Progress(u8),
    /// `ready` or `missing`: the command worked.
    Done,
    /// `error <why>`
    Failed(String),
    /// Anything else (not shown as it scrolls by).
    Ignore,
}

/// Classify one stdout line of the CLI.
pub fn classify(line: &str) -> Line {
    let line = line.trim();
    if let Some(p) = parse_progress(line) {
        return Line::Progress(p);
    }
    if line == "ready" || line == "missing" {
        return Line::Done;
    }
    if let Some(why) = line.strip_prefix("error ") {
        return Line::Failed(shorten(why, MAX_ERROR));
    }
    Line::Ignore
}

/// The CLI's own `error <why>` line, if it printed one.
fn cli_error(stdout: &str) -> Option<String> {
    stdout
        .lines()
        .map(str::trim)
        .filter_map(|l| l.strip_prefix("error "))
        .map(|why| shorten(why, MAX_ERROR))
        .next_back()
}

/// The reason a command that did not do its job failed: the last stderr line
/// (the Python exception, when the brain did not even start), else the first
/// unexpected stdout line, else the exit code.
fn command_failure(what: &str, stdout: &str, stderr: &str, code: i32) -> String {
    let err = error_text(stderr);
    if !err.is_empty() {
        return err;
    }
    if let Some(line) = stdout
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("progress "))
    {
        return shorten(line, MAX_ERROR);
    }
    if code == 0 {
        format!("{what} gave no answer")
    } else {
        format!("{what} failed (exit code {code})")
    }
}

/// Read `speech-model status` output. stderr explains a missing runtime
/// (`needs-runtime`, `unavailable`). An error when the output has neither a
/// marker nor any model line (the Python could not start the brain).
pub fn parse_status(stdout: &str, stderr: &str, code: i32) -> Result<Status, String> {
    let reason = || {
        let err = error_text(stderr);
        if err.is_empty() { None } else { Some(err) }
    };
    let mut runtime: Option<Runtime> = None;
    let mut installed = [false; MODELS.len()];
    let mut saw_model = false;
    for line in stdout.lines().map(str::trim).filter(|l| !l.is_empty()) {
        match line {
            "unavailable" => {
                runtime = Some(Runtime::Unsupported(
                    reason().unwrap_or_else(|| UNSUPPORTED.to_string()),
                ));
            }
            "needs-runtime" => {
                runtime = Some(Runtime::Missing(reason().unwrap_or_else(|| NEEDS_RUNTIME.to_string())));
            }
            _ => {
                let mut words = line.split_whitespace();
                let (Some(spec), Some(state), None) = (words.next(), words.next(), words.next()) else {
                    continue;
                };
                let Some(i) = index_of(spec) else { continue };
                saw_model = true;
                installed[i] = state == "ready";
            }
        }
    }
    let runtime = match runtime {
        Some(r) => r,
        None if saw_model && code == 0 => Runtime::Ready,
        None => return Err(command_failure("speech-model status", stdout, stderr, code)),
    };
    if matches!(runtime, Runtime::Unsupported(_)) {
        installed = [false; MODELS.len()];
    }
    Ok(Status { runtime, installed })
}

/// Read `speech-model install <spec>` output: `progress` lines, then `ready`
/// or `error <why>`.
pub fn parse_install(stdout: &str, stderr: &str, code: i32) -> Result<(), String> {
    if let Some(why) = cli_error(stdout) {
        return Err(why);
    }
    if code == 0 && stdout.lines().any(|l| l.trim() == "ready") {
        return Ok(());
    }
    Err(command_failure("speech-model install", stdout, stderr, code))
}

/// Read `speech-model remove <spec>` output: `missing` or `error <why>`.
pub fn parse_remove(stdout: &str, stderr: &str, code: i32) -> Result<(), String> {
    if let Some(why) = cli_error(stdout) {
        return Err(why);
    }
    if code == 0 && stdout.lines().any(|l| l.trim() == "missing") {
        return Ok(());
    }
    Err(command_failure("speech-model remove", stdout, stderr, code))
}

/// One of the three buttons beside a model in Settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Button {
    pub label: String,
    pub enabled: bool,
}

impl Button {
    fn new(label: &str, enabled: bool) -> Button {
        Button {
            label: label.to_string(),
            enabled,
        }
    }
}

/// What one model's row says: its spec and whether it is installed.
pub fn model_label(index: usize, status: Option<&Status>) -> String {
    let Some(model) = MODELS.get(index) else {
        return String::new();
    };
    match status {
        None => format!("{} — checking...", model.spec),
        Some(s) if s.installed(index) => format!("{} — installed", model.spec),
        Some(_) => format!("{} — not installed", model.spec),
    }
}

/// The labels and enabled state of one model's Install, Remove and Use
/// buttons, in that order.
///
/// - Install: enabled when the model is not installed and nothing runs.
/// - Remove: enabled when it is installed and nothing runs.
/// - Use: enabled when it is installed and `stt` is not already this spec
///   (then it reads "In use").
///
/// While a command runs every button is off; the running model's button says
/// what it is doing ("Installing...", "Removing...").
pub fn buttons(phase: &Phase, status: Option<&Status>, stt: &str, index: usize) -> [Button; 3] {
    let Some(model) = MODELS.get(index) else {
        return [
            Button::new("Install", false),
            Button::new("Remove", false),
            Button::new("Use", false),
        ];
    };
    let running = match phase {
        Phase::Busy { request, .. } => Some(*request),
        _ => None,
    };
    let busy = running.is_some();
    let installed = status.is_some_and(|s| s.installed(index));
    let in_use = stt_model(stt) == Some(model.spec);
    let install = match running {
        Some(Request::Install(spec)) if spec == model.spec => Button::new("Installing...", false),
        _ => Button::new("Install", !busy && !installed),
    };
    let remove = match running {
        Some(Request::Remove(spec)) if spec == model.spec => Button::new("Removing...", false),
        _ => Button::new("Remove", !busy && installed),
    };
    let use_ = if in_use {
        Button::new("In use", false)
    } else {
        Button::new("Use", !busy && installed)
    };
    [install, remove, use_]
}

/// The line about the on-device runtime under the current setting.
/// `checked`: None until the first check finishes, Err when checking failed.
pub fn runtime_text(checked: Option<&Result<Status, String>>) -> String {
    match checked {
        None => "Checking which local speech models are installed...".into(),
        Some(Err(e)) => format!("Cannot check local speech models: {e}"),
        Some(Ok(status)) => match status.runtime_problem() {
            None => "On-device speech is available on this Python; installed models transcribe on this PC.".into(),
            Some(why) => why.to_string(),
        },
    }
}

/// One speech-model command is run at a time: its phase.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Phase {
    /// Nothing has run yet.
    #[default]
    Idle,
    /// A command is running on its worker thread (`percent`: install progress).
    Busy { request: Request, percent: Option<u8> },
    /// It finished; `message` says what happened.
    Done { request: Request, message: String },
    /// It failed; `message` is the reason from the CLI or the app.
    Failed { request: Request, message: String },
}

/// The operation guard: one speech-model command at a time. The window thread
/// calls [`Ops::begin`] before spawning the worker, [`Ops::progress`] and
/// [`Ops::finish`] with what the worker reports, and refuses a second command
/// until the first has finished.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Ops {
    phase: Phase,
}

impl Ops {
    pub fn new() -> Ops {
        Ops::default()
    }

    pub fn phase(&self) -> &Phase {
        &self.phase
    }

    /// Whether a command is running (no other may start).
    pub fn busy(&self) -> bool {
        matches!(self.phase, Phase::Busy { .. })
    }

    /// The running command, if any (stale worker reports are ignored).
    pub fn running(&self) -> Option<Request> {
        match self.phase {
            Phase::Busy { request, .. } => Some(request),
            _ => None,
        }
    }

    /// Start `request`. Err when another command is still running; the
    /// running one is left untouched.
    pub fn begin(&mut self, request: Request) -> Result<(), String> {
        if let Some(running) = self.running() {
            return Err(format!("{} is still running; wait for it to finish.", running.doing()));
        }
        self.phase = Phase::Busy { request, percent: None };
        Ok(())
    }

    /// A `progress` line from the running install (ignored unless installing).
    pub fn progress(&mut self, percent: u8) {
        if let Phase::Busy {
            request: request @ Request::Install(_),
            ..
        } = self.phase
        {
            self.phase = Phase::Busy {
                request,
                percent: Some(percent.min(100)),
            };
        }
    }

    /// The running command ended: `Ok(message)` is Done, `Err(reason)` is
    /// Failed. False (and nothing changes) when nothing is running.
    pub fn finish(&mut self, result: Result<String, String>) -> bool {
        let Phase::Busy { request, .. } = self.phase else {
            return false;
        };
        self.phase = match result {
            Ok(message) => Phase::Done { request, message },
            Err(message) => Phase::Failed {
                request,
                message: shorten(&message, MAX_ERROR),
            },
        };
        true
    }

    /// What the status line under the model list says, if anything: the
    /// running command and its progress, what finished, or why it failed.
    /// None when idle, or after a status check that succeeded (the runtime
    /// line speaks for it).
    pub fn label(&self) -> Option<String> {
        match &self.phase {
            Phase::Idle => None,
            Phase::Busy { request, percent } => Some(match (request, percent) {
                (Request::Install(spec), Some(p)) => format!("Installing {spec}... {p}%"),
                (request, _) => format!("{}...", request.doing()),
            }),
            Phase::Done {
                request: Request::Status,
                ..
            } => None,
            Phase::Done { message, .. } => Some(format!("{message}.")),
            Phase::Failed { request, message } => Some(match request {
                Request::Status => format!("Cannot check local speech models: {message}"),
                other => format!("{} failed: {message}", other.doing()),
            }),
        }
    }
}

/// A finished command as the worker reports it to the window thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finished {
    pub request: Request,
    /// Ok(what it did) or Err(why it failed, shortened).
    pub result: Result<String, String>,
    /// For every request: the `speech-model status` check run right after
    /// (for [`Request::Status`] it is the result itself).
    pub status: Option<Result<Status, String>>,
}

/// Everything failed before a command could run (no Python, or it would not
/// start).
fn not_run(request: Request, why: String) -> Finished {
    let why = shorten(&why, MAX_ERROR);
    Finished {
        request,
        status: Some(Err(why.clone())),
        result: Err(why),
    }
}

/// Run the brain CLI once, collecting stdout lines (each is also offered to
/// `on_line`) and stderr. No console window opens; stdin is closed.
fn execute(python: &Path, request: Request, on_line: &dyn Fn(&str)) -> Result<(String, String, i32), String> {
    let mut cmd = Command::new(python);
    cmd.args(request.args())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::brain::no_console(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("cannot run the brain Python {}: {e}", python.display()))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let err_reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut s) = stderr {
            let _ = s.read_to_end(&mut bytes);
        }
        String::from_utf8_lossy(&bytes).into_owned()
    });
    let mut out = String::new();
    if let Some(s) = stdout {
        let mut reader = BufReader::new(s);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) => break,
                Ok(_) => {
                    // Python on Windows may write the console code page: read
                    // bytes and convert lossily so a stray byte never stops us.
                    let line = String::from_utf8_lossy(&buf);
                    let line = line.trim_end_matches(['\r', '\n']);
                    on_line(line);
                    out.push_str(line);
                    out.push('\n');
                }
                Err(_) => break,
            }
        }
    }
    let code = child
        .wait()
        .map_err(|e| format!("the brain Python did not finish: {e}"))?;
    let err = err_reader.join().unwrap_or_default();
    Ok((out, err, code.code().unwrap_or(-1)))
}

fn run_simple(python: &Path, request: Request) -> Result<(String, String, i32), String> {
    execute(python, request, &|_| {})
}

fn status_with(python: &Path) -> Result<Status, String> {
    let (out, err, code) = run_simple(python, Request::Status)?;
    parse_status(&out, &err, code)
}

/// Run `request` on the calling (worker) thread with the Python the app uses
/// for the brain (Settings' brain Python, else the bundled one next to the
/// app). `progress` hears install percentages as the CLI prints them. Never
/// blocks a UI thread: callers run it on a worker.
pub fn run(request: Request, python_setting: &str, progress: &dyn Fn(u8)) -> Finished {
    let exe = std::env::current_exe().unwrap_or_default();
    let python = match crate::brain::python(python_setting, &exe) {
        Ok(Some(p)) => p,
        Ok(None) => {
            return not_run(
                request,
                "no brain Python: the bundled brain is not next to the app, and Settings names no brain Python".into(),
            );
        }
        Err(e) => return not_run(request, e),
    };
    if request == Request::Status {
        let status = status_with(&python);
        let result = status
            .as_ref()
            .map(|_| String::new())
            .map_err(|e| shorten(e, MAX_ERROR));
        return Finished {
            request,
            result,
            status: Some(status),
        };
    }
    let result = match request {
        Request::Status => unreachable!("handled above"),
        Request::Install(spec) => {
            let on_line = |line: &str| {
                if let Some(p) = parse_progress(line) {
                    progress(p);
                }
            };
            match execute(&python, request, &on_line) {
                Ok((out, err, code)) => parse_install(&out, &err, code).map(|()| format!("Installed {spec}")),
                Err(e) => Err(e),
            }
        }
        Request::Remove(spec) => match run_simple(&python, request) {
            Ok((out, err, code)) => parse_remove(&out, &err, code).map(|()| format!("Removed {spec}")),
            Err(e) => Err(e),
        },
    };
    let result = result.map_err(|e| shorten(&e, MAX_ERROR));
    let status = Some(status_with(&python));
    Finished {
        request,
        result,
        status,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready_status() -> Status {
        Status {
            runtime: Runtime::Ready,
            installed: [true, false, true, false],
        }
    }

    #[test]
    fn the_catalog_is_the_brains_four_models_and_maps_to_the_stt_setting() {
        let specs: Vec<&str> = MODELS.iter().map(|m| m.spec).collect();
        assert_eq!(
            specs,
            ["parakeet:v3", "canary:180m-flash", "whisper:small", "whisper:turbo"]
        );
        assert!(MODELS.iter().all(|m| !m.size.is_empty() && !m.note.is_empty()));
        assert_eq!(index_of(" parakeet:v3 "), Some(0));
        assert_eq!(index_of("whisper:medium"), None);
        assert_eq!(stt_model("canary:180m-flash"), Some("canary:180m-flash"));
        assert_eq!(stt_model("openai:gpt-4o-mini-transcribe"), None);
        assert_eq!(stt_model(""), None);
        // "Use" writes the spec itself: the value FREEFALL_STT carries.
        for m in MODELS {
            assert_eq!(use_value(m.spec), Some(m.spec));
            assert_eq!(Request::install(m.spec), Some(Request::Install(m.spec)));
            assert_eq!(Request::remove(m.spec), Some(Request::Remove(m.spec)));
        }
        assert_eq!(use_value("off"), None);
        assert_eq!(use_value("parakeet:v3; del *"), None);
        assert_eq!(stt_label(""), "the brain's own setting");
        assert_eq!(stt_label("parakeet:v3"), "parakeet:v3 (on this PC)");
        assert_eq!(stt_label("groq:whisper-large-v3"), "groq:whisper-large-v3");
        assert_eq!(
            now_text("whisper:small"),
            "Speech-to-text now: whisper:small (on this PC)."
        );
    }

    #[test]
    fn commands_are_argv_lists_of_the_brains_own_cli_and_never_user_text() {
        assert_eq!(
            Request::Status.args(),
            ["-I", "-B", "-m", "freefall.cli", "speech-model", "status"]
        );
        assert_eq!(
            Request::Install("parakeet:v3").args(),
            [
                "-I",
                "-B",
                "-m",
                "freefall.cli",
                "speech-model",
                "install",
                "parakeet:v3"
            ]
        );
        assert_eq!(
            Request::Remove("whisper:turbo").args(),
            [
                "-I",
                "-B",
                "-m",
                "freefall.cli",
                "speech-model",
                "remove",
                "whisper:turbo"
            ]
        );
        assert_eq!(Request::Status.spec(), None);
        assert_eq!(Request::Remove("whisper:small").spec(), Some("whisper:small"));
        // Only catalog specs can be named at all.
        for text in [
            "parakeet:v3 --help",
            "parakeet:v3;whoami",
            "$(whoami)",
            "whisper:large",
            "",
            "*",
        ] {
            assert_eq!(Request::install(text), None, "{text}");
            assert_eq!(Request::remove(text), None, "{text}");
        }
        // Every argument of every request is a fixed word or a catalog spec.
        for r in [
            Request::Status,
            Request::Install("parakeet:v3"),
            Request::Remove("canary:180m-flash"),
        ] {
            for arg in r.args() {
                assert!(
                    arg.starts_with('-') || arg.chars().all(|c| c.is_ascii_alphanumeric() || ".:-".contains(c)),
                    "{arg:?} in {:?}",
                    r.args()
                );
                assert!(!arg.contains(' ') && !arg.contains('"') && !arg.contains(';'));
            }
        }
    }

    #[test]
    fn status_reads_ready_and_missing_models_and_the_runtime_markers() {
        let stdout = "parakeet:v3 ready\ncanary:180m-flash missing\nwhisper:small ready\nwhisper:turbo missing\n";
        let s = parse_status(stdout, "", 0).unwrap();
        assert_eq!(s.runtime, Runtime::Ready);
        assert!(s.runtime_ready());
        assert_eq!(s.installed, [true, false, true, false]);
        assert!(s.installed(0) && !s.installed(1) && !s.installed(9));
        assert_eq!(s.installed_specs(), ["parakeet:v3", "whisper:small"]);
        assert_eq!(s.runtime_problem(), None);

        // The local-stt extra missing: the CLI's text on stderr is the reason.
        let no_runtime = "On-device speech is not part of this brain (the local-stt extra).";
        let stdout = "needs-runtime\nparakeet:v3 missing\ncanary:180m-flash missing\nwhisper:small missing\nwhisper:turbo missing\n";
        let s = parse_status(stdout, &format!("{no_runtime}\n"), 0).unwrap();
        assert_eq!(s.runtime, Runtime::Missing(no_runtime.into()));
        assert!(!s.runtime_ready());
        assert_eq!(s.runtime_problem(), Some(no_runtime));
        assert_eq!(s.installed, [false; 4]);
        // Without stderr the app still says what it means.
        let s = parse_status("needs-runtime\n", "", 0).unwrap();
        assert_eq!(s.runtime, Runtime::Missing(NEEDS_RUNTIME.into()));

        let unsupported = "On-device speech needs Python 3.12 or 3.13; Freefall runs on 3.14 here.";
        let s = parse_status("unavailable\n", &format!("{unsupported}\n"), 0).unwrap();
        assert_eq!(s.runtime, Runtime::Unsupported(unsupported.into()));
        assert_eq!(s.installed, [false; 4]);
        let s = parse_status("unavailable\n", "", 0).unwrap();
        assert_eq!(s.runtime, Runtime::Unsupported(UNSUPPORTED.into()));

        // Unknown lines and specs are ignored.
        let stdout = "warning: something\nparakeet:v3 ready\nfuture:model ready\n";
        let s = parse_status(stdout, "", 0).unwrap();
        assert_eq!(s.runtime, Runtime::Ready);
        assert_eq!(s.installed, [true, false, false, false]);
    }

    #[test]
    fn status_failures_show_the_pythons_last_line_not_the_traceback() {
        let stderr = "Traceback (most recent call last):\n  File \"<frozen runpy>\", line 198, in _run_module_as_main\nModuleNotFoundError: No module named 'freefall'\n";
        let err = parse_status("", stderr, 1).unwrap_err();
        assert_eq!(err, "ModuleNotFoundError: No module named 'freefall'");
        // Exit 0 with nothing recognizable is still an error, not "ready".
        let err = parse_status("", "", 0).unwrap_err();
        assert!(err.contains("gave no answer"), "{err}");
        let err = parse_status("", "", 3).unwrap_err();
        assert!(err.contains("failed (exit code 3)"), "{err}");
        assert_eq!(parse_status("something odd\n", "", 3).unwrap_err(), "something odd");
    }

    #[test]
    fn install_and_remove_output_is_ready_missing_or_the_clis_error() {
        let out = "progress 0.00\nprogress 0.42\nprogress 1.00\nready\n";
        assert_eq!(parse_install(out, "", 0), Ok(()));
        let err = "progress 0.10\nerror Download failed (ConnectError). Check your connection and try again.\n";
        assert_eq!(
            parse_install(err, "", 1),
            Err("Download failed (ConnectError). Check your connection and try again.".into())
        );
        let out = "error On-device speech is not part of this brain (the local-stt extra).\n";
        assert_eq!(
            parse_install(out, "", 1),
            Err("On-device speech is not part of this brain (the local-stt extra).".into())
        );
        // An error line wins over a nonzero (or zero) exit status.
        assert!(parse_install("ready\nerror The downloaded file is not the expected one.\n", "", 1).is_err());
        // No answer: the traceback's last line, or the exit code.
        let stderr = "Traceback (most recent call last):\n  File \"x\"\nRuntimeError: boom\n";
        assert_eq!(parse_install("", stderr, 1), Err("RuntimeError: boom".into()));
        assert!(parse_install("", "", 2).unwrap_err().contains("exit code 2"));
        assert!(
            parse_install("progress 0.5\n", "", 0)
                .unwrap_err()
                .contains("gave no answer")
        );

        assert_eq!(parse_remove("missing\n", "", 0), Ok(()));
        assert_eq!(
            parse_remove("error Cannot remove the speech model: file in use\n", "", 1),
            Err("Cannot remove the speech model: file in use".into())
        );
        assert!(parse_remove("ready\n", "", 0).is_err());
    }

    #[test]
    fn progress_and_line_classification() {
        assert_eq!(parse_progress("progress 0.42"), Some(42));
        assert_eq!(parse_progress(" progress 1.00 "), Some(100));
        assert_eq!(parse_progress("progress 0.00"), Some(0));
        assert_eq!(parse_progress("progress 0.428"), Some(43));
        assert_eq!(parse_progress("progress 2.5"), Some(100));
        assert_eq!(parse_progress("progress -1"), Some(0));
        assert_eq!(parse_progress("progress nan"), None);
        assert_eq!(parse_progress("progress x"), None);
        assert_eq!(parse_progress("ready"), None);
        assert_eq!(classify("progress 0.42"), Line::Progress(42));
        assert_eq!(classify("ready"), Line::Done);
        assert_eq!(classify("missing"), Line::Done);
        assert_eq!(
            classify("error  Download failed.\n"),
            Line::Failed("Download failed.".into())
        );
        assert_eq!(classify("parakeet:v3 ready"), Line::Ignore);
    }

    #[test]
    fn errors_are_shortened_to_one_line_and_keep_their_meaning_whole() {
        assert_eq!(shorten("  a\n b\tc  ", 100), "a b c");
        assert_eq!(shorten("Download failed.", 16), "Download failed.");
        assert_eq!(shorten("Download failed.", 10), "Download…");
        assert_eq!(shorten("abcdefghij", 5), "abcd…");
        assert_eq!(shorten("abcde fghij", 5), "abcd…");
        let long = "é".repeat(300);
        let short = shorten(&long, MAX_ERROR);
        assert_eq!(short.chars().count(), MAX_ERROR);
        assert!(short.ends_with('…'));
        assert_eq!(shorten("anything", 0), "");
        // The brain's longest runtime messages fit whole.
        let no_runtime = "On-device speech is not part of this brain (the local-stt extra). Freefall.dmg includes it; for a source install with Python 3.12 or 3.13, run in the Freefall folder: make app";
        assert_eq!(shorten(no_runtime, MAX_ERROR), no_runtime);
        assert_eq!(shorten(no_runtime, 40).chars().count(), 40);
        assert!(shorten(no_runtime, 40).ends_with('…'));

        let stderr = "\n  first line  \n\n  last line  \n\n";
        assert_eq!(error_text(stderr), "last line");
        assert_eq!(error_text("   \n"), "");
    }

    #[test]
    fn ops_run_one_command_at_a_time_and_move_idle_busy_done_failed() {
        let mut ops = Ops::new();
        assert!(!ops.busy());
        assert_eq!(ops.phase(), &Phase::Idle);
        assert_eq!(ops.label(), None);
        assert!(!ops.finish(Ok("stray".into())), "nothing is running");
        ops.progress(10);
        assert_eq!(ops.phase(), &Phase::Idle, "progress outside an install is ignored");

        let install = Request::Install("parakeet:v3");
        assert_eq!(ops.begin(install), Ok(()));
        assert!(ops.busy());
        assert_eq!(ops.running(), Some(install));
        assert_eq!(ops.label().as_deref(), Some("Installing parakeet:v3..."));
        // A second operation at once is refused and changes nothing.
        let err = ops.begin(Request::Status).unwrap_err();
        assert!(err.contains("Installing parakeet:v3 is still running"), "{err}");
        assert_eq!(ops.running(), Some(install));
        // Progress shows while installing (clamped), the phase stays Busy.
        ops.progress(42);
        assert_eq!(ops.label().as_deref(), Some("Installing parakeet:v3... 42%"));
        ops.progress(250);
        assert_eq!(ops.label().as_deref(), Some("Installing parakeet:v3... 100%"));
        assert_eq!(ops.running(), Some(install));
        // Done keeps the message until the next command.
        assert!(ops.finish(Ok("Installed parakeet:v3".into())));
        assert!(!ops.busy());
        assert_eq!(ops.running(), None);
        assert_eq!(ops.label().as_deref(), Some("Installed parakeet:v3."));
        assert!(!ops.finish(Ok("again".into())), "already finished");
        assert_eq!(ops.label().as_deref(), Some("Installed parakeet:v3."));

        // Remove failing: the reason stays, shortened.
        let remove = Request::Remove("parakeet:v3");
        assert_eq!(ops.begin(remove), Ok(()));
        assert_eq!(ops.label().as_deref(), Some("Removing parakeet:v3..."));
        ops.progress(50); // progress belongs to an install only
        assert_eq!(ops.label().as_deref(), Some("Removing parakeet:v3..."));
        let long = format!("Cannot remove the speech model: {}", "x".repeat(400));
        assert!(ops.finish(Err(long)));
        let label = ops.label().unwrap();
        assert!(
            label.starts_with("Removing parakeet:v3 failed: Cannot remove"),
            "{label}"
        );
        assert_eq!(label.chars().count(), "Removing parakeet:v3 failed: ".len() + MAX_ERROR);
        assert_eq!(
            ops.phase(),
            &Phase::Failed {
                request: remove,
                message: shorten(
                    &format!("Cannot remove the speech model: {}", "x".repeat(400)),
                    MAX_ERROR
                ),
            }
        );
        // A new command starts cleanly from Failed.
        assert_eq!(ops.begin(Request::Status), Ok(()));
        assert_eq!(ops.label().as_deref(), Some("Checking local speech models..."));
        assert!(ops.finish(Ok(String::new())));
        assert_eq!(ops.label(), None, "a successful check is spoken by the runtime line");
        // A failed check is the runtime line's reason too.
        assert_eq!(ops.begin(Request::Status), Ok(()));
        assert!(ops.finish(Err("ModuleNotFoundError: No module named 'freefall'".into())));
        assert_eq!(
            ops.label().as_deref(),
            Some("Cannot check local speech models: ModuleNotFoundError: No module named 'freefall'")
        );
    }

    #[test]
    fn buttons_follow_the_status_the_setting_and_the_running_command() {
        let state = |phase: &Phase, status: Option<&Status>, stt: &str, i: usize| {
            let [a, b, c] = buttons(phase, status, stt, i);
            [(a.label, a.enabled), (b.label, b.enabled), (c.label, c.enabled)]
        };
        let on = |l: &str| (l.to_string(), true);
        let off = |l: &str| (l.to_string(), false);
        let idle = Phase::Idle;
        let ready = ready_status();

        // Before the first status answer nothing is known: only Install.
        assert_eq!(state(&idle, None, "", 0), [on("Install"), off("Remove"), off("Use")]);
        assert_eq!(model_label(0, None), "parakeet:v3 — checking...");

        // Installed and not the setting: all three make sense except Install.
        assert_eq!(
            state(&idle, Some(&ready), "", 0),
            [off("Install"), on("Remove"), on("Use")]
        );
        assert_eq!(model_label(0, Some(&ready)), "parakeet:v3 — installed");
        // Installed and already the stt setting: Use says so and is off.
        assert_eq!(
            state(&idle, Some(&ready), "parakeet:v3", 0),
            [off("Install"), on("Remove"), off("In use")]
        );
        // Trimmed setting still counts as in use.
        assert_eq!(
            state(&idle, Some(&ready), " whisper:small ", 2),
            [off("Install"), on("Remove"), off("In use")]
        );
        // Not installed: only Install.
        assert_eq!(
            state(&idle, Some(&ready), "", 1),
            [on("Install"), off("Remove"), off("Use")]
        );
        assert_eq!(model_label(1, Some(&ready)), "canary:180m-flash — not installed");
        // A non-local setting is never "In use" for a local model.
        assert_eq!(
            state(&idle, Some(&ready), "openai:gpt-4o-mini-transcribe", 0),
            [off("Install"), on("Remove"), on("Use")]
        );

        // While installing, every button is off and that model says so.
        let busy = Phase::Busy {
            request: Request::Install("parakeet:v3"),
            percent: Some(40),
        };
        assert_eq!(
            state(&busy, Some(&ready), "", 0),
            [off("Installing..."), off("Remove"), off("Use")]
        );
        assert_eq!(
            state(&busy, Some(&ready), "", 2),
            [off("Install"), off("Remove"), off("Use")]
        );
        let busy = Phase::Busy {
            request: Request::Remove("whisper:small"),
            percent: None,
        };
        assert_eq!(
            state(&busy, Some(&ready), "", 2),
            [off("Install"), off("Removing..."), off("Use")]
        );
        let checking = Phase::Busy {
            request: Request::Status,
            percent: None,
        };
        assert_eq!(
            state(&checking, Some(&ready), "", 0),
            [off("Install"), off("Remove"), off("Use")]
        );
        // Runtime missing: the CLI reports nothing as ready.
        let missing = Status {
            runtime: Runtime::Missing("no local-stt extra".into()),
            installed: [false; 4],
        };
        assert_eq!(
            state(&idle, Some(&missing), "parakeet:v3", 0),
            [on("Install"), off("Remove"), off("In use")]
        );
        assert_eq!(
            state(&idle, Some(&missing), "", 1),
            [on("Install"), off("Remove"), off("Use")]
        );
        // Out-of-range rows are inert.
        assert_eq!(
            state(&idle, Some(&ready), "", 9),
            [off("Install"), off("Remove"), off("Use")]
        );
    }

    #[test]
    fn runtime_text_names_the_clis_reason_or_the_failure() {
        assert!(runtime_text(None).contains("Checking"));
        assert_eq!(
            runtime_text(Some(&Err("ModuleNotFoundError: No module named 'freefall'".into()))),
            "Cannot check local speech models: ModuleNotFoundError: No module named 'freefall'"
        );
        let ready = ready_status();
        assert!(runtime_text(Some(&Ok(ready))).contains("available"));
        let missing = Status {
            runtime: Runtime::Missing("On-device speech is not part of this brain (the local-stt extra).".into()),
            installed: [false; 4],
        };
        assert_eq!(
            runtime_text(Some(&Ok(missing))),
            "On-device speech is not part of this brain (the local-stt extra)."
        );
        let unsupported = Status {
            runtime: Runtime::Unsupported("On-device speech needs Python 3.12 or 3.13.".into()),
            installed: [false; 4],
        };
        assert_eq!(
            runtime_text(Some(&Ok(unsupported))),
            "On-device speech needs Python 3.12 or 3.13."
        );
    }

    #[test]
    fn without_a_brain_python_the_failure_is_plain_and_never_spawns_anything() {
        let done = run(Request::Install("parakeet:v3"), r"C:\no\such\python.exe", &|_| {});
        assert_eq!(done.request, Request::Install("parakeet:v3"));
        let err = done.result.unwrap_err();
        assert!(
            err.contains("does not exist") && err.contains("no\\such\\python.exe"),
            "{err}"
        );
        assert_eq!(done.status, Some(Err(err)));
    }
}
