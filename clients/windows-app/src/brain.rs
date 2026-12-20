//! The brain the app talks to: one it starts itself (the MSI's bundled
//! Python, or the Python named in Settings) with a fresh owner token, or one
//! that already listens (used unverified, as the CLI does).
//!
//! The command is the CLI's (`freefall_windows::brain::command`: `-I`,
//! `--only-named-hosted`, FREEFALL_EXIT_WITH_APP, FREEFALL_OWNER_TOKEN). The
//! app adds its settings and the keys from Credential Manager to that
//! process's environment only; its own environment and its files never hold
//! them.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use freefall_client_core::owner::{self, Place};
use freefall_windows::brain::{self as cli_brain, StartedBrain};

use crate::settings::Secret;
use crate::status;

/// A brain the app can run tasks against.
pub struct Brain {
    /// Set when the app started it; dropping it stops the brain.
    pub started: Option<StartedBrain>,
    pub url: String,
    /// The token the brain proves (None: a brain the app did not start).
    pub owner_token: Option<String>,
    /// What to tell the user about how this brain was found or started.
    pub notes: Vec<String>,
}

impl Brain {
    pub fn status(&self) -> status::Brain {
        status::Brain::Ready {
            url: self.url.clone(),
            ours: self.owner_token.is_some(),
        }
    }

    /// The brain's own notes (missing keys, the checker it fell back to).
    pub fn brain_notes(&self) -> Vec<String> {
        self.started.as_ref().map(StartedBrain::notes).unwrap_or_default()
    }

    /// Why the brain the app started has exited, once it has.
    pub fn exited(&mut self) -> Option<String> {
        self.started.as_mut()?.exited()
    }
}

/// The Python that runs the brain: Settings' path when given and present,
/// else the MSI's bundled one next to the app.
pub fn python(setting: &str, exe: &Path) -> Result<Option<PathBuf>, String> {
    let setting = setting.trim();
    if !setting.is_empty() {
        let p = PathBuf::from(setting);
        return if p.is_file() {
            Ok(Some(p))
        } else {
            Err(format!("the brain Python in Settings does not exist: {}", p.display()))
        };
    }
    Ok(cli_brain::bundled_python(exe))
}

/// What to do for `url`, decided before anything starts.
#[derive(Debug, PartialEq, Eq)]
pub enum Plan {
    /// A launcher (the Start menu entry) started a brain here with a token.
    Launcher,
    /// Something listens and the app has no brain to start: use it, unverified.
    Attach,
    /// Nothing listens and there is no brain to start.
    Missing,
    /// Start the brain with `python`.
    Start(PathBuf),
}

pub fn plan(launcher_token: bool, listening: bool, python: Option<PathBuf>) -> Plan {
    match (launcher_token && listening, python, listening) {
        (true, _, _) => Plan::Launcher,
        (false, Some(p), _) => Plan::Start(p),
        (false, None, true) => Plan::Attach,
        (false, None, false) => Plan::Missing,
    }
}

/// Start or attach. Blocks while a started brain comes up (up to a minute);
/// call it off the window's thread.
pub fn start_or_attach(url: &str, python_setting: &str, env: &[(String, Secret)]) -> Result<Brain, String> {
    let exe = std::env::current_exe().unwrap_or_default();
    let addr = freefall_client_core::transport::loopback_addr(url)?;
    let launcher = owner::from_env(url);
    let listening = cli_brain::listening(addr);
    let found = |token: Option<String>, note: String| Brain {
        started: None,
        url: url.to_string(),
        owner_token: token,
        notes: vec![note],
    };
    match plan(launcher.is_some(), listening, python(python_setting, &exe)?) {
        Plan::Launcher => Ok(found(
            launcher,
            format!("using the brain the launcher started at {url}"),
        )),
        Plan::Attach => Ok(found(
            None,
            format!("{}: a brain at {url} Freefall did not start", runner_not_verified()),
        )),
        Plan::Missing => Err(format!("nothing listens at {url}. {}", cli_brain::START_HINT)),
        Plan::Start(python) => match owner::place(addr, &|a| owner::listener(a, Duration::from_secs(1)))? {
            Place::Use(_) => Ok(found(
                None,
                format!("{}: a brain already listens at {url}", runner_not_verified()),
            )),
            Place::Start { addr, moved } => {
                let token = owner::random_hex()?;
                let mut cmd = command(&python, addr, &token, env);
                no_console(&mut cmd);
                let started = StartedBrain::start(cmd, addr, cli_brain::START_WAIT)?;
                let mut notes: Vec<String> = moved.into_iter().collect();
                notes.push(format!("started the brain on {addr}; it stops when Freefall quits"));
                Ok(Brain {
                    started: Some(started),
                    url: owner::url(addr),
                    owner_token: Some(token),
                    notes,
                })
            }
        },
    }
}

fn runner_not_verified() -> &'static str {
    freefall_client_core::runner::NOT_VERIFIED
}

/// The CLI's brain command with the app's environment added.
pub fn command(python: &Path, addr: std::net::SocketAddr, token: &str, env: &[(String, Secret)]) -> Command {
    let mut cmd = cli_brain::command(python, addr, token);
    for (name, value) in env {
        cmd.env(name, value.expose());
    }
    cmd
}

/// A console Python started from a windowed app would open a console window.
/// The speech-model commands ([`crate::stt`]) run the same Python and use this
/// too.
#[cfg(windows)]
pub(crate) fn no_console(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
pub(crate) fn no_console(_: &mut Command) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_plan_prefers_the_launcher_then_our_own_brain() {
        let py = || Some(PathBuf::from("python.exe"));
        assert_eq!(plan(true, true, py()), Plan::Launcher);
        assert_eq!(plan(true, false, py()), Plan::Start(PathBuf::from("python.exe")));
        assert_eq!(plan(false, true, py()), Plan::Start(PathBuf::from("python.exe")));
        assert_eq!(plan(false, true, None), Plan::Attach);
        assert_eq!(plan(false, false, None), Plan::Missing);
    }

    #[test]
    fn the_command_is_the_clis_with_keys_in_its_environment_only() {
        let addr: std::net::SocketAddr = "127.0.0.1:8799".parse().unwrap();
        let env = [
            (
                "FREEFALL_PROVIDER".to_string(),
                Secret::new("anthropic:claude-sonnet-5"),
            ),
            ("ANTHROPIC_API_KEY".to_string(), Secret::new("sk-ant-xyz")),
        ];
        let cmd = command(Path::new("python.exe"), addr, &"a".repeat(64), &env);
        let args: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(args.contains(&"--only-named-hosted".to_string()), "{args:?}");
        let envs: Vec<_> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect();
        for name in [
            "FREEFALL_OWNER_TOKEN",
            "FREEFALL_EXIT_WITH_APP",
            "FREEFALL_PROVIDER",
            "ANTHROPIC_API_KEY",
        ] {
            assert!(envs.iter().any(|(k, _)| k == name), "{name}");
        }
        assert!(std::env::var_os("ANTHROPIC_API_KEY").is_none_or(|v| v != "sk-ant-xyz"));
    }

    #[test]
    fn a_missing_python_setting_says_so_and_none_means_bundled() {
        let exe = Path::new("freefall-windows-app.exe");
        assert_eq!(python("", exe), Ok(None), "no bundled brain outside an install");
        let err = python(r"C:\no\such\python.exe", exe).unwrap_err();
        assert!(err.contains("does not exist"), "{err}");
    }

    #[test]
    fn nothing_listening_and_nothing_to_start_says_how_to_start_one() {
        // Port 1: nothing listens there.
        let err = start_or_attach("ws://127.0.0.1:1/v1/session", "", &[]).err().unwrap();
        assert!(
            err.contains("nothing listens") && err.contains("freefall-brain.cmd"),
            "{err}"
        );
        assert!(start_or_attach("ws://example.com:8765/v1/session", "", &[]).is_err());
    }
}
