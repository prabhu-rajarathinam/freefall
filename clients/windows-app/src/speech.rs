//! Spoken replies: every `say` line from the brain can be read aloud by the
//! Windows built-in voice (System.Speech over SAPI), off by default.
//!
//! The same boundary as the macOS app's `Speech.swift`: replies are opt-in,
//! each reply is spoken as it arrives, a new reply replaces the one still
//! being spoken, and Stop (or the talk shortcut) silences it at once.
//! Nothing here ever speaks a consent question: only `say:` replies are
//! handed to [`Speaker::speak`], and [`sanitize`] refuses text that looks
//! like a credential.
//!
//! All the decisions (cleaning the text, the latest-reply-wins queue, the
//! generation counter that cancels speech, when a reply is refused) are
//! OS-neutral and unit-tested with a fake backend. The Windows voice is a
//! hidden `powershell.exe` child running System.Speech's
//! `SpeechSynthesizer`: the text reaches it as base64 in an environment
//! variable, never on the command line, and the child has no console window.

use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

/// The longest reply spoken, in characters. Longer replies are cut.
pub const MAX_CHARS: usize = 1000;

/// Phrases that mark text as carrying a credential; such text is never read
/// aloud. Checked on the lowercased text.
const SECRET_PHRASES: [&str; 6] = [
    "api_key",
    "api key",
    "bearer ",
    "authorization:",
    "password:",
    "-----begin ",
];

/// Prefixes of well-known key and token formats. A token is flagged when it
/// starts with one of these and has at least [`SECRET_TOKEN_MIN`] characters,
/// so an ordinary word such as "task-force" is not mistaken for an `sk-` key.
const SECRET_PREFIXES: [&str; 15] = [
    "sk-",
    "sk_",
    "ghp_",
    "gho_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "xoxs-",
    "akia",
    "aiza",
    "glpat-",
    "npm_",
];

const SECRET_TOKEN_MIN: usize = 16;

/// Clean up a reply for speaking: control characters dropped (line breaks and
/// runs of whitespace become one space), trimmed, cut to [`MAX_CHARS`]
/// characters. `None` when nothing would be said, or when the text looks like
/// it carries a key or another secret ([`looks_like_secret`]).
pub fn sanitize(text: &str) -> Option<String> {
    let mut out = String::new();
    let mut len = 0usize;
    let mut space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            space = !out.is_empty();
            continue;
        }
        if ch.is_control() {
            continue;
        }
        if len == MAX_CHARS {
            break;
        }
        if space {
            // The space needs room for at least one character after it.
            if len + 2 > MAX_CHARS {
                break;
            }
            out.push(' ');
            len += 1;
        }
        space = false;
        out.push(ch);
        len += 1;
    }
    if out.is_empty() || looks_like_secret(&out) {
        return None;
    }
    Some(out)
}

/// Whether `text` looks like it holds an API key, a token or a password.
/// Deliberately cautious: a reply that is refused is not spoken, which is
/// better than reading a secret aloud.
pub fn looks_like_secret(text: &str) -> bool {
    let lower = text.to_lowercase();
    if SECRET_PHRASES.iter().any(|p| lower.contains(p)) {
        return true;
    }
    text.split_whitespace().any(|word| {
        let tok =
            word.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_' && c != '+' && c != '/');
        let tok_lower = tok.to_ascii_lowercase();
        if tok_lower.len() >= SECRET_TOKEN_MIN && SECRET_PREFIXES.iter().any(|p| tok_lower.starts_with(p)) {
            return true;
        }
        // A long opaque run of letters, digits and base64 characters with
        // both letters and digits (a key or a token); not a URL.
        tok.len() >= 32
            && !tok_lower.starts_with("http")
            && tok
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '_' | '-' | '='))
            && tok.chars().any(|c| c.is_ascii_digit())
            && tok.chars().any(|c| c.is_ascii_alphabetic())
    })
}

/// Where spoken text goes. `speak` is called from the speaker's worker
/// thread only, one utterance at a time; `stop` may be called from any
/// thread at any time and must make a `speak` in progress return promptly.
pub trait Backend: Send + Sync + 'static {
    /// Why speech cannot work here, if it cannot.
    fn unavailable(&self) -> Option<String>;
    /// Speak `text` (already sanitised) to the end. `cancelled` turns true
    /// once this utterance was stopped or replaced: check it before starting
    /// and give up (`Ok(())`) as soon as it is true. `Err` means speech is
    /// unavailable; the reason is kept and speech is not attempted again.
    fn speak(&self, text: &str, cancelled: &(dyn Fn() -> bool + Sync)) -> Result<(), String>;
    /// Stop whatever is being spoken now. Safe to call any time, from any
    /// thread, and when nothing is being spoken.
    fn stop(&self);
}

struct State {
    enabled: bool,
    /// Bumped by every new reply, `stop()` and `set_enabled(false)`. An
    /// utterance from an older generation is cancelled.
    generation: u64,
    /// The latest reply waiting for the worker (older ones are replaced).
    pending: Option<(u64, String)>,
    worker: Option<JoinHandle<()>>,
    closed: bool,
    /// Set at start when the backend cannot speak, or on the first failure.
    unavailable: Option<String>,
    speaking: bool,
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Spoken replies for the app. Off until [`Speaker::set_enabled(true)`].
///
/// `Send + Sync`: the UI thread may keep it in its state and call `speak`
/// and `stop` from any thread. A worker thread speaks one utterance at a
/// time; a new `speak` replaces the one in progress. Dropping the speaker
/// stops any voice at once.
pub struct Speaker {
    shared: Arc<Shared>,
    backend: Arc<dyn Backend>,
}

impl Speaker {
    /// The Windows built-in voice, off by default.
    pub fn new() -> Speaker {
        Speaker::with_backend(Arc::new(platform::SystemVoice::new()), false)
    }

    /// A speaker over any backend (`enabled` for tests or future engines).
    pub fn with_backend(backend: Arc<dyn Backend>, enabled: bool) -> Speaker {
        let unavailable = backend.unavailable();
        Speaker {
            shared: Arc::new(Shared {
                state: Mutex::new(State {
                    enabled,
                    generation: 0,
                    pending: None,
                    worker: None,
                    closed: false,
                    unavailable,
                    speaking: false,
                }),
                wake: Condvar::new(),
            }),
            backend,
        }
    }

    /// Speak `text` as the reply to read aloud. Non-blocking. Does nothing
    /// when speech is off, when the text sanitises to nothing (empty, or
    /// looking like a secret), or when the voice is unavailable. Otherwise
    /// any reply being spoken or waiting is dropped and this one is spoken.
    pub fn speak(&self, text: &str) {
        let Some(text) = sanitize(text) else { return };
        let mut st = self.shared.lock();
        if !st.enabled || st.closed || st.unavailable.is_some() {
            return;
        }
        st.generation += 1;
        st.pending = Some((st.generation, text));
        if st.worker.is_none() {
            let shared = self.shared.clone();
            let backend = self.backend.clone();
            match std::thread::Builder::new()
                .name("freefall-speech".into())
                .spawn(move || work(shared, backend))
            {
                Ok(h) => st.worker = Some(h),
                Err(e) => {
                    st.unavailable = Some(format!("cannot start the speech thread: {e}"));
                    return;
                }
            }
        }
        drop(st);
        self.shared.wake.notify_all();
    }

    /// Silence the voice at once and drop any reply waiting to be spoken.
    pub fn stop(&self) {
        {
            let mut st = self.shared.lock();
            st.generation += 1;
            st.pending = None;
        }
        self.backend.stop();
    }

    /// Turn spoken replies on or off. Turning them off also silences what is
    /// being spoken.
    pub fn set_enabled(&self, on: bool) {
        self.shared.lock().enabled = on;
        if on {
            self.shared.wake.notify_all();
        } else {
            self.stop();
        }
    }

    pub fn enabled(&self) -> bool {
        self.shared.lock().enabled
    }

    /// Whether an utterance is being spoken right now.
    pub fn speaking(&self) -> bool {
        self.shared.lock().speaking
    }

    /// Whether a reply is queued to be spoken or is being spoken right now.
    /// Used by the HUD, which polls it while speech is active because the
    /// worker ends asynchronously without an event of its own.
    pub fn active(&self) -> bool {
        let st = self.shared.lock();
        st.speaking || st.pending.is_some()
    }

    /// Why speech cannot be used, if it cannot (no voice on this system, or
    /// the first failure). The app logs this once and keeps running.
    pub fn unavailable(&self) -> Option<String> {
        self.shared.lock().unavailable.clone()
    }
}

impl Default for Speaker {
    fn default() -> Self {
        Speaker::new()
    }
}

impl Drop for Speaker {
    fn drop(&mut self) {
        let worker = {
            let mut st = self.shared.lock();
            st.closed = true;
            st.generation += 1;
            st.pending = None;
            st.worker.take()
        };
        self.backend.stop();
        self.shared.wake.notify_all();
        if let Some(h) = worker {
            let _ = h.join();
        }
    }
}

/// The worker: one utterance at a time, the newest reply only, each
/// cancelled as soon as its generation is no longer current.
fn work(shared: Arc<Shared>, backend: Arc<dyn Backend>) {
    loop {
        let (generation, text) = {
            let mut st = shared.lock();
            loop {
                if st.closed {
                    return;
                }
                // A reply for an older generation is stale: drop it.
                if st.pending.as_ref().is_some_and(|(g, _)| *g != st.generation) {
                    st.pending = None;
                }
                if st.enabled && st.unavailable.is_none() && st.pending.is_some() {
                    break;
                }
                st = shared.wake.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            let (generation, text) = st.pending.take().expect("pending was checked");
            st.speaking = true;
            (generation, text)
        };
        let cancelled = || {
            let st = shared.lock();
            st.closed || !st.enabled || st.generation != generation
        };
        let result = backend.speak(&text, &cancelled);
        let mut st = shared.lock();
        st.speaking = false;
        let stale = st.closed || !st.enabled || st.generation != generation;
        if let Err(e) = result
            && !stale
            && st.unavailable.is_none()
        {
            st.unavailable = Some(e);
        }
    }
}

/// Standard base64 with padding (RFC 4648), for passing UTF-8 text and the
/// PowerShell script to the child without quoting or injection.
#[cfg(any(windows, test))]
fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        out.push(TABLE[(b[0] >> 2) as usize] as char);
        out.push(TABLE[(((b[0] & 0x03) << 4) | (b[1] >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(((b[1] & 0x0f) << 2) | (b[2] >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(b[2] & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(windows)]
mod platform {
    use std::io::Read;
    use std::os::windows::process::CommandExt;
    use std::path::PathBuf;
    use std::process::{Child, Command, Stdio};
    use std::sync::Mutex;
    use std::thread;
    use std::time::{Duration, Instant};

    use super::Backend;

    /// No console window for the child: the app is a GUI program.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    /// The child's script reads the text from this variable (base64 UTF-8).
    const TEXT_VAR: &str = "FREEFALL_SPEECH_TEXT";
    /// Fixed script, sent with `-EncodedCommand` (UTF-16LE base64), so the
    /// command line never contains any of the reply's text.
    const SCRIPT: &str = r#"$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
Add-Type -AssemblyName System.Speech
$b = $env:FREEFALL_SPEECH_TEXT
if ([string]::IsNullOrEmpty($b)) { exit 0 }
$text = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($b))
$s = New-Object System.Speech.Synthesis.SpeechSynthesizer
try { $s.Speak($text) } finally { $s.Dispose() }
exit 0
"#;

    const MISSING: &str = "Windows PowerShell with System.Speech was not found; spoken replies are unavailable";

    /// Windows PowerShell 5.1, the one with System.Speech built in.
    fn powershell() -> Option<PathBuf> {
        let root = std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
        let exe = root
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe");
        exe.is_file().then_some(exe)
    }

    /// The Windows built-in voice: one hidden `powershell.exe` child per
    /// utterance. `stop` kills the live child, which silences it at once.
    pub(super) struct SystemVoice {
        exe: Option<PathBuf>,
        child: Mutex<Option<Child>>,
    }

    impl SystemVoice {
        pub(super) fn new() -> SystemVoice {
            SystemVoice {
                exe: powershell(),
                child: Mutex::new(None),
            }
        }
    }

    impl Backend for SystemVoice {
        fn unavailable(&self) -> Option<String> {
            self.exe.is_none().then(|| MISSING.to_string())
        }

        fn speak(&self, text: &str, cancelled: &(dyn Fn() -> bool + Sync)) -> Result<(), String> {
            let Some(exe) = &self.exe else {
                return Err(MISSING.to_string());
            };
            if cancelled() {
                return Ok(());
            }
            let script: Vec<u8> = SCRIPT.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let child = Command::new(exe)
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-WindowStyle",
                    "Hidden",
                    "-EncodedCommand",
                ])
                .arg(super::base64(&script))
                .env(TEXT_VAR, super::base64(text.as_bytes()))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .map_err(|e| format!("cannot start the Windows voice: {e}"))?;
            *self.child.lock().unwrap_or_else(|e| e.into_inner()) = Some(child);
            // Generous cap so a stuck child cannot hold the worker forever.
            let limit = Duration::from_secs(60) + Duration::from_millis(text.chars().count() as u64 * 120);
            let started = Instant::now();
            let (status, err) = loop {
                {
                    let mut slot = self.child.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(c) = slot.as_mut() else {
                        // `stop` took the child and killed it.
                        return Ok(());
                    };
                    match c.try_wait() {
                        Ok(Some(status)) => {
                            let mut err = String::new();
                            if let Some(mut e) = c.stderr.take() {
                                let _ = e.read_to_string(&mut err);
                            }
                            *slot = None;
                            break (status, err);
                        }
                        Ok(None) => {}
                        Err(e) => {
                            let _ = c.kill();
                            let _ = c.wait();
                            *slot = None;
                            return Err(format!("the Windows voice failed: {e}"));
                        }
                    }
                }
                if cancelled() {
                    self.stop();
                    return Ok(());
                }
                if started.elapsed() > limit {
                    self.stop();
                    return Err("the Windows voice took too long and was stopped".to_string());
                }
                thread::sleep(Duration::from_millis(15));
            };
            if status.success() {
                return Ok(());
            }
            let why = err
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty() && !l.starts_with("#< CLIXML"))
                .unwrap_or("no message");
            Err(format!("the Windows voice failed ({status}): {why}"))
        }

        fn stop(&self) {
            let child = self.child.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(mut c) = child {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }

    impl Drop for SystemVoice {
        fn drop(&mut self) {
            self.stop();
        }
    }
}

#[cfg(not(windows))]
mod platform {
    use super::Backend;

    const WHY: &str = "spoken replies need Windows; the built-in voice is not available on this OS";

    /// No built-in voice on this OS: reports why and says nothing.
    pub(super) struct SystemVoice;

    impl SystemVoice {
        pub(super) fn new() -> SystemVoice {
            SystemVoice
        }
    }

    impl Backend for SystemVoice {
        fn unavailable(&self) -> Option<String> {
            Some(WHY.to_string())
        }
        fn speak(&self, _text: &str, _cancelled: &(dyn Fn() -> bool + Sync)) -> Result<(), String> {
            Err(WHY.to_string())
        }
        fn stop(&self) {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::MutexGuard;
    use std::time::{Duration, Instant};

    fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[derive(Default)]
    struct FakeInner {
        started: Vec<String>,
        finished: Vec<String>,
        stops: usize,
        /// While true, `speak` waits for `release` or cancellation.
        block: bool,
        fail: Option<String>,
        unavailable: Option<String>,
    }

    /// A scripted backend: records what was started and what finished.
    #[derive(Default)]
    struct Fake {
        inner: Mutex<FakeInner>,
        wake: Condvar,
    }

    impl Fake {
        fn new() -> Arc<Fake> {
            Arc::new(Fake::default())
        }
        fn lock(&self) -> MutexGuard<'_, FakeInner> {
            self.inner.lock().unwrap_or_else(|e| e.into_inner())
        }
        fn started(&self) -> Vec<String> {
            self.lock().started.clone()
        }
        fn finished(&self) -> Vec<String> {
            self.lock().finished.clone()
        }
        fn stops(&self) -> usize {
            self.lock().stops
        }
        fn block(&self) {
            self.lock().block = true;
        }
        fn release(&self) {
            self.lock().block = false;
            self.wake.notify_all();
        }
        fn fail(&self, why: &str) {
            self.lock().fail = Some(why.to_string());
            self.wake.notify_all();
        }
    }

    impl Backend for Fake {
        fn unavailable(&self) -> Option<String> {
            self.lock().unavailable.clone()
        }

        fn speak(&self, text: &str, cancelled: &(dyn Fn() -> bool + Sync)) -> Result<(), String> {
            let mut g = self.lock();
            g.started.push(text.to_string());
            if let Some(e) = &g.fail {
                return Err(e.clone());
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if cancelled() {
                    self.wake.notify_all();
                    return Ok(());
                }
                if let Some(e) = &g.fail {
                    return Err(e.clone());
                }
                if !g.block {
                    break;
                }
                if Instant::now() > deadline {
                    return Err("fake timed out".into());
                }
                let (guard, _) = self
                    .wake
                    .wait_timeout(g, Duration::from_millis(10))
                    .unwrap_or_else(|e| e.into_inner());
                g = guard;
            }
            g.finished.push(text.to_string());
            self.wake.notify_all();
            Ok(())
        }

        fn stop(&self) {
            let mut g = self.lock();
            g.stops += 1;
            self.wake.notify_all();
        }
    }

    #[test]
    fn sanitize_cleans_and_limits() {
        assert_eq!(sanitize("  Done.  ").as_deref(), Some("Done."));
        assert_eq!(
            sanitize("Opened\r\nNotepad.\tReady.").as_deref(),
            Some("Opened Notepad. Ready.")
        );
        assert_eq!(
            sanitize("bell\x07 and \x1b[31mred\x1b[0m").as_deref(),
            Some("bell and [31mred[0m")
        );
        assert_eq!(
            sanitize("caf\u{e9} \u{2014} \u{4f60}\u{597d}").as_deref(),
            Some("caf\u{e9} \u{2014} \u{4f60}\u{597d}")
        );
        assert_eq!(sanitize(""), None);
        assert_eq!(sanitize(" \r\n\t\u{2003} "), None);
        let long = "a".repeat(MAX_CHARS + 500);
        assert_eq!(sanitize(&long).unwrap().chars().count(), MAX_CHARS);
        let words = "word ".repeat(400);
        let cut = sanitize(&words).unwrap();
        assert!(cut.chars().count() <= MAX_CHARS && cut == cut.trim_end(), "{cut:?}");
        let multibyte = "\u{4f60}".repeat(MAX_CHARS + 10);
        assert_eq!(sanitize(&multibyte).unwrap().chars().count(), MAX_CHARS);
    }

    #[test]
    fn secrets_are_never_spoken() {
        for secret in [
            "The key is sk-ant-api03-abcdefghijklmnopqrstuvwxyz",
            "Use ghp_abcdefghijklmnopqrstuvwxyz0123456789 to push",
            "AIzaSyD-abcdefghijklmnopqrstuvwxyz01234",
            "Authorization: Bearer abc.def.ghi",
            "your api key is in the file",
            "API_KEY=abc",
            "-----BEGIN OPENSSH PRIVATE KEY-----",
            "the password: hunter2",
            "ghp_1234567890abcdef",
            "xoxb-1234567890-abcdefghij",
            "a1b2c3d4e5f6g7h8i9j0k1l2m3n4o5p6",
        ] {
            assert!(looks_like_secret(secret), "{secret}");
            assert_eq!(sanitize(secret), None, "{secret}");
        }
        for ordinary in [
            "Done. Opened Notepad.",
            "I opened the task-force page.",
            "The report is at https://example.com/files/2026/q4-summary-final.pdf",
            "Saved 12 files to the Documents folder.",
            "Desk lamp is on and the risk-free option is selected.",
        ] {
            assert!(!looks_like_secret(ordinary), "{ordinary}");
            assert_eq!(sanitize(ordinary).as_deref(), Some(ordinary), "{ordinary}");
        }
    }

    #[test]
    fn base64_matches_rfc_4648_vectors() {
        for (plain, encoded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(plain.as_bytes()), encoded, "{plain}");
        }
        assert_eq!(base64("caf\u{e9}".as_bytes()), "Y2Fmw6k=");
    }

    #[test]
    fn off_by_default_speaks_nothing() {
        let fake = Fake::new();
        let speaker = Speaker::with_backend(fake.clone(), false);
        assert!(!speaker.enabled());
        speaker.speak("Done.");
        speaker.speak("Opened Notepad.");
        std::thread::sleep(Duration::from_millis(40));
        assert!(fake.started().is_empty(), "off: nothing is spoken");
        assert_eq!(fake.stops(), 0);
        assert!(speaker.unavailable().is_none());

        speaker.set_enabled(true);
        assert!(speaker.enabled());
        speaker.speak("Done.");
        wait_until("Done.", || fake.finished() == ["Done."]);
        speaker.set_enabled(false);
        speaker.speak("Not spoken.");
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(fake.finished(), ["Done."]);
    }

    #[test]
    fn one_utterance_at_a_time_and_in_order() {
        let fake = Fake::new();
        let speaker = Speaker::with_backend(fake.clone(), true);
        fake.release();
        speaker.speak("First.");
        wait_until("First.", || fake.finished() == ["First."]);
        speaker.speak("Second.");
        wait_until("Second.", || fake.finished() == ["First.", "Second."]);
        assert_eq!(fake.started(), ["First.", "Second."]);
        assert!(speaker.unavailable().is_none());
    }

    #[test]
    fn a_new_reply_stops_the_one_being_spoken() {
        let fake = Fake::new();
        let speaker = Speaker::with_backend(fake.clone(), true);
        fake.block();
        speaker.speak("A long reply being spoken.");
        wait_until("first started", || fake.started().len() == 1);
        assert!(speaker.speaking());
        speaker.speak("The new reply.");
        // One worker: the second utterance starts only once the first noticed
        // it was replaced and gave up without finishing.
        wait_until("second started", || fake.started().len() == 2);
        assert!(fake.finished().is_empty(), "the first reply was cut off");
        fake.release();
        wait_until("second finished", || fake.finished() == ["The new reply."]);
        wait_until("idle", || !speaker.speaking());
        assert_eq!(fake.started(), ["A long reply being spoken.", "The new reply."]);
    }

    #[test]
    fn stop_silences_at_once_and_drops_waiting_replies() {
        let fake = Fake::new();
        let speaker = Speaker::with_backend(fake.clone(), true);
        fake.block();
        speaker.speak("Speaking now.");
        wait_until("started", || fake.started().len() == 1);
        let before = fake.stops();
        speaker.stop();
        wait_until("idle", || !speaker.speaking());
        assert!(fake.stops() > before, "the backend was told to stop");
        assert!(fake.finished().is_empty(), "nothing finished after stop");
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(fake.started(), ["Speaking now."], "stopped, not restarted");

        // Still usable after a stop.
        fake.release();
        speaker.speak("After the stop.");
        wait_until("after stop", || fake.finished() == ["After the stop."]);
        // Stopping when idle is harmless.
        speaker.stop();
        speaker.stop();
    }

    #[test]
    fn empty_and_secret_text_never_reach_the_backend() {
        let fake = Fake::new();
        let speaker = Speaker::with_backend(fake.clone(), true);
        fake.release();
        speaker.speak("   ");
        speaker.speak("\x00\x01");
        speaker.speak("The key is sk-ant-api03-abcdefghijklmnopqrstuvwxyz");
        std::thread::sleep(Duration::from_millis(40));
        assert!(fake.started().is_empty(), "{:?}", fake.started());
        assert!(!speaker.speaking());
    }

    #[test]
    fn a_failing_voice_is_reported_once_and_the_app_keeps_going() {
        let fake = Fake::new();
        fake.fail("no voice installed");
        let speaker = Speaker::with_backend(fake.clone(), true);
        speaker.speak("First try.");
        wait_until("failure recorded", || speaker.unavailable().is_some());
        assert_eq!(speaker.unavailable().as_deref(), Some("no voice installed"));
        speaker.speak("Second try.");
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(fake.started(), ["First try."], "not attempted again");
        assert!(speaker.unavailable().is_some());
    }

    #[test]
    fn an_unavailable_voice_says_so_and_speaks_nothing() {
        let fake = Fake::new();
        fake.lock().unavailable = Some("no voice here".into());
        let speaker = Speaker::with_backend(fake.clone(), true);
        assert_eq!(speaker.unavailable().as_deref(), Some("no voice here"));
        speaker.speak("Done.");
        speaker.stop();
        std::thread::sleep(Duration::from_millis(40));
        assert!(fake.started().is_empty());
        assert!(fake.finished().is_empty());
    }

    #[test]
    fn dropping_the_speaker_stops_the_voice() {
        let fake = Fake::new();
        let speaker = Speaker::with_backend(fake.clone(), true);
        fake.block();
        speaker.speak("Still talking.");
        wait_until("started", || fake.started().len() == 1);
        let before = fake.stops();
        drop(speaker);
        assert!(fake.stops() > before);
        assert!(fake.finished().is_empty());
    }

    /// Speaks aloud through the real Windows voice (the hidden PowerShell
    /// child). Run by hand with
    /// `cargo test -p freefall-windows-app speech -- --ignored`; it never
    /// runs in the normal test suite and leaves nothing playing.
    #[cfg(windows)]
    #[test]
    #[ignore = "plays audio on the Windows voice"]
    fn the_windows_voice_speaks_and_stop_kills_it_at_once() {
        let voice = Arc::new(platform::SystemVoice::new());
        assert!(Backend::unavailable(voice.as_ref()).is_none());
        assert_eq!(
            Backend::speak(voice.as_ref(), "Freefall speech test.", &|| false),
            Ok(())
        );

        let talking = voice.clone();
        let long = "Freefall is stopping this reply now. ".repeat(20);
        let handle = std::thread::spawn(move || Backend::speak(talking.as_ref(), &long, &|| false));
        std::thread::sleep(Duration::from_millis(2500));
        let started = Instant::now();
        Backend::stop(voice.as_ref());
        assert_eq!(handle.join().unwrap(), Ok(()), "a stopped utterance is not a failure");
        assert!(started.elapsed() < Duration::from_millis(800), "stop was not prompt");
    }

    #[test]
    fn the_real_backend_is_off_and_fails_soft() {
        let speaker = Speaker::new();
        assert!(!speaker.enabled(), "spoken replies are off by default");
        speaker.speak("Nothing should be heard.");
        #[cfg(not(windows))]
        assert!(speaker.unavailable().is_some(), "no built-in voice off Windows");
        // On Windows this only checks for powershell.exe; it starts no child.
        #[cfg(windows)]
        {
            let why = speaker.unavailable();
            assert!(why.is_none() || why.unwrap().contains("System.Speech"));
        }
    }
}
