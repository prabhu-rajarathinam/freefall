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
redaction, status text, push-to-talk states, the brain plan, the task
session, and the Guide ink model of `src/overlay.rs`) is OS-neutral and
tested on any OS; the Win32 windows (`src/ui.rs` and the overlay window in
`src/overlay.rs`) compile on Windows only. On other OSes the binary says it is
a Windows app. A second start shows the running app's window instead of
starting another.

## What it does

- **Tray icon** with a menu: Show Freefall, the mode (Dry-run, Background,
  Guide, Drive), Stop, Settings, Quit. Left click shows or hides the window.
  The tooltip carries the status. Quit always asks; a running task is stopped
  first, and the brain the app started stops with it.
- **Task window** (bottom right, above the tray): status (disconnected,
  starting, ready, running), what a run shares and with whom (full screen or
  only the Private app's windows, the brain's address, the hosted services
  you accepted), the mode list, a task field with Send (Enter sends), Stop,
  the push-to-talk button, the last reply or error, and the run's log
  (consent, results, `say:` replies, brain notes and errors). Closing the
  window hides it.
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

## Consent and the Drive rule

The consent steps are the CLI's own (`consent::Gate`), shown as dialogs:

- **Recipients, before the first frame.** The dialog names who receives the
  screen, the typed text and the app's text (for example Anthropic, or a
  hosted safety check). Yes / No, No is the default button. The yes is kept
  per set of recipients in `~/.freefall/client-consent.json`, as for the CLI;
  a new recipient asks again.
- **Drive, on every Drive task.** Selecting Drive in the menu only arms the
  question. When the task starts, before anything connects, a dialog with an
  empty text field asks you to type `drive`. Only the typed word allows it,
  for that task only: Cancel, closing the dialog, `yes` or anything else
  refuses and nothing reaches the brain. The answer is never kept, never
  inferred from the selection, and never taken from speech: a transcript only
  ever becomes task text, and voice can never select Drive. After a Drive
  task the mode falls back to Dry-run, and Drive is never saved as the
  starting mode.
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
  speech-to-text (`FREEFALL_STT`), safety confirmations (on by default; off
  tells the brain this app started `confirmations: false`, and quit and close
  shortcuts still ask), launch at login, spoken replies (off by default),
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
  Drive mode), connects and sends the first frame. Voice never answers a
  consent dialog and never selects Drive.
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
example `openai:gpt-4o-mini-transcribe` with its key saved) or `stt` in the
brain's config; otherwise the brain refuses the audio and the button shows
its error. The microphone is opened only after the recipients accepted and
closes on release (WASAPI shared mode, default recording device). If
Windows blocks it, turn on "Let desktop apps access your microphone" in
Settings > Privacy & security > Microphone.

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

## Still missing compared with the macOS app

- Live mode. Spoken replies use the Windows built-in voice only: there is no
  cloud voice and no Settings voice picker.
- Command results and log lines show when a task ends (the shared runner
  reports them then); replies (`say:`) stream as they arrive.
- Follow-up turns in one session (each Send is one session, as the CLI's
  `--text`), task history, an app icon of its own (the stock application icon
  is used), code signing, and Private-mode app picking from a list.
- A local speech models picker in the app (the Settings field passes any
  `FREEFALL_STT` value to the brain; local models are configured in the
  brain, not picked here).
- Overlay companion features beyond the ink above: text labels, cards, the
  written answer card, numbered steps, ellipse, erase, `#N` drawings that
  follow an element (except the `point #N` marker ring), a companion pointer,
  click-to-dismiss/menus, `draw.event` feedback and `draw.visible`; the Linux
  client has no overlay yet (it does not advertise `draw`).
