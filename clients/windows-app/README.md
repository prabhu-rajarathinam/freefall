# Freefall desktop app for Windows (`freefall-windows-app`)

A real Windows app surface for Freefall: a notification-area (tray) icon, a
small task window, a settings window and a hold-to-talk hotkey. Tasks run
through the same client stack as the `freefall-windows` command line (the
shared runner, the consent gate, the session and the Windows capture,
UI Automation and input backends), so the safety rules are the same.

It is plain Win32 through the pinned `windows` crate the Windows client
already uses: no GUI framework, no new crate in `Cargo.lock`, no telemetry.
Release builds have no console window (`windows_subsystem = "windows"`).

## Build and run

```powershell
cargo build --locked --manifest-path clients/Cargo.toml -p freefall-windows-app
.\clients\target\debug\freefall-windows-app.exe          # tray icon and the window
.\clients\target\debug\freefall-windows-app.exe --tray   # tray icon only (launch at login uses this)
.\clients\target\debug\freefall-windows-app.exe --fake   # fake backends: no screen captured, no input touched (push to talk still records the microphone)
cargo test --locked --manifest-path clients/Cargo.toml -p freefall-windows-app
```

The decision code (modes, the Drive rule, hotkey parsing, settings and key
redaction, status text, push-to-talk states, the local speech-model catalog
and operations of `src/stt.rs`, the ICO parsing of `src/icon.rs`, the brain
plan, the task session, and the Guide ink model of `src/overlay.rs`) is
OS-neutral and tested on any OS; the Win32 windows (`src/ui.rs` and the overlay window in
`src/overlay.rs`) compile on Windows only. On other OSes the binary says it is
a Windows app. A second start shows the running app's window instead of
starting another.

## What it does

- **Tray icon** with a menu: Show Freefall, the mode (Dry-run, Background,
  Guide, Drive), Live (a toggle), Stop, Settings, Run setup again..., Quit.
  Left click shows or hides the window.
  The tooltip carries the status. Quit always asks; a running task is stopped
  first, and the brain the app started stops with it. The tray, taskbar,
  window and dialog icons are Freefall's own (see App icon below).
- **Task window** (bottom right, above the tray): status (disconnected,
  starting, ready, running), what a run shares and with whom (full screen or
  only the Private app's windows, the brain's address, the hosted services
  you accepted), the mode list, a task field with Send (Enter sends), Stop,
  the push-to-talk button, the last reply or error, and the run's log
  (consent, results, `say:` replies, brain notes and errors). Closing the
  window hides it.
- **Status HUD** (see **Status HUD** below): a small floating, draggable pill at the
  bottom-centre of the primary monitor showing Listening…, Proceeding…,
  Speaking… or Listening only while the task window is open.
- **Stop** (window or tray) is Esc twice: the session stops everything and
  lets go of anything it holds. Esc twice itself works as in the CLI (the
  low-level hooks start once you accepted the consent dialogs).
- **Brain lifecycle.** At start the app looks for a brain at the address in
  Settings (default `ws://127.0.0.1:8765/v1/session`):
  - a brain the Start menu launcher started (`FREEFALL_OWNER_TOKEN` and
    `FREEFALL_OWNER_BRAIN` in the environment) is used and must prove its token;
  - otherwise, when the MSI's bundled Python is next to the app
    (`<install>\brain\python\python.exe`) or Settings names a Python with the
    brain installed, the app starts it with the CLI's command
    (`-I -B -m freefall.cli serve --only-named-hosted`,
    `FREEFALL_EXIT_WITH_APP=1`, a fresh `FREEFALL_OWNER_TOKEN`), on the next
    free port if another program holds this one, without a console window.
    Every session then checks the owner proof;
  - otherwise a brain that already listens is used unverified, as the CLI
    does (the log says so);
  - otherwise the status says how to start one (`freefall-brain.cmd`).
  The brain's `note:` lines and its exit (with its output) show in the log.
  Saving a key or changing the planner, speech-to-text, address or Python in
  Settings restarts the brain the app started.

## One-time Setup

The first launch after an install, and the first launch after an app version
update, opens a modal **Freefall setup (one time)** dialog (on the UI thread,
after the main window shows; `--tray` starts show it too). Later launches
with the same version skip it. Nothing in the MSI changes: the app compares
its own version (`CARGO_PKG_VERSION`) with the saved `setup_version`, and
runs Setup when `setup_done` is false or `setup_version` is a different
version. An older settings file without the new fields loads as "never set
up", so it shows once after the update.

- **What it shows.** A short explanation, the current planner and
  speech-to-text (read-only; empty means the brain's own setting), and a
  pointer to Settings... for API keys (typed keys are never shown here).
- **Allow Drive mode** (off by default). Ticking it requires typing `drive`
  once in its box (the core gate's rule: trimmed, any letter case, exactly
  the word), then **Finish setup** saves `allow_drive = true`. Wrong or empty
  text shows a message and saves nothing; leave it unticked to keep today's
  typed `drive` prompt before every Drive task and Live start. It is never
  enabled from voice, is not a secret and is kept in `windows-app.json` (not
  Credential Manager). If it was already allowed from an earlier Setup, a
  reopened Setup needs no retyping; unticking turns it off again.
- **Ask before risky actions** (on by default), mapped to `confirmations`.
  On: the brain asks before sends, deletes, payments, credentials and
  unknown key presses, and quitting or closing always asks. Off: the brain
  the app started is told `confirmations: false`, so those run without
  asking; quitting an app or closing a window or tab and hard deny rules
  still ask (see Consent and the Drive rule below).
- **Buttons.** **Finish setup** validates, saves `setup_done = true` and
  `setup_version` = this app version, restarts the brain the app started if
  what it is given changed (or it is not running), and refreshes the window,
  status line, tray tooltip and an open Settings window. **Later** or the
  close button (X) saves nothing and does not mark Setup done, so it appears
  again on the next start. **Settings...** opens the Settings window.
- **Run setup again...** reopens the same dialog from the tray menu or the
  Settings window; finishing it marks Setup done for this version again.
  Allow Drive mode and Ask before risky actions can also be changed in
  Settings directly (turning Allow Drive on there needs the same typed
  `drive` once).

## Remembered Drive consent

- **`allow_drive` off (the default): unchanged.** Every Drive task and every
  Drive Live start asks you to type `drive` in its dialog before anything
  connects; only that typed word allows it, for that run only; after a Drive
  run the mode falls back to Dry-run.
- **`allow_drive` on (typed once in Setup or Settings):** Drive tasks and
  Drive Live sessions do not show the typed `drive` dialog any more. The
  app's question/answer layer answers the runner's Drive question with the
  word `drive` itself, so the core gate (`Gate::allow_drive`) still receives
  and checks it; the core gate and its tests are unchanged, and the headless
  `freefall-windows` CLI still asks on every run. The recipients dialog is
  still asked as before. After a Drive task or Drive Live the mode stays
  Drive (the remembered opt-in is the consent; switch modes anytime), and
  Drive is still never saved as the starting mode. While Drive is selected
  the status line and tray tooltip add
  **Drive (allowed - you typed drive once in Setup)**, the tray menu entry
  says **Drive (allowed - typed once in Setup)**, and the mode list hint says
  the same. Turning Allow Drive off (Settings or Run setup again) brings back
  the per-task typed prompt at once. Voice still never enables Drive or
  answers a dialog. On the brain side nothing changes: the brain the app
  started accepts `drive_consent: true` as before, and a brain started by
  hand still needs `drive_allowed = true` in its config.

## Consent and the Drive rule

The consent steps are the CLI's own (`consent::Gate`), shown as dialogs:

- **Recipients, before the first frame.** The dialog names who receives the
  screen, the typed text and the app's text (for example Anthropic, or a
  hosted safety check). Yes / No, No is the default button. The yes is kept
  per set of recipients in `~/.freefall/client-consent.json`, as for the CLI;
  a new recipient asks again.
- **Drive, on every Drive task (unless Allow Drive was remembered in
  Setup).** With `allow_drive` off (the default), selecting Drive in the
  menu only arms the question. When the task starts, before anything
  connects, a dialog with an empty text field asks you to type `drive`. Only
  the typed word allows it, for that task only: Cancel, closing the dialog,
  `yes` or anything else refuses and nothing reaches the brain. The answer is
  never kept, never inferred from the selection, and never taken from speech:
  a transcript only ever becomes task text, and voice can never select Drive.
  After a Drive task the mode falls back to Dry-run, and Drive is never saved
  as the starting mode. With `allow_drive` on (you typed `drive` once in
  Setup), the dialog is skipped and Drive stays selected after the run: see
  **Remembered Drive consent** above.
- **Brain confirmations** (send, delete, pay, credentials, quit and close)
  show a real dialog with the brain's summary, **Yes** and **No** buttons
  (No is the default button) and the brain's countdown (`countdown_s`, 60 s
  from the brain). Only Yes approves: No, Esc, closing the dialog, Stop in the
  window or tray, or no answer before the countdown runs out all answer no.
  Yes cannot be approved by a quick stray keypress: it is disabled for the
  first 0.5 s after the dialog appears and again near the deadline, and the
  dialog's countdown runs from when the task began waiting (the worker shares
  its deadline with the dialog), so Yes is never offered after the worker has
  answered no. The task waits while the dialog is open and the app keeps
  running, so Stop and Quit stay reachable. Without a dialog window (or if the
  task ends first) the answer is no at once. With **Safety confirmations** off
  in Settings, the app sends `confirmations: false` in `session.create` only
  to the brain it started (the one that proved the owner token): the brain
  then skips the other confirmations, while quitting an app or closing a
  window or tab still asks through the same dialog. A brain the app did not
  start keeps its own setting (confirmations stay on). While the setting is
  off, the status line, the tray tooltip and the Settings window persistently
  say **Safety confirmations are OFF**; the saved setting is kept as you set
  it and never flipped back silently. The dialog's logic is `src/confirm.rs`;
  the window is in `src/ui.rs`.
- Background mode acts on one app, so it needs Private mode (Settings).

## Keys and settings

- Settings live in `%APPDATA%\Freefall\windows-app.json`: the planner
  (`provider:model`, given to the brain as `FREEFALL_PROVIDER`),
  speech-to-text (`FREEFALL_STT`; typed, or set by **Use** in the local
  speech models panel on the right of Settings), the Live provider
  (`FREEFALL_LIVE_PROVIDER`, empty for `gemini-live:gemini-live-1`; see
  **Live mode**), safety confirmations (on by default; off
  tells the brain this app started `confirmations: false`, and quit and close
  shortcuts still ask), Allow Drive mode (`allow_drive`, off by default;
  turning it on in Settings needs the typed word `drive` once, turning it off
  returns to the per-task prompt), the one-time Setup state (`setup_done`,
  `setup_version`; missing in older files means Setup runs once), launch at
  login, spoken replies (off by default),
  privacy (full screen or Private with the app's name), the hotkey, the brain
  address and an optional brain Python.
  Empty planner or speech-to-text leaves the brain's own config in charge.
  The file never holds a key.
- **API keys** are typed into a password field and kept in **Windows
  Credential Manager** as generic credentials named `Freefall/<KEY_NAME>`
  (for example `Freefall/ANTHROPIC_API_KEY`), for this user on this computer.
  Only the known key names are accepted. The field is cleared after Save and
  when Settings closes. Settings shows which key names are saved, never any
  part of a key.
- A key reaches the brain only as an environment variable of the brain
  process the app starts. It is never put in the app's own environment, a
  file or a log line (the app's secret type prints `<redacted>`). Child
  processes the brain runs inherit its environment, so they inherit those
  keys too. A brain the app did not start does not get the app's keys.
- **Launch at login** writes one value, `Freefall`, under
  `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`:
  `"<path>\freefall-windows-app.exe" --tray`. Turning it off deletes it.
  The MSI's uninstall removes the uninstalling user's value too: on a real
  uninstall (not the old product's removal during an upgrade) a deferred
  action impersonating that user runs `reg.exe delete ... /v Freefall /f` on
  the `Run` key, deleting just that value and never the shared key. The app's
  saved setting is not touched. The per-machine MSI cannot reach other users'
  hives: anyone else who enabled launch at login on the same computer must
  turn it off in the app or delete their own `HKCU` value.

## Push to talk

Hold the window's button, or the global hotkey (default **Ctrl+Space**,
`RegisterHotKey`; any Ctrl/Alt/Shift/Win combination with one key in
Settings). Pressing with no task running starts a spoken task through the
same runner as a typed task (`--voice` instead of `--text`), on the worker
thread and in the selected mode:

- The button reads **Starting... release to send** while the runner shows
  its consent dialogs (recipients on first run, and the typed Drive word in
  Drive mode unless Allow Drive was remembered from Setup), connects and
  sends the first frame. Voice never answers a consent dialog (the
  remembered `allow_drive` setting is the only thing that answers the Drive
  question without the dialog) and never selects Drive.
- When the runner opens the microphone and reports `Listening: speak now,
  press Enter to stop...`, the button reads **Listening... release to send**.
  It never says Listening before the microphone really opened.
- Releasing the button or hotkey (or Stop, in the window or the tray) ends
  the recording: the rest of the audio and `input.audio.end` go to the
  brain, and the button reads **Transcribing...** until the brain reports
  the transcript (`heard: <transcript>`) as **Heard: ...**, then the task
  runs. A successful task returns the button to Idle; a microphone error, a
  brain refusal (no speech, nothing recorded) or any other failure shows
  **Push to talk: <reason>** until the next press or Stop.
- A release that comes before Listening (a consent dialog was still open) is
  remembered: the recording stops as soon as the runner reaches it, so
  nothing is heard and the button shows the runner's error. Stop signals the
  same wait, so the worker is never left waiting for a release.
- Pressing while a task is running starts nothing and says so in the reply
  area. A transcript only ever becomes the task's text; it never answers a
  consent question and never selects a mode.
- A hold is capped at 120 s, the most the brain transcribes from one spoken
  request: at the cap the app stops the microphone, sends the audio so far
  with `input.audio.end` (never past the brain's limit, which would make the
  brain drop the whole recording) and logs that the limit was reached.

Speech-to-text must be named for the brain the app starts: the app runs the
bundled brain with `serve --only-named-hosted`, so hosted speech-to-text is
off until you set **Speech-to-text** in Settings (`FREEFALL_STT`, for
example `openai:gpt-4o-mini-transcribe` with its key saved, or a local model
such as `parakeet:v3` from the speech panel below) or `stt` in the
brain's config; otherwise the brain refuses the audio and the button shows
its error. The microphone is opened only after the recipients accepted and
closes on release (WASAPI shared mode, default recording device). If
Windows blocks it, turn on "Let desktop apps access your microphone" in
Settings > Privacy & security > Microphone.

## Local speech models

The right column of the Settings window is the speech panel, the Windows
equivalent of the macOS app's Settings > Voice model picker:

- It shows the current **Speech-to-text now** value (the `stt` setting, given
  to the brain the app starts as `FREEFALL_STT`; "the brain's own setting"
  when empty) and a line about the on-device runtime, which either says
  on-device speech is available or repeats the brain's own reason why it
  cannot run here.
- It lists the brain's four on-device models in the brain's order:
  `parakeet:v3` (670 MB, recommended, 25 European languages),
  `canary:180m-flash` (580 MB, English/French/German/Spanish), `whisper:small`
  (250 MB, 99 languages, weaker on short utterances) and `whisper:turbo`
  (1.1 GB, 99 languages, largest and slowest), each marked **installed** or
  **not installed**, with **Install**, **Remove** and **Use** buttons.
- **The brain does the work.** The app never downloads or hashes anything
  itself: it runs the brain's own CLI, `python -I -B -m freefall.cli
  speech-model status | install <spec> | remove <spec>` (`freefall speech-model
  ...` from the command line), with the same Python it starts the brain with:
  the brain Python named in Settings when it exists, else the bundled
  `brain\python\python.exe` next to the app's `bin\` folder. The arguments
  are fixed words plus a catalog spec from `src/stt.rs`, passed as an argv
  list, never through a shell, so nothing typed by the user can reach them.
- **Install / Remove / Use.** Install downloads the model through the brain
  (progress shows as a percent in the status line and button and is written
  to the window log only as a start line and a result line), Remove deletes
  its files, and each refreshes the installed status afterwards. Use writes
  the model's spec (`parakeet:v3`) to the `stt` setting, saves the settings
  file, fills the Speech-to-text field, and restarts the brain the app
  started so it receives `FREEFALL_STT` (Use does not need a command and is
  offered only when the model is ready and not already the setting).
- **No blocking, one at a time.** Commands run on a worker thread with
  `CREATE_NO_WINDOW` (no console flashes), stdin closed, on the same Python
  resolution as the brain. One command runs at a time: while it runs every
  model button is off and the running model's button says `Installing...` or
  `Removing...`; the check when Settings opens is also a command. Results
  are reported to the window thread through a channel and `WM_STT`, logged
  as `speech-model: ...` lines in the task window's log, and the cached
  status is refreshed after every install and remove. The check also runs
  when Settings opens, so models installed or removed from a terminal show
  up.
- **Errors are the brain's own words.** If the brain Python is missing, the
  status line says so. If Python cannot import the brain, the last line of
  its stderr (for example `ModuleNotFoundError: No module named 'freefall'`)
  is shown. If the runtime is missing (`needs-runtime`: the `local-stt`
  extra is not installed) or the Python is not 3.12/3.13 (`unavailable`),
  the status line shows the brain's explanation and Install shows the same
  reason as the CLI's `error ...` line. Messages are shortened to one line
  of at most 240 characters (the brain's runtime messages fit whole).

What is installed is decided by `speech-model status` (`<spec> ready` or
`missing`), so when the runtime is missing the CLI reports no model as ready
and the panel marks all four **not installed**, even if files are on disk;
Remove is then off. Model files live where the brain keeps them
(`%USERPROFILE%\.freefall\models`, or `FREEFALL_MODELS_DIR`); removing a
model the running brain has loaded can fail with the brain's "Cannot remove
the speech model" error, shown plainly.

**Limit today:** the Windows MSI's bundled Python uses
`scripts\brain-lock-windows.txt`, which does not include the `local-stt`
extra yet, so with the bundled brain the panel's status line shows the
brain's `needs-runtime` message and Install fails with that same message
(nothing is downloaded). Point **Brain Python** in Settings at a Python
3.12/3.13 with the brain and `.[local-stt]` installed to install, remove and
use models from the app; the same panel then drives that Python. The pure
logic (catalog, setting mapping, status/install/remove parsing, error
shortening, the operation state machine and button states) is in
`src/stt.rs` and tested on any OS; the Win32 glue is in `src/ui.rs`.

## Spoken replies

Off by default. Replies stream: the runner hands each `say:` line to the app
the moment the brain sends it, so the reply area shows it while the task is
still running and each reply is printed once, in arrival order (results and
log lines follow). With **Speak replies** ticked in Settings, every `say:`
reply from the brain is read aloud as it arrives by the Windows built-in
voices (`System.Speech` over SAPI, no key and no network) through a hidden
PowerShell child: no console window appears, and the reply's text goes to
the child in an environment variable, never on a command line. A new reply
stops the one still being spoken and speaks itself. Stop (window or tray)
and holding the push-to-talk button or hotkey silence it at once. Only
`say:` replies are spoken: consent dialogs never are, and text that looks
like a key or a secret is refused rather than read. If the voice is missing
or fails, the log says why once and the app keeps running. The module is
`src/speech.rs`; the Windows voice needs a desktop session with an audio
output device.

## Status HUD

A small always-on-top, floating, draggable, never-focus-stealing pill near
the bottom-centre of the primary monitor (above the taskbar), shown while
Freefall is active. Drag it anywhere with the mouse; it does not take focus,
and once moved it stays where you put it (clamped to the work area) for the
rest of the run. Pushing **Start Live** minimizes the task window to the
taskbar; the HUD stays on screen, and the tray's **Show Freefall** or the
taskbar brings the window back. `src/hud.rs`; the state machine (`HudModel`,
`HudState`) is pure and unit-tested on any OS, the window is Win32 and GDI+
only (no new crate).

- **States** and their priority, highest first:
  - **Speaking…** (violet pulse and rings): a Windows `say:` reply is queued
    or being read aloud by the built-in voice (tracked by `Speaker::active`),
    or the Live agent's voice is playing (the WASAPI Live speaker's
    queued/playing non-silent `VoiceOut` flag, plus the 100 ms device buffer)
    or the brain reports `live.activity` active for the agent.
  - **Proceeding…** (amber bouncing dots): a typed or spoken task is running,
    or Live is connecting.
  - **Listening only** (green, slower bars): Live is in its "listening only"
    mode (see **Live mode**), shown while Live is on.
  - **Listening…** (blue bars): push to talk is recording (after the runner's
    `Listening:` line), or Live is on with its microphone active and unmuted.
  - **Hidden** (no window, timer stopped): nothing active, Live muted, the
    task window is closed/hidden to the tray, Stop was pressed, the mode
    changed away from Live, or the app quits.
- **Animation:** a `WM_TIMER` on the HUD's own window (40 ms, 25 frames a second, dispatched by
  the app's message loop) advances bars, dots or rings only while the HUD is
  visible; hiding stops the timer, dropping destroys the window and releases
  its timer, DIB, DC and GDI+ token. The app's 100 ms HUD poll timer runs only
  while Live is on or a spoken reply is active, to notice a speaker finishing
  on its own; it stops when neither needs it.
- **Floating and movable, never in the way:** the window has `WS_EX_LAYERED |
  WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST`, is shown with
  `SW_SHOWNOACTIVATE`, answers `WM_NCHITTEST` with `HTCAPTION` (drag the pill
  to move it; `WM_EXITSIZEMOVE` remembers where it was dropped) and
  `WM_MOUSEACTIVATE` with `MA_NOACTIVATE`, and has no taskbar entry. Only the
  small pill itself receives the mouse; it never takes focus or activates. It
  paints a rounded translucent dark pill with premultiplied ARGB in a DIB
  section and presents it with `UpdateLayeredWindow` (the overlay's
  technique), scaled by the system DPI.
- **Wiring:** `ui.rs` updates it from real transitions: PTT press/listening
  line/release/transcribing/heard, task start/finish, Live state
  on/off/connecting/mute, `live.activity`, the Live speaker flag, Live voice
  playback and `say:` speech start/stop, the user's final transcript for
  "listening only", Stop, mode change, window close/hide and quit. If
  `Hud::new()` fails the reason is logged once (`hud: ...`) and the app runs
  without the HUD.
- **Limits:** the brain reports no event for a Live tool call in progress, so
  while Live is on and the agent is not speaking the HUD shows **Listening…**
  (Proceeding… in Live covers connecting and typed/spoken tasks); agent
  activity events map to **Speaking…** as the window's `Agent speaking...`
  line does. Only a short ignored real-window smoke test
  (`cargo test -p freefall-windows-app hud -- --ignored`) checks styles, the
  draggable hit test and size, visibility and clean hiding; the animation and
  drag on a real desktop are not verified automatically in CI.

## Live mode

**Live** (off by default) is an always-on realtime session with one Live
model: it hears you continuously and sees the screen while Live is on, and
acts through the brain's same safety gate and mode (README: Live mode). Turn
it on and off with **Start Live** in the window, the **Live** item in the tray
menu, or the tray's **Stop**. While Live runs, the status line shows the
mode it is acting in and the Live line reads **Connecting...**, **Live:
&lt;model&gt; · &lt;fps&gt; fps**, **Muted: ...** or **Stopped** (the reason,
such as a missing key, is shown under it);
below it are **Listening...** / **Agent speaking...** and the latest
`You: ...` and `Agent: ...` lines from `live.transcript`. **Mute mic** pauses
microphone audio while the session stays on (the agent's voice keeps
playing); unmuting resumes it on the same audio sequence.

- **Listening only.** Say **"listening only"** (also **"listen only"**,
  **"listening mode"**, **"just listen"**; whole utterance, case and
  punctuation ignored). The brain keeps the Live session and the user's
  transcripts flowing but stops acting: the model's voice and reply
  transcripts are suppressed, every tool call (including late full-duplex
  ones) is refused with `refused: listening only; nothing runs until the user
  says stop listening only`, pending tool calls and a delegated/running task
  are cancelled, client audio is flushed (`live.activity` interrupted), and a
  one-line agent transcript **"Listening only."** acknowledges it once. Say
  **"stop listening only"** (also **"listening off"**, **"normal mode"**,
  **"you can act again"**) to resume normal replies, voice and tools
  (**"Acting again."**). Any other sentence, including an off phrase before
  the mode is on, does nothing. The HUD shows **Listening only** (green) while
  the mode is on; the app mirrors it from the user's final transcript and the
  brain enforces it. The phrases are matched identically in
  `src/freefall/audio/utterance.py` and `clients/windows-app/src/live.rs`.
- **Microphone only (no speaker capture, no echo cancellation).** Freefall
  records the default **microphone** only: WASAPI shared-mode capture on the
  default capture endpoint (`eCapture, eConsole`), never a render endpoint and
  never WASAPI loopback / Stereo Mix, so speaker or system output is not
  recorded directly. Sound playing through speakers (a video, for example)
  can still reach the microphone acoustically: there is no acoustic echo
  cancellation, so Live may hear it through the mic. Use headphones when that
  matters, or say **"listening only"**: Live then only listens and transcribes
  and does not act.

- **Provider and key.** Settings > **Live provider (optional)** takes
  `gemini-live:<model>` (for example `gemini-live:gemini-4-live`),
  `gemini-duplex:<model>` or `openai-realtime:<model>`; empty means
  `gemini-live:gemini-live-1`. The app offers only Gemini Live and OpenAI
  Realtime vendors (the experimental Qwen stub and the offline `fake:` model
  are not offered; `fake:` is accepted only in `--fake` runs). The value goes
  to the brain the app starts as `FREEFALL_LIVE_PROVIDER` and in `live.start`.
  Gemini Live needs `GEMINI_API_KEY`, OpenAI Realtime needs
  `OPENAI_API_KEY`: the same keys the app already keeps in Windows Credential
  Manager and hands only to the brain it starts. Before anything opens, the
  app checks the provider, the key and Speech-to-text; a missing key fails
  clearly ("Live needs GEMINI_API_KEY for ... Save it in Settings > API key")
  and Live stays off. With **Speak replies** off (the default) `live.start`
  sends `speak: false`: transcripts and actions still arrive, the model's
  voice is not played. Live is refused while Speech-to-text keeps the voice on
  this computer (`whisper-local`, or the local `parakeet`/`canary`/`whisper:`
  models): Live streams the microphone to its model. A brain the app did not
  start keeps its own keys and config: the app sends the provider and shows
  the brain's `live.state` error (for example its egress refusal) if it says
  no.
- **Consent.** Live starts through the same worker, consent gate and session
  as any task: the recipients dialog now includes the Live model's company
  (Google or OpenAI) before the first Live frame or microphone audio. In
  Drive, a Live start needs the typed word `drive` in its dialog every time
  unless Allow Drive was remembered from Setup (`allow_drive = true`); then
  the app answers it as for a Drive task and Drive stays selected after Live
  ends. Live never selects Drive or answers a consent question itself.
  Background still needs Private mode. While Live runs, Send and push-to-talk refuse ("A task
  is running. Stop it first."); `say:` replies are not also read by the
  Windows built-in voice while Live is on.
- **What goes over the wire.** On the open session the app sends
  `live.start {provider, speak}`. On `live.state on` it streams the
  microphone continuously as `AudioIn` binary frames (PCM16, 24 kHz, mono,
  30 ms chunks: the same WASAPI capture and `voice` pipeline as push to talk,
  one audio sequence), sends a screen frame at the brain's requested rate
  (`fps` in `live.state`, clamped to 0.1-10; 1 when absent) while Live is
  on, and plays incoming `VoiceOut` frames (PCM16, 24 kHz, mono) through
  WASAPI shared-mode playback to the default render device
  (`src/win/audio_out.rs` on the Windows crate side; resampled to the device
  mix format by `freefall_client_core::playback`, bounded queue, silence on
  underrun). `live.activity` with `interrupted` (barge-in) flushes the queued
  voice at once; `live.state off` drops the speaker. Commands, confirmations
  and accessibility queries from the Live model go through the same session
  as planner tasks. `live.transcript` and `live.activity` update the window;
  final transcripts and `live: on/off` lines go to the log.
- **Stopping.** The Live toggle, **Stop** (window or tray), **Esc twice**
  (the same low-level hook monitor as tasks; the brain also ends Live on the
  escape NACK), a mode change, closing the task window and Quit all end Live
  immediately: the microphone closes, the speaker is flushed and dropped
  (its device is stopped and the thread joined), `live.stop` goes out (unless
  Esc twice already ended it) and the brain's `live.state off` is read before
  the run finishes. A `live.state off` with an error (missing key, provider
  down) ends Live with that message in the window. If the microphone or
  speaker cannot open, Live says why; a speaker that fails to open turns
  Live voice off and Live carries on with transcripts.
- **Command line.** `freefall-windows --live [--live-provider SPEC] [--speak]`
  runs the same Live session headless: as the README says, it sends no
  microphone audio (no speaker either), so Live sees the screen but does not
  hear or speak; `--fake --live --live-provider fake:fixture` works against a
  brain with the offline fake Live model. `freefall-linux --live` is headless
  in the same way.
- **Limits.** Real-model Live (Gemini Live, OpenAI Realtime) has not been
  smoke-tested from this app here; the shared session, streaming, stopping
  and voice path are covered by unit and stub-brain tests. The WASAPI speaker
  (`freefall-windows::win::audio_out`) has an ignored real-device smoke test
  (`cargo test --manifest-path clients/Cargo.toml -p freefall-windows --lib
  -- --ignored audio_out`): it opens the default render device, plays
  silence, flushes and closes promptly; it passed on the development machine
  and needs an audio output device. Live uses the default recording and
  playback devices only (no pickers). The Live-to-speaker path is 16-bit PCM
  at 24 kHz from the brain; the device buffer is 100 ms. Qwen Omni is not
  offered. There is no Live session time limit in the app: it runs until
  stopped or the brain ends it. The status HUD shows Listening…, Proceeding…,
  Speaking… and Listening only (see **Status HUD**); Live tool calls in
  progress have no separate brain event, so idle Live shows Listening… and
  Live connecting shows Proceeding…. The microphone is the default capture
  device only; there is no echo cancellation.

## Overlay / Guide drawing

`src/overlay.rs` is the companion overlay: the Windows window that shows ink
on top of the screen, and (re-exported from `freefall_client_core::ink`) the
pure, OS-neutral ink model. It is wired into the task session and the task
window: **the app draws what the brain sends as drawing lines and `ink.draw`
events, in Guide and any other mode** (drawings never post input and never
weaken Guide's refusal of acting commands).

- **Capability and wire:** when the overlay window exists, the app's session
  advertises the `draw` capability in `session.create` (the headless
  `freefall-windows` CLI does not, and the app does not when `Overlay::new`
  fails). The session accepts the protocol's draw lines in
  `computer.commands` (`x-draw`, as `src/freefall/draw.py` writes them) and
  `ink.draw` brain events (the `Inspect` rect, the live companion's circle),
  acknowledges a shown draw line `observed.via: overlay`, and never posts
  input for them. Guide acting lines (`click`, `type`, ...) are still refused
  with `bad_command: guide mode never acts`.
- **What is drawn:** a point marker ring (`point X Y ["label"]` and `point #N
  ["label"]` at the centre of element N of the command's table), circle,
  straight arrow, rectangle box, highlight (translucent rectangle with
  outline), line, and pen, marker or stroke polylines, plus `clear`. Options
  `color=`, `width=`, `keep`, `@id`/`id=` and `straight` are honoured; a
  quoted label is accepted and not drawn. The pure model maps frame pixels to
  screen physical pixels (`Mapping`: the captured region in physical pixels
  and the frame size), clips every shape to the frame's bounds, and gives
  each mark a lifetime: 6 s by default (the macOS app's Guide ink time) fading
  over the last 0.8 s, `ttl_ms` from an `ink.draw` event, or `keep` until
  cleared. At most 24 marks are on screen (the oldest goes first), and a
  drawing with the same `@id` replaces the earlier one.
- **Not drawn (acknowledged `via: noop` and ignored):** `text`, `label`,
  `card`, `step`, `answer`, `ellipse`, `erase`, element placement (`box #N`
  and the other `#N` shapes except `point #N`), `icon=`, and malformed lines.
  There is no companion pointer, no answer card, no label text, no
  click-to-dismiss or per-drawing menu, no `draw.event` feedback to the brain,
  no `draw.visible` (the drawings are not in the frames sent to the brain)
  and no separate 8-kept-drawing limit (the cap is 24 marks in all). `inspect`
  still sends its `ink.draw` rect to every client.
- **Showing and clearing:** the overlay window is created hidden on the UI
  thread at start-up. A Guide task shows it when the task starts (empty and
  click-through until something arrives); in other modes it appears only if a
  drawing arrives. It is cleared and hidden when the task ends (`task.updated`
  done/stopped, `Paused` label, runner exit), when Stop is pressed, when the
  session stops on Esc twice (one Esc clears the drawings; Esc twice also
  stops), when the mode changes, and when the task window closes or the app
  quits. If `Overlay::new()` fails (no window, no GDI+) the reason is logged,
  the app keeps running without drawings and advertises no `draw`.
- **The window:** a topmost, layered, click-through, no-activate tool window
  over the virtual screen in physical pixels (the app sets per-monitor DPI
  awareness v2 first thing at entry, before any window exists, and the CLI
  does the same in `win::init`), never taking focus or input
  (`WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE |
  WS_EX_TOPMOST`, `SW_SHOWNOACTIVATE`, `HTTRANSPARENT`, `MA_NOACTIVATE`). It
  draws with GDI+ into a 32-bit premultiplied ARGB DIB section and presents
  it with `UpdateLayeredWindow`, fading with a `WM_TIMER` on its own window
  (dispatched by the app's existing message loop) and hiding itself when
  nothing is left. `Overlay` lives on the UI thread only (not `Send`); the
  pure model types and `DrawUpdate` are plain `Send` data.
- **Smoke tests:** two ignored tests (`cargo test -p freefall-windows-app --
  --ignored`) open the real window for a moment on a desktop and check its
  styles, that clicks pass through, and that a TTL drawing fades and hides
  itself. They never move the pointer or send input.

## App icon

`assets/freefall.ico` (256, 48, 32 and 16 px images, 31 KB) is the same
artwork as the macOS `AppIcon.icns`: the brand Drop mark with its tilted
highlight and warm glow on a midnight rounded square. It is generated by
`assets/make_icon.py` (Pillow, dev-time only) and committed; rebuild it with
`python clients/windows-app/assets/make_icon.py`.

- **At run time** `src/icon.rs` compiles the `.ico` into the program with
  `include_bytes!`, parses the ICO directory (pure code, tested on any OS)
  and on Windows makes two HICONs with `CreateIconFromResourceEx` (large and
  small, picked for the system's `SM_CXICON`/`SM_CXSMICON` sizes from the
  embedded 16/32/48/256 entries). They are the window class icons, are set
  on the task window, Settings window, Drive prompt and confirmation dialog
  with `WM_SETICON`, and the small one is the notification-area (tray) icon.
  If Windows refuses them the app falls back to the stock icon.
- **The executable's own icon** (what Explorer, shortcuts and taskbar pins
  show for `freefall-windows-app.exe`) is embedded by `build.rs` from
  `assets/freefall.rc` + `assets/freefall.ico` using `windres` for GNU
  targets or `rc.exe` for MSVC, when that tool is found on `PATH` (or named
  by `WINDRES` / `RC`). A tool that runs and fails stops the build with its
  message. When no resource compiler is found the build only warns, the
  runtime icons above still work, and the `.exe` file icon stays the stock
  one until the program is rebuilt where `windres` or `rc.exe` is available
  (or a packaging step embeds `assets/freefall.ico`). No new crate and no
  prebuilt object file is involved.

## Still missing compared with the macOS app

- Live mode is a preview (see **Live mode** above): no Qwen Omni, no
  microphone or speaker device picker, no cloud voice for `say:` replies, and
  real-model Live has not been measured or smoke-tested here. Spoken replies
  use the Windows built-in voice only: there is no cloud voice and no
  Settings voice picker.
- Command results and log lines show when a task ends (the shared runner
  reports them then); replies (`say:`) stream as they arrive.
- Follow-up turns in one session (each Send is one session, as the CLI's
  `--text`), task history, code signing, and Private-mode app picking from a
  list.
- A `local-stt` extra in the Windows MSI's bundled Python: the speech panel
  exists and drives any brain Python that has it, but the bundled brain
  currently reports `needs-runtime` (see Local speech models).
- Overlay companion features beyond the ink above: text labels, cards, the
  written answer card, numbered steps, ellipse, erase, `#N` drawings that
  follow an element (except the `point #N` marker ring), a companion pointer,
  click-to-dismiss/menus, `draw.event` feedback and `draw.visible`; the Linux
  client has no overlay yet (it does not advertise `draw`).
- HUD: only a brief ignored real-window smoke test (styles, draggable hit
  test, show/hide); the animation, dragging and its look on a real desktop are not verified
  automatically, and there is no HUD on macOS or Linux yet. A Live tool call
  in progress is not reported to the app, so the HUD does not show Proceeding…
  for Live actions (only connecting and typed/spoken tasks). Microphone
  capture has no acoustic echo cancellation: speaker audio can reach the mic
  acoustically.
