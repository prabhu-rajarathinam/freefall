//! The app's settings and the keys it hands the brain.
//!
//! Settings live in `%APPDATA%\Freefall\windows-app.json`. Keys never do:
//! they are kept in Windows Credential Manager ([`crate::credentials`]) and
//! given to the brain only as environment variables of the brain process the
//! app starts. [`Secret`] never prints its value.

use std::path::{Path, PathBuf};

use freefall_client_core::protocol::{DEFAULT_BRAIN_URL, Mode};
use serde::{Deserialize, Serialize};

use crate::{hotkey, mode};

/// The settings file under `%APPDATA%\Freefall`.
pub const FILE: &str = "windows-app.json";

/// The key names the app can keep, one per company (as the brain reads them).
pub const KEY_NAMES: [&str; 8] = [
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "OPENROUTER_API_KEY",
    "GEMINI_API_KEY",
    "GROQ_API_KEY",
    "DEEPSEEK_API_KEY",
    "DASHSCOPE_API_KEY",
    "DEEPGRAM_API_KEY",
];

/// Speech-to-text choices offered in Settings; empty keeps the brain's own.
pub const STT_CHOICES: [&str; 6] = ["", "off", "whisper-local", "openai", "groq", "gemini"];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// `provider:model` for the planner (FREEFALL_PROVIDER); empty: the
    /// brain's config file decides.
    pub provider: String,
    /// Speech-to-text (FREEFALL_STT); empty: the brain's config decides.
    pub stt: String,
    /// The user's choice for safety confirmations: on, the brain asks before
    /// sending, deleting, paying, entering credentials and quitting or
    /// closing; off, the app tells the brain it started `confirmations: false`
    /// in session.create, so every action runs without asking (deny rules
    /// still apply). A brain the app did not start keeps its own setting.
    pub confirmations: bool,
    pub launch_at_login: bool,
    /// Private mode: share only this app's windows. None: the full screen.
    pub private_app: Option<String>,
    /// The mode selected at start. Never Drive ([`mode::startable`]).
    pub mode: Mode,
    pub hotkey: String,
    pub brain_url: String,
    /// A Python with the brain installed, for a build outside the MSI (the
    /// MSI's bundled brain is found next to the app). Empty: bundled only.
    pub brain_python: String,
    /// How long one task may run, in seconds.
    pub task_seconds: u64,
    /// Spoken replies: read every `say:` reply aloud with the Windows
    /// built-in voice, and play the Live model's voice. Off by default;
    /// missing in older files means off.
    pub speak_replies: bool,
    /// Live mode's model (`gemini-live:<model>` or `openai-realtime:<model>`,
    /// FREEFALL_LIVE_PROVIDER). Empty: the app's default
    /// (`gemini-live:gemini-live-1`).
    pub live_provider: String,
    /// One-time Setup was finished ([`crate::setup`]). Missing in older files:
    /// false, so the first start after an update shows Setup once.
    pub setup_done: bool,
    /// The app version Setup was finished for. Empty before Setup; an app
    /// update gives another version, so Setup runs once again.
    pub setup_version: String,
    /// Drive remembered: you typed `drive` once in Setup, so Drive tasks and
    /// Drive Live sessions do not ask again and Drive stays selected after a
    /// run. Off (the default): every Drive run asks for the typed word and
    /// falls back to Dry-run. A preference, not a secret, kept here (never in
    /// Credential Manager).
    pub allow_drive: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            provider: String::new(),
            stt: String::new(),
            confirmations: true,
            launch_at_login: false,
            private_app: None,
            mode: Mode::DryRun,
            hotkey: hotkey::DEFAULT.into(),
            brain_url: DEFAULT_BRAIN_URL.into(),
            brain_python: String::new(),
            task_seconds: 120,
            speak_replies: false,
            live_provider: String::new(),
            setup_done: false,
            setup_version: String::new(),
            allow_drive: false,
        }
    }
}

impl Settings {
    /// Read `path`; defaults when it is missing or unreadable. Drive is never
    /// a starting mode, whatever the file says.
    pub fn load(path: &Path) -> Settings {
        let mut s: Settings = std::fs::read_to_string(path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        s.normalize();
        s
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let mut s = self.clone();
        s.normalize();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("cannot keep the settings in {}: {e}", dir.display()))?;
        }
        let text = serde_json::to_string_pretty(&s).expect("settings serialize");
        std::fs::write(path, text).map_err(|e| format!("cannot keep the settings in {}: {e}", path.display()))
    }

    fn normalize(&mut self) {
        self.mode = mode::startable(self.mode);
        self.provider = self.provider.trim().to_string();
        self.stt = self.stt.trim().to_string();
        self.live_provider = self.live_provider.trim().to_string();
        self.setup_version = self.setup_version.trim().to_string();
        self.private_app = self
            .private_app
            .take()
            .map(|a| a.trim().to_string())
            .filter(|a| !a.is_empty());
        if self.task_seconds == 0 {
            self.task_seconds = Settings::default().task_seconds;
        }
    }

    /// The brain's environment from these settings: the planner and
    /// speech-to-text names (keys are added by [`brain_env`]).
    fn named_env(&self) -> Vec<(String, String)> {
        let mut env = Vec::new();
        if !self.provider.is_empty() {
            env.push(("FREEFALL_PROVIDER".to_string(), self.provider.clone()));
        }
        if !self.stt.is_empty() {
            env.push(("FREEFALL_STT".to_string(), self.stt.clone()));
        }
        if !self.live_provider.is_empty() {
            env.push(("FREEFALL_LIVE_PROVIDER".to_string(), self.live_provider.clone()));
        }
        env
    }
}

/// `%APPDATA%\Freefall\windows-app.json`, else under the home folder.
pub fn default_path() -> Option<PathBuf> {
    let base = ["APPDATA", "USERPROFILE", "HOME"]
        .iter()
        .find_map(|name| std::env::var_os(name).filter(|v| !v.is_empty()))?;
    Some(Path::new(&base).join("Freefall").join(FILE))
}

/// The key a `provider:model` needs, if any (local models need none).
pub fn key_name(provider: &str) -> Option<&'static str> {
    let company = provider
        .split(':')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    Some(match company.as_str() {
        "anthropic" | "claude" => "ANTHROPIC_API_KEY",
        "openai" | "openai-realtime" | "realtime" => "OPENAI_API_KEY",
        "openrouter" => "OPENROUTER_API_KEY",
        "gemini" | "google" | "gemini-live" | "gemini-duplex" => "GEMINI_API_KEY",
        "groq" => "GROQ_API_KEY",
        "deepseek" => "DEEPSEEK_API_KEY",
        "dashscope" | "qwen" | "qwen-omni" => "DASHSCOPE_API_KEY",
        "deepgram" => "DEEPGRAM_API_KEY",
        _ => return None,
    })
}

/// A key or token. Its value is only read by [`Secret::expose`]; Debug and
/// every message print `<redacted>`.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Secret(value.into())
    }

    /// The value, for the brain's environment or Credential Manager only.
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.trim().is_empty()
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

/// The brain's environment: the settings' names, then each stored key.
pub fn brain_env(settings: &Settings, keys: &[(String, Secret)]) -> Vec<(String, Secret)> {
    let mut env: Vec<(String, Secret)> = settings
        .named_env()
        .into_iter()
        .map(|(k, v)| (k, Secret::new(v)))
        .collect();
    env.extend(keys.iter().filter(|(_, v)| !v.is_empty()).cloned());
    env
}

/// What Settings shows for a key: whether it is kept, never any of it.
pub fn key_status(name: &str, saved: bool) -> String {
    if saved {
        format!("{name}: saved in Windows Credential Manager")
    } else {
        format!("{name}: not saved")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("freefall-app-settings-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d.join(FILE)
    }

    #[test]
    fn settings_round_trip_and_never_start_in_drive() {
        let path = temp("round");
        assert_eq!(Settings::load(&path), Settings::default(), "missing file: defaults");
        let s = Settings {
            provider: " anthropic:claude-sonnet-5 ".into(),
            private_app: Some("  ".into()),
            mode: Mode::Drive,
            ..Settings::default()
        };
        s.save(&path).unwrap();
        let back = Settings::load(&path);
        assert_eq!(back.provider, "anthropic:claude-sonnet-5");
        assert_eq!(back.private_app, None);
        assert_eq!(back.mode, Mode::DryRun, "Drive is never kept");
        std::fs::write(&path, r#"{"mode":"drive","hotkey":"Alt+Q"}"#).unwrap();
        let edited = Settings::load(&path);
        assert_eq!((edited.mode, edited.hotkey.as_str()), (Mode::DryRun, "Alt+Q"));
        std::fs::write(&path, b"{not json").unwrap();
        assert_eq!(Settings::load(&path), Settings::default());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn spoken_replies_are_off_by_default_and_round_trip() {
        assert!(!Settings::default().speak_replies);
        let path = temp("speak");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // An older settings file has no `speak_replies`: it loads as off.
        std::fs::write(&path, r#"{"provider":"openai:gpt-5","hotkey":"Alt+Q"}"#).unwrap();
        let old = Settings::load(&path);
        assert!(!old.speak_replies);
        assert_eq!(old.hotkey, "Alt+Q");
        let on = Settings {
            speak_replies: true,
            ..Settings::default()
        };
        on.save(&path).unwrap();
        assert!(Settings::load(&path).speak_replies);
        let stored = std::fs::read_to_string(&path).unwrap();
        assert!(stored.contains("\"speak_replies\": true"), "{stored}");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn keys_go_to_the_brain_environment_only_and_never_print() {
        let path = temp("keys");
        let key = Secret::new("sk-ant-test-1234567890");
        let s = Settings {
            provider: "anthropic:claude-sonnet-5".into(),
            stt: "whisper-local".into(),
            ..Settings::default()
        };
        let env = brain_env(
            &s,
            &[
                ("ANTHROPIC_API_KEY".into(), key.clone()),
                ("OPENAI_API_KEY".into(), Secret::new("  ")),
            ],
        );
        let names: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(names, ["FREEFALL_PROVIDER", "FREEFALL_STT", "ANTHROPIC_API_KEY"]);
        assert_eq!(env[2].1.expose(), key.expose());
        let printed = format!("{env:?} {key:?}");
        assert!(!printed.contains("sk-ant"), "{printed}");
        assert!(printed.contains("<redacted>"));
        s.save(&path).unwrap();
        let stored = std::fs::read_to_string(&path).unwrap();
        assert!(
            !stored.contains("sk-ant") && !stored.to_lowercase().contains("api_key"),
            "{stored}"
        );
        assert_eq!(
            key_status("ANTHROPIC_API_KEY", true),
            "ANTHROPIC_API_KEY: saved in Windows Credential Manager"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn live_provider_round_trips_and_reaches_the_brains_environment() {
        assert!(Settings::default().live_provider.is_empty());
        let path = temp("live");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // An older settings file has no live_provider: it loads as empty (the default model).
        std::fs::write(&path, r#"{"provider":"openai:gpt-5"}"#).unwrap();
        assert!(Settings::load(&path).live_provider.is_empty());
        let s = Settings {
            live_provider: "  openai-realtime:gpt-realtime-2.1  ".into(),
            ..Settings::default()
        };
        s.save(&path).unwrap();
        let back = Settings::load(&path);
        assert_eq!(back.live_provider, "openai-realtime:gpt-realtime-2.1");
        let stored = std::fs::read_to_string(&path).unwrap();
        assert!(
            stored.contains("\"live_provider\": \"openai-realtime:gpt-realtime-2.1\""),
            "{stored}"
        );
        let env = brain_env(&back, &[("OPENAI_API_KEY".into(), Secret::new("sk-live-test-secret"))]);
        let names: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(names, ["FREEFALL_LIVE_PROVIDER", "OPENAI_API_KEY"]);
        assert!(!format!("{env:?}").contains("sk-live-test-secret"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn setup_and_allow_drive_default_off_and_round_trip() {
        let d = Settings::default();
        assert!(!d.setup_done && d.setup_version.is_empty() && !d.allow_drive);
        assert!(d.confirmations, "confirmations stay on by default");
        let path = temp("setup");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // An older settings file has none of the new fields: loads as never
        // set up (so Setup runs once after the update), Drive not allowed.
        std::fs::write(&path, r#"{"provider":"openai:gpt-5","confirmations":false}"#).unwrap();
        let old = Settings::load(&path);
        assert!(!old.setup_done);
        assert!(old.setup_version.is_empty());
        assert!(!old.allow_drive);
        assert!(!old.confirmations && old.provider == "openai:gpt-5", "old values kept");
        let s = Settings {
            setup_done: true,
            setup_version: " 1.4.0 ".into(),
            allow_drive: true,
            ..Settings::default()
        };
        s.save(&path).unwrap();
        let back = Settings::load(&path);
        assert!(back.setup_done);
        assert_eq!(back.setup_version, "1.4.0");
        assert!(back.allow_drive);
        let stored = std::fs::read_to_string(&path).unwrap();
        assert!(stored.contains("\"setup_done\": true"), "{stored}");
        assert!(stored.contains("\"setup_version\": \"1.4.0\""), "{stored}");
        assert!(stored.contains("\"allow_drive\": true"), "{stored}");
        // Drive is still never a starting mode, whatever allow_drive says.
        std::fs::write(
            &path,
            r#"{"mode":"drive","allow_drive":true,"setup_done":true,"setup_version":"1.4.0"}"#,
        )
        .unwrap();
        let edited = Settings::load(&path);
        assert_eq!(edited.mode, Mode::DryRun);
        assert!(edited.allow_drive);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn the_provider_names_its_key() {
        assert_eq!(key_name("anthropic:claude-sonnet-5"), Some("ANTHROPIC_API_KEY"));
        assert_eq!(
            key_name("openrouter:anthropic/claude-haiku-5.5"),
            Some("OPENROUTER_API_KEY")
        );
        assert_eq!(key_name("Gemini:gemini-3"), Some("GEMINI_API_KEY"));
        assert_eq!(key_name("gemini-live:gemini-live-1"), Some("GEMINI_API_KEY"));
        assert_eq!(key_name("gemini-live:gemini-4-live"), Some("GEMINI_API_KEY"));
        assert_eq!(key_name("openai-realtime:gpt-realtime-2.1"), Some("OPENAI_API_KEY"));
        assert_eq!(key_name("realtime:gpt-realtime"), Some("OPENAI_API_KEY"));
        assert_eq!(key_name("fake:fixture"), None);
        assert_eq!(key_name("ollama:llava:13b"), None);
        assert_eq!(key_name(""), None);
        for provider in [
            "anthropic",
            "openai",
            "openrouter",
            "gemini",
            "groq",
            "deepseek",
            "dashscope",
            "deepgram",
        ] {
            assert!(KEY_NAMES.contains(&key_name(provider).unwrap()), "{provider}");
        }
    }
}
