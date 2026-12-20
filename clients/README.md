# Freefall clients for Windows and Linux

Rust workspace: `core` (shared, OS-neutral), `windows`, `linux`. The macOS
client is the Swift package in `app/` (moving to `clients/macos/`). Layout,
technology choice and first tasks: `MONOREPO.md`.

```
make test-clients       # every Rust test, plus end-to-end runs against the real brain with the fake model
make test-windows       # Windows crate only
make check-windows      # type-check the real Windows backends from any OS (needs the msvc target in rustup)
make test-linux         # Linux crate only
make check-linux        # type-check the Linux backends for x86_64 Linux from any OS (rustup target)
make e2e-linux          # Linux only: real backends against Xvfb, at-spi2-core and GTK windows
make appimage-linux     # Linux x86_64 only: AppImage with the bundled brain (never published)
make build-clients      # release binaries
```

The Windows client's real backends, its fixture app, end-to-end test and MSI
packaging: `windows/README.md`.

Every test runs on any OS: the OS seams (`core/src/backend.rs`: capture,
accessibility, input, process identity) have fakes (`core/src/fakes.rs`) that
never capture the real screen or touch the real pointer or keyboard. The
end-to-end tests start the brain with the scripted fake model
(`scripts/fake_brain.py`, loopback only, no key) when `FREEFALL_PYTHON` points
at a Python with the brain installed; `make test-clients` sets it.

Try a client against a local brain, with the fakes:

```
cargo run --manifest-path clients/Cargo.toml -p freefall-linux -- --fake --text "show me a dry run"
```

Modes: dry-run (the default), background (needs `--private`: it acts only on
the bound app), guide (explain, point and draw; the client refuses every
acting command itself) and drive (moves the real mouse and types real keys;
Windows client only for now: the Linux binary refuses it until its backends
have run this flow on a real desktop). A real drive run with a request asks
you to type `drive` in the terminal before it connects, on every run:
`--yes` answers the recipients question only, and the answer is not kept.
Then, like any real run, it names the recipients and waits for Enter before
the first frame. `--fake` runs post nothing and do not ask; a run without
a request only checks the connection and claims no Drive. A brain started by
hand grants Drive only when its config sets `drive_allowed = true`.

A request is typed (`--text TEXT`), spoken (`--voice`: the microphone
records until you press Enter in the terminal; Windows client only) or read
from a 16-bit PCM WAV file, mono or more channels, any sample rate
(`--voice-file WAV`). Use one of them. Speech goes to the brain as 24 kHz
PCM16 in 30 ms chunks, then `input.audio.end`; the brain transcribes it with
its speech-to-text and the run prints `heard: <transcript>`. The microphone
opens only after the recipients yes and closes at Enter. One spoken request
is capped at 120 s (the brain's limit): `--voice` (and the desktop app's push
to talk) stops recording there, sends the audio so far and `input.audio.end`,
and a `--voice-file` WAV longer than 120 s is refused before anything is
asked or sent. `--fake` never opens the microphone or asks; `--fake
--voice-file` sends the file.

Live mode is a fourth request: `--live [--live-provider SPEC] [--speak]`. It
sends `live.start` (the provider spec and whether to speak), streams screen
frames at the `fps` the brain's `live.state on` asks for while Live is on,
prints `live:` state and final transcript lines, and ends on `--seconds`
(`0` = until stopped) or on `live.state off` (with `error` it fails with that
reason, e.g. a missing key). The command-line clients are headless: they send
no microphone audio and play no voice (no WASAPI microphone or speaker is
opened), so Live sees the screen only. The desktop app
(`freefall-windows-app`) adds the microphone, the speaker, the Live toggle and
the transcript/activity display.

## Windows and macOS features

What the macOS app does that the Windows MSI ships too, and what is still
pending. Windows is a preview; report differences on your setup.

| macOS app feature | Windows | How on Windows |
|---|---|---|
| App that starts its own brain | Ships | Desktop tray app `freefall-windows-app.exe`, the Start menu entry "Freefall" |
| Typed tasks | Ships | Desktop app; `freefall-windows --text`; `freefall.cmd` (dry-run) |
| Modes: dry-run, guide, background, drive | Ships | `freefall-windows --mode`; the CLI asks you to type `drive` in the terminal first, on every run. In the desktop app (`freefall-windows-app`) Drive asks you to type `drive` before every Drive task/Live start by default, or once in the one-time Setup (**Allow Drive mode**) which remembers it: then Drive tasks and Drive Live run without the typed dialog, Drive stays selected after a run, and the status line says "Drive (allowed - you typed drive once in Setup)"; Allow Drive can be turned off again in Settings or Run setup again... |
| One-time Setup (first launch after install or update) | Ships in the desktop app | `freefall-windows-app`: on the first start after an install, and once after each app-version update (`setup_done` false or `setup_version` different), a modal **Freefall setup (one time)** dialog sets Allow Drive mode (typing `drive` once to enable) and Ask before risky actions (`confirmations`), shows the planner/speech-to-text read-only, and saves `setup_done = true` + `setup_version` on Finish setup (Later/X saves nothing and asks again next start). Reopen with Run setup again... in the tray or Settings. No MSI change; the CLI and the core consent gate are unchanged |
| Voice input (push to talk) | Ships, needs speech-to-text configured | Desktop app push-to-talk button and hold-to-talk hotkey, or `freefall-windows --voice` (microphone) / `--voice-file` WAV. It does not work out of the box: the brain the app starts runs with `serve --only-named-hosted`, so its default hosted speech-to-text (OpenAI) is off unless you name one: set Speech-to-text in Settings (`FREEFALL_STT`, for example `openai:gpt-4o-mini-transcribe`, with that company's API key saved in the app) or `stt` in the brain's config, or configure a local model for the brain. Without a named speech-to-text the brain refuses the audio |
| Confirm dialog for risky actions | Ships | Desktop app `freefall-windows-app`: the brain's summary, Yes/No (No default) and its countdown; Yes is disabled for the first 0.5 s after the dialog appears and near the deadline, and the countdown runs from when the task started waiting, so a stray keypress or late click cannot approve; No, Esc, close, Stop or running out answer no; quit and close shortcuts always ask. The one-time Setup sets the policy once with **Ask before risky actions** (on by default) and Settings keeps it editable: on, every risky action (send, delete, pay, credentials) and unknown press asks; off, the app sends `confirmations: false` only to the brain it started, so those run without asking while quit and close shortcuts and hard deny rules still ask, and the status line, tray tooltip and Settings persistently show "Safety confirmations are OFF". The CLI still denies every confirmation |
| Overlay companion (on-screen pointer and drawings) | Ships: ink only, partly | Desktop app (`freefall-windows-app`): a click-through, topmost overlay that advertises `draw` and draws what the brain sends as `ink.draw` events and draw lines `box`, `highlight`, `circle`, `arrow`, `line`, `stroke`, `pen`, `marker`, `point` (including `point #N`), `clear`, with `color=`, `width=`, `keep`, `@id`. Not Guide mode only: it draws in any mode when the brain sends drawing lines or `ink.draw` (chiefly Guide mode; Guide starts a task with an empty click-through overlay, other modes show it when a drawing arrives) and never posts input or weakens Guide's refusal of acting commands. Cleared on task end, Stop, Esc, mode change, window close and quit; at most 24 marks, 6 s default lifetime (0.8 s fade) unless `ttl_ms` or `keep`. Limits: no companion pointer, no text/labels/cards/answer cards/numbered steps, no ellipse, no erase, no `#N` drawings that follow elements (except the `point #N` marker ring), no click-to-dismiss or per-drawing menu, no `draw.event` feedback and no `draw.visible`. Headless CLI accepts draw lines as no-ops and does not advertise `draw`; Linux has no overlay yet |
| Spoken replies | Ships in the desktop app | Settings > Speak replies (off by default): Windows built-in voices (`System.Speech`), `say:` replies only, streamed and shown as each reply arrives (results and log lines follow); Stop or the push-to-talk button/hotkey silences it |
| Live mode | Partly | Desktop app (`freefall-windows-app`): **Start Live** in the window and **Live** in the tray (off by default), states Connecting / Live / Muted / Stopped, `live.transcript` and `live.activity` lines, **Mute mic**, Settings > Live provider (`FREEFALL_LIVE_PROVIDER`, Gemini Live or OpenAI Realtime; keys `GEMINI_API_KEY` / `OPENAI_API_KEY` from Credential Manager), refused with a clear message when the key/provider is missing or speech-to-text keeps the voice local, consent names the Live model's company. Streams the microphone continuously as `AudioIn` 24 kHz PCM16 30 ms chunks and screen frames at the brain's `fps` while Live is on; plays `VoiceOut` (24 kHz PCM16) through a WASAPI shared-mode speaker resampled to the device format; stops on the toggle, Stop, Esc twice, mode change, window close and Quit, closing mic and speaker and sending `live.stop`. **Listening only** in Live: say "listening only" / "listen only" / "listening mode" / "just listen" and the brain keeps the session and user transcripts flowing but suppresses the agent's voice and replies and refuses/cancels tool calls (ack "Listening only."), until "stop listening only" / "listening off" / "normal mode" / "you can act again" ("Acting again."). **Microphone only**: WASAPI capture on the default capture endpoint (`eCapture`), never render loopback or Stereo Mix, so speaker/system output is not recorded directly; no echo cancellation, so speaker audio can still reach the mic acoustically (use headphones or "listening only"). Headless `freefall-windows --live [--live-provider SPEC] [--speak]` (and `freefall-linux --live`) sees the screen only: no microphone, no speaker. Limits: real Gemini/OpenAI Live sessions are not smoke-tested here (the session, streaming, stop and voice path are covered by unit and stub-brain tests; the WASAPI speaker has an ignored real-device smoke test that plays silence); default audio devices only; Qwen Omni and `fake:` are not offered in the app (`fake:` only with `--fake`); no cloud voice for `say:` replies |
| Status HUD | Ships in the desktop app | `freefall-windows-app`: a small always-on-top, draggable, never-focus-stealing floating pill near the bottom-centre of the primary monitor while the task window is open and Freefall is active. States by priority: **Speaking…** (violet pulse/rings; Windows `say:` reply voice or Live agent voice playing), **Proceeding…** (amber dots; typed/spoken task running or Live connecting), **Listening only** (green bars; Live's listening-only mode), **Listening…** (blue bars; push-to-talk recording or Live microphone active and unmuted); hidden when idle/muted, after Stop, window close/hide, mode change away from Live or quit. Animated by a 40 ms (25 fps) `WM_TIMER` only while visible; GDI+ premultiplied ARGB DIB + `UpdateLayeredWindow` (no new crate), `WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST`, `SW_SHOWNOACTIVATE`, `HTCAPTION` (drag with the mouse without taking focus; position stays for the run, clamped to the work area). Pushing Start Live minimizes the task window. Limits: only a brief ignored real-window smoke test (styles, draggable hit test, show/hide); the look/animation is not verified automatically; no Live tool-call-in-progress event, so idle Live shows Listening… and Live connecting shows Proceeding…; no HUD on macOS or Linux |
| Local speech models (picker in the app) | Ships in the desktop app, partly | Settings > Local speech models (right column): current `stt` value and the brain's four on-device models (`parakeet:v3`, `canary:180m-flash`, `whisper:small`, `whisper:turbo`) with installed / not installed state and Install / Remove / Use. The app runs the brain's own `freefall speech-model` command (status, install, remove) on the same Python it starts the brain with (bundled or Brain Python), on a worker thread with no console window, one command at a time; Use writes the spec to `stt` (`FREEFALL_STT`) and restarts the brain. Limit: installing needs a brain Python 3.12/3.13 with the `local-stt` extra; the MSI's bundled Python does not ship it yet, so there the panel shows the brain's `needs-runtime` message and nothing is downloaded |
| Signed app | Pending | The MSI and both programs are not code-signed yet; the bundled Python is |

API keys saved in the Windows app stay in Windows Credential Manager and are
passed only as environment variables to the brain process the app starts
(never in the app's own environment, a file or a log line). Child processes
that brain runs inherit its environment, so they inherit those keys too.
That is also why the app opts the brain into hosted services only when you
name them (above): a key in the environment alone never sends anything to its
company.

## Linux client

```
freefall-linux [--brain URL] [--text TEXT | --voice-file WAV] [--mode dry-run|background|guide]
               [--private NAME|pid:N] [--max-width N]
```

`--voice` is refused (no microphone backend yet); `--voice-file` works.

Screenshots are scaled down by a whole factor to at most 1920 px wide.
`--max-width N` (320 to 7680) sets another cap. A vision model on this
computer (Ollama, LM Studio, vLLM) can take over a minute to read a 1920 px
screenshot on a small GPU or the CPU; `--max-width 1280` sends 960 px on a
1920-wide screen and answers much sooner (public #1225). The brain gives a
model server on this computer up to 300 s per read, and a timeout with one
names this flag.

| Part | X11 | Wayland |
|---|---|---|
| Full screen (default) | root window, RandR monitors | ScreenCast portal, monitor source, PipeWire (`pipewire` feature) |
| Private mode (fail closed) | the target's own window pixmaps (Composite) on a black frame; windows by `_NET_WM_PID` plus /proc start time; a window shows only after Damage reports the app redrew all of it since its pixmap was made (first redirect, map, resize) | ScreenCast portal, window source (the compositor streams that one window) |
| Accessibility (Private mode only) | AT-SPI over zbus, only connections whose pid (and start time) is the target, checked again for every bus name met while walking; password text never read; full-screen runs never touch AT-SPI | same |
| Background mode | AT-SPI Action (a press-like action only, never "action 0"), EditableText, Component.GrabFocus; pointer and keyboard untouched; coordinate input refused | same |
| Drive mode | XTest (refused while the user holds a modifier) | RemoteDesktop portal |
| Esc twice | XInput2 raw events; XTest input is tagged as the agent's | GlobalShortcuts portal stop shortcut (default Super+Esc), stops everything at once; counts only when the compositor reports the keys it bound |

Background mode needs a working stop monitor: without one (no XInput2, or a
stop shortcut the compositor did not bind) only dry-run and guide run.
Portal calls time out (10 s for a call, 120 s for a dialog answer).
After the Wayland portal opens the stream, Freefall waits up to 5 seconds
for the first usable PipeWire frame. If the portal omits the stream size
or reports an empty size, Freefall uses the frame dimensions.
The capture links only to the portal's own stream: by its `pipewire-serial`
(ScreenCast v6), or, from an older portal, by the node id that session
returned, and only when the portal's PipeWire remote lists that node. If it
does not, capture is refused; it never falls back to another node, such as
a camera.
Frames come as 32-bit RGB in shared memory or, for compositors that share
only DMA-BUFs and require a modifier (niri), as linear DMA-BUFs, which the
CPU reads directly. Tiled DMA-BUF layouts are not offered. If the compositor
and Freefall find no format in common, PipeWire's error ("no more input
formats") stops capture at once instead of after the 5 seconds.

`--private NAME` matches /proc comm, the executable name, X11 WM_CLASS or the
AT-SPI application name; two running instances are refused (use `pid:N`).
The client sends `platform: "linux"` in session.create (the core derives it
from the client name).

What has run where:

- macOS: every pure part (pixels and JPEG, window ownership, paint tracking,
  the AT-SPI walk over a scripted bus, key maps, XInput2 mapping, portal
  parsing, target resolution, the stop-monitor rule) is unit-tested;
  `make check-linux` type-checks and clippy-checks all Linux code except the
  `pipewire` module.
- Real Linux (Ubuntu 24.04, Xvfb, throwaway machine): `scripts/e2e.sh`
  passes, and `pw.rs` type-checks against libpipewire. The Wayland portals
  at runtime have not run; the AppImage script has run there (see the PR).
- Wayland Private mode: the portal does not say which process owns the
  window the user picked, so the binding is the user's pick in the dialog.

The AppImage script remaps build paths in the binary (`--remap-path-prefix`),
drops pip's `direct_url.json`, and fails if the home or repo path appears in
the client, the brain or its metadata.

Hosted services (public #1250): the brain the AppImage or the Windows client
starts by itself keeps the shell's keys but runs with `serve
--only-named-hosted`, so the safety check and speech-to-text use a hosted
model only when you named one (`decider` / `stt` in the config file,
`FREEFALL_DECIDER` / `FREEFALL_STT`, `--decider` / `--stt`). Both
clients print at the start of every run which hosted services the brain sends
the screen, text or audio to, from its `session.created`; a job an older brain
does not report is printed as "an unknown service". `Freefall.AppImage brain`
and `freefall-brain.cmd` run by hand do not add the flag.

Consent before the first frame: a run without a request (`--text`,
`--voice`, `--voice-file`) connects, prints
"connected, no screen sent" and exits. It sends no frame, and the client
builds no screen or input backend for it (on Wayland no screen-share dialog).
A real run with a request names those hosted services (for speech, the
speech-to-text service too), and the brain itself
when `--brain` is on another machine, then waits for Enter before its first
frame and any audio (`--yes` accepts without asking; no terminal and no
`--yes` sends no frame). What is shared and how to stop is printed after the yes. The yes is
kept per recipient in `~/.freefall/client-consent.json`
(`%USERPROFILE%\.freefall` on Windows), and a run that names a service not
accepted yet asks again, as the Mac app's disclosure does. `--fake` runs send
the fixture frame and do not ask.

Owner proof: a launcher that starts the brain (AppRun, `freefall.cmd`, the
Windows client's own start) gives it a fresh 32-byte token in
`FREEFALL_OWNER_TOKEN`, and the client the same token with
`FREEFALL_OWNER_BRAIN` naming that brain's URL. The client proves the token
with HMAC-SHA256 over a fresh nonce in `session.create` and stops with "brain
not verified" before any frame unless the brain proves it back in
`session.created` (the Mac app's handshake, `core/src/owner.rs`). A brain the
launch did not start is used but named: "brain not verified: this launch did
not start the brain". The Windows client starts its brain on the next free
port when another program (not a Freefall brain) holds the asked one.
`FREEFALL_OWNER_BRAIN` names the brain the token is for, so a token in the
environment is never offered to a brain at another address. Until the proof
matches, the client acts on nothing the brain sends. A brain started with a
token serves only the Freefall that started it, so a second launch while it
runs (a second AppImage, Start menu entry or terminal run) is refused: the
client says another Freefall is running and to close it first, and exits 3.

Dependencies are pinned exactly in `Cargo.toml` and fixed with checksums in
`Cargo.lock`; build with `--locked`. Add one only pinned, with a reason.
Linux: `x11rb` 0.13.2, `zbus` 5.13.2 (pure Rust), `jpeg-encoder` 0.6.1 (pure
Rust, all OSes), `pipewire` 0.9.2 (optional, needs libpipewire-0.3 and clang).
