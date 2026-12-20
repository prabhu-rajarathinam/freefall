//! Live mode checks made before anything is sent: which Live provider this
//! app offers, whether the key for it is saved, and the one speech setting
//! Live cannot work with ("Voice stays on this Mac").
//!
//! The brain checks these too and answers `live.state` with the reason; the
//! app checks first so a missing key fails clearly in the window and Live
//! stays off, with no microphone opened and no session started. Only the
//! brain the app started is checked here: a brain started some other way
//! keeps its own keys and settings, and its `live.state` error is shown.

use freefall_client_core::live::DEFAULT_PROVIDER;

use crate::settings;

/// Live vendors the desktop app offers (README: Live mode). The experimental
/// Qwen Omni stub and the offline `fake:` model are not offered; `fake:` is
/// accepted only by `--fake` runs (no screen captured, fake backends).
pub const APP_VENDORS: [&str; 6] = [
    "gemini-live",
    "gemini",
    "gemini-duplex",
    "openai-realtime",
    "realtime",
    "openai",
];

/// Whether speech-to-text keeps the voice on this computer, which rules Live
/// out: Live streams the microphone to its model.
pub fn voice_stays_local(stt: &str) -> bool {
    let stt = stt.trim().to_ascii_lowercase();
    stt == "whisper-local" || ["parakeet", "canary", "whisper:"].iter().any(|p| stt.starts_with(p))
}

/// The Live spec for the Settings field: empty means the default
/// (`gemini-live:gemini-live-1`); only the vendors this app offers are
/// accepted. `allow_fake`: the app runs with `--fake`.
pub fn spec(setting: &str, allow_fake: bool) -> Result<String, String> {
    let s = setting.trim();
    if s.is_empty() {
        return Ok(DEFAULT_PROVIDER.to_string());
    }
    let (vendor, model) = match s.split_once(':') {
        Some((v, m)) => (v.trim().to_ascii_lowercase(), m.trim()),
        None => (s.to_ascii_lowercase(), ""),
    };
    if vendor == "fake" {
        if !allow_fake {
            return Err(format!(
                "Live provider \"{s}\" is for tests only. Use gemini-live:<model> (Google key) or \
                 openai-realtime:<model> (OpenAI key), or leave the field empty."
            ));
        }
        return Ok(s.to_string());
    }
    if !APP_VENDORS.contains(&vendor.as_str()) {
        return Err(format!(
            "Live provider \"{s}\" is not offered in this app. Use gemini-live:<model> (GEMINI_API_KEY) or \
             openai-realtime:<model> (OPENAI_API_KEY), or leave the field empty for {DEFAULT_PROVIDER}."
        ));
    }
    if model.is_empty() {
        return Err(format!(
            "Live provider \"{s}\" needs a model, for example {DEFAULT_PROVIDER}."
        ));
    }
    Ok(s.to_string())
}

/// A spoken command that switches Live's "listening only" mode on or off.
/// The brain enforces the mode; the app mirrors it for the HUD from the
/// user's final transcript (`LiveTranscript`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListenOnlyCommand {
    On,
    Off,
}

/// Normalise a transcript the way the brain does for these commands: lower
/// case, punctuation becomes a space, whitespace collapsed and trimmed.
fn normalise_command(text: &str) -> String {
    let mut out = String::new();
    let mut space = false;
    for ch in text.to_lowercase().chars() {
        if ch.is_alphanumeric() {
            if space && !out.is_empty() {
                out.push(' ');
            }
            space = false;
            out.push(ch);
        } else {
            space = true;
        }
    }
    out
}

/// The "listening only" command in a whole utterance, case- and
/// punctuation-insensitive: the on phrases "listening only", "listen only",
/// "listening mode", "just listen"; the off phrases "stop listening only",
/// "listening off", "normal mode", "you can act again". Whole utterances
/// only, like the brain's stop words.
pub fn listen_only_command(text: &str) -> Option<ListenOnlyCommand> {
    match normalise_command(text).as_str() {
        "listening only" | "listen only" | "listening mode" | "just listen" => Some(ListenOnlyCommand::On),
        "stop listening only" | "listening off" | "normal mode" | "you can act again" => Some(ListenOnlyCommand::Off),
        _ => None,
    }
}

/// The key a Live spec needs: `GEMINI_API_KEY` for Gemini Live, `OPENAI_API_KEY`
/// for OpenAI Realtime, none for the offline fake.
pub fn key_name(spec: &str) -> Option<&'static str> {
    settings::key_name(spec)
}

/// Check Live before anything is sent. Returns the spec to send in
/// `live.start`, or why Live cannot start (the message the window shows).
/// `our_brain`: the app started the brain (it got the app's keys and
/// settings); `allow_fake`: the app runs with `--fake`; `key_saved` says
/// whether a key name is in Credential Manager.
pub fn preflight(
    setting: &str,
    stt: &str,
    our_brain: bool,
    allow_fake: bool,
    key_saved: impl Fn(&str) -> bool,
) -> Result<String, String> {
    let spec = spec(setting, allow_fake)?;
    if !our_brain {
        return Ok(spec);
    }
    if voice_stays_local(stt) {
        return Err(format!(
            "Live is off while Voice stays on this Mac: Speech-to-text is {} and Live streams your voice to \
             its model. Choose another Speech-to-text in Settings first.",
            stt.trim()
        ));
    }
    if let Some(name) = key_name(&spec)
        && !key_saved(name)
    {
        return Err(format!(
            "Live needs {name} for {spec}. Save it in Settings > API key, then start Live again."
        ));
    }
    Ok(spec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_means_the_default_and_only_offered_vendors_pass() {
        assert_eq!(spec("", false), Ok(DEFAULT_PROVIDER.into()));
        assert_eq!(spec("   ", false), Ok(DEFAULT_PROVIDER.into()));
        for ok in [
            "gemini-live:gemini-4-live",
            "gemini:gemini-3",
            "gemini-duplex:gemini-live-duplex-1",
            "openai-realtime:gpt-realtime-2.1",
            "realtime:gpt-realtime",
            "openai:gpt-realtime",
        ] {
            assert_eq!(spec(ok, false), Ok(ok.into()), "{ok}");
        }
        for bad in [
            "qwen:qwen3.8-omni-flash-realtime",
            "dashscope:x",
            "anthropic:claude",
            "gemini-live",
            "gemini-live:",
        ] {
            let err = spec(bad, false).unwrap_err();
            assert!(
                err.contains("not offered") || err.contains("needs a model"),
                "{bad}: {err}"
            );
        }
        // `fake:` is for --fake runs only.
        assert!(spec("fake:fixture", false).unwrap_err().contains("tests only"));
        assert_eq!(spec("fake:fixture", true), Ok("fake:fixture".into()));
    }

    #[test]
    fn preflight_names_the_missing_key_for_the_apps_brain_only() {
        let init = "gemini-live:gemini-live-1";
        let err = preflight("", "", true, false, |_| false).unwrap_err();
        assert!(err.contains("GEMINI_API_KEY") && err.contains(init), "{err}");
        assert!(err.contains("Settings"), "{err}");
        assert_eq!(
            preflight("", "", true, false, |k| k == "GEMINI_API_KEY"),
            Ok(init.into())
        );

        let oai = "openai-realtime:gpt-realtime-2.1";
        let err = preflight(oai, "openai:gpt-4o-mini-transcribe", true, false, |k| {
            k == "GEMINI_API_KEY"
        })
        .unwrap_err();
        assert!(
            err.contains("OPENAI_API_KEY") && !err.contains("GEMINI_API_KEY"),
            "{err}"
        );
        assert_eq!(
            preflight(oai, "", true, false, |k| k == "OPENAI_API_KEY"),
            Ok(oai.into())
        );

        // A vertex-style Gemini spec still needs the Gemini key.
        assert!(preflight("gemini-live:gemini-4-live", "", true, false, |_| false).is_err());
        // The offline fake needs no key in a --fake run.
        assert_eq!(
            preflight("fake:fixture", "", true, true, |_| false),
            Ok("fake:fixture".into())
        );

        // A brain the app did not start keeps its own keys and settings: the
        // spec is sent and the brain answers with live.state if it cannot.
        assert_eq!(preflight("", "", false, false, |_| false), Ok(init.into()));
        assert!(
            preflight("qwen:x", "", false, false, |_| false).is_err(),
            "still not offered by the app"
        );
    }

    #[test]
    fn listening_only_commands_match_case_and_punctuation_insensitively() {
        for on in [
            "listening only",
            "Listening only.",
            "  LISTEN ONLY! ",
            "listening mode",
            "Just listen.",
            "listening   only",
        ] {
            assert_eq!(listen_only_command(on), Some(ListenOnlyCommand::On), "{on:?}");
        }
        for off in [
            "stop listening only",
            "Stop listening only!",
            "listening off",
            "normal mode.",
            "You can act again.",
        ] {
            assert_eq!(listen_only_command(off), Some(ListenOnlyCommand::Off), "{off:?}");
        }
        for other in [
            "",
            "listen",
            "listening",
            "only listen",
            "listening only on youtube",
            "don't stop listening only",
            "normal mode off",
            "stop",
        ] {
            assert_eq!(listen_only_command(other), None, "{other:?}");
        }
    }

    #[test]
    fn live_is_refused_while_voice_stays_local() {
        for local in [
            "whisper-local",
            "parakeet:v3",
            "canary:180m-flash",
            "whisper:small",
            " Whisper-Local ",
        ] {
            assert!(voice_stays_local(local), "{local}");
            let err = preflight("fake:fixture", local, true, true, |_| true).unwrap_err();
            assert!(err.contains("Voice stays on this Mac"), "{local}: {err}");
        }
        for cloud in [
            "",
            "off",
            "openai:gpt-4o-mini-transcribe",
            "groq:whisper-large-v3",
            "gemini:gemini-3",
        ] {
            assert!(!voice_stays_local(cloud), "{cloud}");
            assert!(
                preflight("fake:fixture", cloud, true, true, |_| true).is_ok(),
                "{cloud}"
            );
        }
        // An external brain decides for itself.
        assert_eq!(
            preflight("", "whisper-local", false, false, |_| false),
            Ok(DEFAULT_PROVIDER.into())
        );
    }
}
