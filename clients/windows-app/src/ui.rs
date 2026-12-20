//! The Win32 surface: the notification-area icon and its menu, the task
//! window, the settings window, the hold-to-talk hotkey, and the consent
//! dialogs a running task asks through.
//!
//! Plain Win32 through the `windows` crate. All state lives on the window
//! thread ([`App`]); a task runs on its own worker thread and reports back
//! through a channel and a posted message. The consent dialogs are shown on
//! the worker thread, which waits for the answer. The brain's confirmation
//! dialog is a topmost window on the window thread: the task waits for its
//! answer while the app keeps pumping messages, so Stop in the window or
//! tray still reaches the task and says no.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use freefall_client_core::consent;
use freefall_client_core::live::{LivePhase, LiveUi, LiveUpdate};
use freefall_client_core::protocol::{ConfirmRequest, LiveSpeaker, Mode};
use freefall_client_core::runner;
use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{COLOR_WINDOW, DEFAULT_GUI_FONT, GetStockObject, HBRUSH};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetAsyncKeyState, HOT_KEY_MODIFIERS, MOD_NOREPEAT, RegisterHotKey, SetFocus, UnregisterHotKey,
    VK_ESCAPE,
};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, BM_GETCHECK, BM_SETCHECK, BN_CLICKED, BS_AUTOCHECKBOX, BS_AUTORADIOBUTTON, BS_DEFPUSHBUTTON,
    BS_PUSHBUTTON, CB_ADDSTRING, CB_GETCURSEL, CB_SETCURSEL, CBN_SELCHANGE, CBS_DROPDOWN, CBS_DROPDOWNLIST,
    ChildWindowFromPoint, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, ES_AUTOHSCROLL, ES_AUTOVSCROLL, ES_MULTILINE, ES_PASSWORD, ES_READONLY, FindWindowW,
    GetCursorPos, GetDlgItem, GetMessageW, GetWindowTextLengthW, GetWindowTextW, HMENU, IDC_ARROW, IDCANCEL,
    IDI_APPLICATION, IDNO, IDOK, IDYES, IsDialogMessageW, IsWindowVisible, KillTimer, LoadCursorW, LoadIconW,
    MB_DEFBUTTON2, MB_ICONERROR, MB_ICONQUESTION, MB_OK, MB_SETFOREGROUND, MB_TOPMOST, MB_YESNO, MF_CHECKED, MF_GRAYED,
    MF_SEPARATOR, MF_STRING, MSG, MessageBoxW, PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW,
    SPI_GETWORKAREA, SW_HIDE, SW_MINIMIZE, SW_SHOW, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SendMessageW,
    SetForegroundWindow, SetTimer, SetWindowTextW, ShowWindow, SystemParametersInfoW, TPM_NONOTIFY, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CLOSE, WM_COMMAND,
    WM_HOTKEY, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_NULL, WM_PARENTNOTIFY, WM_RBUTTONUP, WM_SETFONT, WM_TIMER,
    WNDCLASSW, WS_BORDER, WS_CAPTION, WS_CHILD, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_GROUP, WS_MINIMIZEBOX,
    WS_OVERLAPPED, WS_POPUP, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};
use windows::core::{PCWSTR, w};

use crate::brain::Brain;
use crate::confirm;
use crate::credentials::{self, CredentialManager, Store};
use crate::hud::{Hud, HudModel, HudState};
use crate::icon;
use crate::mode::{self, Ask, MODES, Source};
use crate::overlay::{DrawUpdate, Drawing, Ink, Overlay};
use crate::session::{self, Event, Running};
use crate::settings::{self, KEY_NAMES, STT_CHOICES, Secret, Settings};
use crate::setup;
use crate::speech::Speaker;
use crate::status;
use crate::stt;
use crate::voice::{self, Hold};
use crate::{Options, hotkey, login};

const WM_TRAY: u32 = WM_APP + 1;
const WM_WORKER: u32 = WM_APP + 2;
const WM_BRAIN: u32 = WM_APP + 3;
const WM_SHOW_APP: u32 = WM_APP + 4;
const WM_STT: u32 = WM_APP + 5;

const MAIN_CLASS: PCWSTR = w!("FreefallWindowsApp");
const SETTINGS_CLASS: PCWSTR = w!("FreefallWindowsAppSettings");
const PROMPT_CLASS: PCWSTR = w!("FreefallDrivePrompt");
const CONFIRM_CLASS: PCWSTR = w!("FreefallConfirmDialog");
const SETUP_CLASS: PCWSTR = w!("FreefallSetupDialog");

// The task window. Send is IDOK, so Enter in the task field sends.
const ID_SEND: i32 = IDOK.0;
const ID_HIDE: i32 = IDCANCEL.0;
const ID_STATUS: i32 = 101;
const ID_SHARING: i32 = 102;
const ID_MODE: i32 = 103;
const ID_TASK: i32 = 104;
const ID_STOP: i32 = 106;
const ID_PTT: i32 = 107;
const ID_REPLY: i32 = 108;
const ID_LOG: i32 = 109;
const ID_SETTINGS: i32 = 110;
const ID_LIVE: i32 = 111;
const ID_LIVE_MUTE: i32 = 112;
const ID_LIVE_STATE: i32 = 113;
const ID_LIVE_TEXT: i32 = 114;

// The tray menu.
const MENU_SHOW: usize = 1001;
const MENU_MODE: usize = 1010; // + index in MODES
const MENU_STOP: usize = 1020;
const MENU_SETTINGS: usize = 1021;
const MENU_LIVE: usize = 1022;
const MENU_SETUP: usize = 1023;
const MENU_QUIT: usize = 1030;

// The settings window.
const ID_PROVIDER: i32 = 201;
const ID_KEY_NAME: i32 = 202;
const ID_KEY: i32 = 203;
const ID_KEY_SAVE: i32 = 204;
const ID_KEY_REMOVE: i32 = 205;
const ID_KEY_STATUS: i32 = 206;
const ID_STT: i32 = 207;
const ID_CONFIRM: i32 = 208;
const ID_LOGIN: i32 = 209;
const ID_FULL: i32 = 210;
const ID_PRIVATE: i32 = 211;
const ID_PRIVATE_APP: i32 = 212;
const ID_HOTKEY: i32 = 213;
const ID_BRAIN_URL: i32 = 214;
const ID_BRAIN_PYTHON: i32 = 215;
const ID_SPEAK: i32 = 219;
const ID_CONFIRM_WARN: i32 = 223;
const ID_SETUP_AGAIN: i32 = 224;
const ID_ALLOW_DRIVE: i32 = 225;
const ID_ALLOW_DRIVE_WORD: i32 = 226;
// Ids must stay unique within the Settings window: ID_STT_CURRENT is 220 and
// ID_CONFIRM_WARN was moved off 220 for the same reason.
const ID_LIVE_PROVIDER: i32 = 217;
const ID_SAVE: i32 = 216;
const ID_SETTINGS_NOTE: i32 = 218;
// The speech panel in Settings (right column): the current stt value, the
// runtime line, the operation line, and per catalog model its state label
// and Install / Remove / Use buttons (id + index).
const ID_STT_CURRENT: i32 = 220;
const ID_STT_STATE: i32 = 221;
const ID_STT_OP: i32 = 222;
const ID_MODEL_STATE: i32 = 230;
const ID_MODEL_INSTALL: i32 = 240;
const ID_MODEL_REMOVE: i32 = 250;
const ID_MODEL_USE: i32 = 260;

const ID_PROMPT_EDIT: i32 = 301;

// The brain's confirmation dialog.
const ID_CONFIRM_SUMMARY: i32 = 401;
const ID_CONFIRM_COUNTDOWN: i32 = 402;

// The one-time Setup dialog.
const ID_SETUP_SUMMARY: i32 = 502;
const ID_SETUP_DRIVE: i32 = 503;
const ID_SETUP_DRIVE_WORD: i32 = 504;
const ID_SETUP_CONFIRM: i32 = 505;
const ID_SETUP_NOTE: i32 = 506;
const ID_SETUP_SETTINGS: i32 = 507;

const TIMER_PTT: usize = 1;
const TIMER_BRAIN: usize = 2;
const TIMER_CONFIRM: usize = 3;
const TIMER_HUD_POLL: usize = 4;
/// How often the window thread refreshes the HUD while a speaker (Windows
/// voice or Live agent voice) can finish on its own without an event.
const HUD_POLL_MS: u32 = 100;
const HOTKEY_ID: i32 = 1;
const VK_LBUTTON: u32 = 0x01;
// Edit- and combo-box messages (Win32_UI_Controls is not needed for numbers).
const EM_SETSEL: u32 = 0x00B1;
const EM_REPLACESEL: u32 = 0x00C2;
const CB_DELETEITEM: u32 = 0x0144;
const CB_INSERTSTRING: u32 = 0x014A;
const BST_CHECKED: isize = 1;
const LOG_LIMIT: i32 = 60_000;

/// Everything the window thread owns.
struct App {
    hwnd: HWND,
    options: Options,
    settings: Settings,
    settings_path: Option<PathBuf>,
    mode: Mode,
    brain: Option<Brain>,
    brain_status: status::Brain,
    brain_notes_shown: usize,
    brain_tx: Sender<Result<Brain, String>>,
    brain_rx: Receiver<Result<Brain, String>>,
    running: Option<Running>,
    recipients: Option<String>,
    events_tx: Sender<Event>,
    events_rx: Receiver<Event>,
    /// The push-to-talk hold: its state machine, driven by the spoken task's
    /// worker lines (started on press, released to send).
    ptt: Hold,
    /// The key (or mouse button) whose release ends this hold.
    ptt_release: Option<u32>,
    hotkey_ok: bool,
    /// Spoken replies (off unless the setting is on): reads `say:` replies.
    speech: Speaker,
    /// Whether a speech problem was already written to the log.
    speech_noted: bool,
    /// The brain's open confirmation dialog, if the task is waiting for an
    /// answer. At most one at a time.
    confirm: Option<OpenConfirm>,
    /// The Guide/ink overlay window (created hidden on this thread; None when
    /// Windows could not create it: the app keeps running without drawings
    /// and does not advertise the `draw` capability).
    overlay: Option<Overlay>,
    /// The marks on the overlay, mapped to screen pixels on the overlay's clock.
    drawing: Drawing,
    /// Whether an overlay error was already written to the log.
    overlay_noted: bool,
    /// Local speech models: the one `speech-model` command that may run at a
    /// time, the cached result of the last `speech-model status` (None until
    /// the first check finishes), and the channel its worker reports on.
    stt_ops: stt::Ops,
    stt_status: Option<Result<stt::Status, String>>,
    stt_tx: Sender<SttMsg>,
    stt_rx: Receiver<SttMsg>,
    /// Live mode as the window shows it (Off, Connecting, Live, Muted,
    /// Stopped, transcripts, activity); off by default.
    live: LiveUi,
    /// Whether the mode list's Drive entry carries the remembered-opt-in
    /// hint (`hint_for(Drive, true)`); updated when Setup or Settings change it.
    combo_drive_allowed: bool,
    /// The status HUD window (created hidden on this thread; None when
    /// Windows or GDI+ could not create it: the app keeps running without it).
    hud: Option<Hud>,
    /// The inputs the HUD state machine derives its state from.
    hud_model: HudModel,
    /// Whether a HUD error was already written to the log.
    hud_noted: bool,
    /// Whether the HUD poll timer is running on the main window.
    hud_poll: bool,
    /// Set by Stop until the run finishes or a new one starts: keeps the HUD
    /// hidden at once even while the worker is still winding down.
    stopping: bool,
    /// Live's "listening only" mode as last reported by the user's final
    /// transcript; the brain enforces it, the HUD reflects it.
    listening_only: bool,
    /// Shared with the Live speaker (`audio_out::Speaker::start_tracked`):
    /// true while non-silent agent voice is queued or playing.
    live_voice_playing: Arc<AtomicBool>,
}

/// What the speech-model worker reports to the window thread.
enum SttMsg {
    /// An install's `progress 0.42` line, as a percent.
    Progress(u8),
    /// The command ended (with the refreshed status for an install/remove).
    Done(stt::Finished),
}

/// A brain confirmation waiting for the user: its dialog window, its
/// countdown window (the worker's wait start, the dialog's appearance, the
/// brain's countdown) and where the answer goes (true approves).
struct OpenConfirm {
    hwnd: HWND,
    window: confirm::Window,
    reply: Sender<bool>,
}

impl App {
    /// Show the brain's confirmation on the window thread. `since` is when
    /// the worker's countdown wait began; the dialog counts down and enables
    /// Yes on that clock. Without a dialog window, or while another one is
    /// open, the answer is no at once.
    fn open_confirm(&mut self, request: ConfirmRequest, reply: Sender<bool>, since: Instant) {
        if self.confirm.is_some() {
            let _ = reply.send(false);
            return;
        }
        match create_confirm_dialog(&request.summary, request.countdown_s, since) {
            Some((hwnd, window)) => {
                self.confirm = Some(OpenConfirm { hwnd, window, reply });
                self.tick_confirm();
            }
            None => {
                let _ = reply.send(false);
            }
        }
    }

    /// Close the open dialog and send its answer to the waiting task.
    fn answer_confirm(&mut self, approved: bool) {
        let Some(open) = self.confirm.take() else { return };
        let _ = open.reply.send(approved);
        // SAFETY: our own dialog window on this thread.
        unsafe {
            let _ = KillTimer(Some(open.hwnd), TIMER_CONFIRM);
            let _ = DestroyWindow(open.hwnd);
        }
    }

    /// Say no and close the dialog (No, Esc, close, Stop, timeout).
    fn deny_confirm(&mut self) {
        self.answer_confirm(false);
    }

    /// Update the countdown line and the Yes button: Yes stays disabled for
    /// the first moments after the dialog appears and near/at the deadline;
    /// when the worker's wait is over, say no and close.
    fn tick_confirm(&mut self) {
        let Some((hwnd, window)) = self.confirm.as_ref().map(|o| (o.hwnd, o.window)) else {
            return;
        };
        let now = Instant::now();
        set_text(hwnd, ID_CONFIRM_COUNTDOWN, &window.countdown_text(now));
        if window.expired(now) {
            enable(hwnd, IDYES.0, false);
            self.deny_confirm();
        } else {
            enable(hwnd, IDYES.0, window.yes_enabled(now));
        }
    }

    /// Removes every drawing and hides the overlay (task ended, Stop, mode
    /// changed away, window closed).
    fn clear_overlay(&mut self) {
        self.drawing.clear();
        if let Some(o) = self.overlay.as_mut() {
            o.clear();
        }
    }

    /// Shows the overlay for a task that is starting (Guide: an empty,
    /// click-through layer until a drawing arrives). Errors are logged once.
    fn show_overlay(&mut self) {
        let mut error = None;
        if let Some(o) = self.overlay.as_mut() {
            if !o.is_visible() {
                o.show();
            }
            error = o.last_error().map(str::to_string);
        }
        if let Some(e) = error {
            self.note_overlay_error(&e);
        }
    }

    /// Applies one drawing change from the task worker on the UI thread, at
    /// the overlay's clock, and shows or hides the overlay window.
    fn on_draw(&mut self, update: DrawUpdate) {
        let Some(o) = self.overlay.as_ref() else {
            self.drawing.clear();
            return;
        };
        let now = o.now();
        // Drop marks whose lifetime ran out before applying the new one.
        self.drawing.expire(now);
        let changed = self.drawing.apply_update(&update, now);
        let cleared = matches!(&update, DrawUpdate::Clear | DrawUpdate::Ink { ink: Ink::Clear, .. });
        if !changed && !cleared {
            return;
        }
        let mut error = None;
        let empty = self.drawing.is_empty();
        if let Some(o) = self.overlay.as_mut() {
            if cleared || empty {
                o.clear();
            } else {
                o.apply(&self.drawing);
            }
            error = o.last_error().map(str::to_string);
        }
        if let Some(e) = error {
            self.note_overlay_error(&e);
        }
    }

    fn note_overlay_error(&mut self, error: &str) {
        if !self.overlay_noted {
            self.overlay_noted = true;
            log(self, &format!("overlay: {error}"));
        }
    }
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static SETTINGS_HWND: Cell<isize> = const { Cell::new(0) };
    static TASKBAR_CREATED: Cell<u32> = const { Cell::new(0) };
    static PROMPT_RESULT: RefCell<Option<(bool, String)>> = const { RefCell::new(None) };
    /// The Setup dialog's outcome once it finishes or closes; None while open.
    static SETUP_RESULT: RefCell<Option<SetupClose>> = const { RefCell::new(None) };
    /// The open Setup dialog's window, 0 while none is open (at most one).
    static SETUP_HWND: Cell<isize> = const { Cell::new(0) };
}

/// How the Setup dialog was closed: Finish setup (the form to validate and
/// save) or Later / X (nothing is saved and setup stays not done).
enum SetupClose {
    Finish(setup::Form),
    Later,
}

/// Run `f` on the app state, unless it is already in use further up the
/// stack (a message sent while a handler runs): then nothing happens.
fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|cell| {
        let mut guard = cell.try_borrow_mut().ok()?;
        guard.as_mut().map(f)
    })
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn hwnd_from(v: isize) -> HWND {
    HWND(v as *mut _)
}

fn item(parent: HWND, id: i32) -> Option<HWND> {
    // SAFETY: looks up a child of our own window.
    unsafe { GetDlgItem(Some(parent), id).ok() }
}

fn set_text(parent: HWND, id: i32, text: &str) {
    if let Some(h) = item(parent, id) {
        let t = wide(text);
        // SAFETY: a child of our own window; `t` outlives the call.
        unsafe {
            let _ = SetWindowTextW(h, PCWSTR(t.as_ptr()));
        }
    }
}

fn get_text(parent: HWND, id: i32) -> String {
    let Some(h) = item(parent, id) else {
        return String::new();
    };
    // SAFETY: a child of our own window; the buffer is sized from its length.
    unsafe {
        let n = GetWindowTextLengthW(h).max(0) as usize;
        let mut buf = vec![0u16; n + 1];
        let got = GetWindowTextW(h, &mut buf).max(0) as usize;
        String::from_utf16_lossy(&buf[..got])
    }
}

fn send(parent: HWND, id: i32, msg: u32, wparam: usize, lparam: isize) -> isize {
    let Some(h) = item(parent, id) else { return -1 };
    // SAFETY: a message to a child of our own window.
    unsafe { SendMessageW(h, msg, Some(WPARAM(wparam)), Some(LPARAM(lparam))).0 }
}

fn checked(parent: HWND, id: i32) -> bool {
    send(parent, id, BM_GETCHECK, 0, 0) == BST_CHECKED
}

fn set_checked(parent: HWND, id: i32, on: bool) {
    send(parent, id, BM_SETCHECK, usize::from(on), 0);
}

fn enable(parent: HWND, id: i32, on: bool) {
    if let Some(h) = item(parent, id) {
        // SAFETY: a child of our own window.
        unsafe {
            let _ = EnableWindow(h, on);
        }
    }
}

fn combo_add(parent: HWND, id: i32, text: &str) {
    let t = wide(text);
    send(parent, id, CB_ADDSTRING, 0, t.as_ptr() as isize);
}

/// Create a child control with the GUI font.
fn control(parent: HWND, class: PCWSTR, text: &str, style: u32, id: i32, rect: [i32; 4]) -> Option<HWND> {
    let t = wide(text);
    // SAFETY: a child window of our own window; `t` outlives the call.
    unsafe {
        let h = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            PCWSTR(t.as_ptr()),
            WS_CHILD | WS_VISIBLE | WINDOW_STYLE(style),
            rect[0],
            rect[1],
            rect[2],
            rect[3],
            Some(parent),
            Some(HMENU(id as isize as *mut _)),
            None,
            None,
        )
        .ok()?;
        let font = GetStockObject(DEFAULT_GUI_FONT);
        SendMessageW(h, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
        Some(h)
    }
}

fn message(
    owner: Option<HWND>,
    text: &str,
    title: &str,
    style: windows::Win32::UI::WindowsAndMessaging::MESSAGEBOX_STYLE,
) -> bool {
    let (t, c) = (wide(text), wide(title));
    // SAFETY: NUL-terminated strings that outlive the call.
    unsafe { MessageBoxW(owner, PCWSTR(t.as_ptr()), PCWSTR(c.as_ptr()), style) == IDYES }
}

/// A fatal start-up error, shown in a message box (release builds have no console).
pub fn fatal(e: &str) {
    message(None, e, "Freefall", MB_OK | MB_ICONERROR | MB_TOPMOST);
}

pub fn run(options: Options) -> Result<(), String> {
    // Per-monitor DPI awareness (v2) first, before this process creates any
    // window (the main window, the tray icon, the overlay) or reads screen
    // metrics: monitor bounds, window placement and overlay ink coordinates
    // are then physical pixels everywhere, never DPI-virtualized. The CLI
    // sets the same once in `freefall_windows::win::init`.
    freefall_windows::win::dpi_aware();
    // One app per user session: a second start shows the first one's window.
    // SAFETY: a named mutex held until the process exits; FindWindowW and
    // PostMessageW only look up and wake our own class.
    unsafe {
        let mutex = CreateMutexW(None, true, w!("Local\\FreefallWindowsApp"));
        if mutex.is_ok() && GetLastError() == ERROR_ALREADY_EXISTS {
            if let Ok(other) = FindWindowW(MAIN_CLASS, PCWSTR::null()) {
                let _ = PostMessageW(Some(other), WM_SHOW_APP, WPARAM(0), LPARAM(0));
            }
            return Ok(());
        }
        std::mem::forget(mutex);
    }
    let settings_path = settings::default_path();
    let settings = settings_path.as_deref().map(Settings::load).unwrap_or_default();
    let hwnd = create_main()?;
    let (events_tx, events_rx) = channel();
    let (brain_tx, brain_rx) = channel();
    let (stt_tx, stt_rx) = channel();
    let speech = Speaker::new();
    speech.set_enabled(settings.speak_replies);
    // The overlay window is created hidden on this (the UI) thread. If Windows
    // or GDI+ cannot provide it, the app keeps running without drawings.
    let (overlay, overlay_error) = match Overlay::new() {
        Ok(o) => (Some(o), None),
        Err(e) => (None, Some(e)),
    };
    // The status HUD is created hidden on the UI thread too; if it cannot be
    // created the app keeps running without it.
    let (hud, hud_error) = match Hud::new() {
        Ok(h) => (Some(h), None),
        Err(e) => (None, Some(e)),
    };
    APP.with(|cell| {
        *cell.borrow_mut() = Some(App {
            hwnd,
            options,
            mode: mode::startable(settings.mode),
            settings,
            settings_path,
            brain: None,
            brain_status: status::Brain::Starting,
            brain_notes_shown: 0,
            brain_tx,
            brain_rx,
            running: None,
            recipients: None,
            events_tx,
            events_rx,
            ptt: Hold::new(),
            ptt_release: None,
            hotkey_ok: false,
            speech,
            speech_noted: false,
            confirm: None,
            overlay,
            drawing: Drawing::new(),
            overlay_noted: false,
            stt_ops: stt::Ops::new(),
            stt_status: None,
            stt_tx,
            stt_rx,
            live: LiveUi::new(),
            combo_drive_allowed: false,
            hud,
            hud_model: HudModel::new(),
            hud_noted: false,
            hud_poll: false,
            stopping: false,
            listening_only: false,
            live_voice_playing: Arc::new(AtomicBool::new(false)),
        })
    });
    if let Some(e) = overlay_error {
        with_app(|app| log(app, &format!("overlay: {e} (drawings are off)")));
    }
    if let Some(e) = hud_error {
        with_app(|app| log(app, &format!("hud: {e} (the status HUD is off)")));
    }
    // SAFETY: registered once; the tray re-adds its icon when Explorer restarts.
    TASKBAR_CREATED.with(|c| c.set(unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) }));
    tray(hwnd, NIM_ADD, "Freefall");
    with_app(|app| {
        if app.options.fake {
            log(
                app,
                "fake backends: tasks use the fixture frame; no screen is captured and no input is touched \
                 (push to talk still records the microphone)",
            );
        }
        register_hotkey(app);
        start_brain(app);
        refresh(app);
    });
    // SAFETY: a timer on our own window.
    unsafe { SetTimer(Some(hwnd), TIMER_BRAIN, 2000, None) };
    if !options.tray_only {
        show(hwnd);
    }
    // One-time Setup: the first launch after an install and the first launch
    // after an app version update (setup_version differs). Later or X saves
    // nothing, so it appears again on the next start.
    let need_setup = with_app(|app| setup::needed(&app.settings, setup::APP_VERSION)).unwrap_or(false);
    if need_setup {
        with_app(|app| {
            log(
                app,
                &format!(
                    "setup: one-time setup for app version {} (first launch after install or update)",
                    setup::APP_VERSION
                ),
            )
        });
        run_setup(hwnd);
    }
    pump();
    Ok(())
}

/// The message loop, with Tab and Enter handling for both windows.
fn pump() {
    let mut msg = MSG::default();
    // SAFETY: the standard loop on this thread.
    unsafe {
        while freefall_windows::hooks::pumped(GetMessageW(&mut msg, None, 0, 0).0)
            == freefall_windows::hooks::Pumped::Message
        {
            let main = with_app(|a| a.hwnd);
            let settings = SETTINGS_HWND.with(Cell::get);
            let confirm = with_app(|a| a.confirm.as_ref().map(|c| c.hwnd.0 as isize)).flatten();
            if let Some(main) = main
                && IsDialogMessageW(main, &msg).as_bool()
            {
                continue;
            }
            if settings != 0 && IsDialogMessageW(hwnd_from(settings), &msg).as_bool() {
                continue;
            }
            // Tab, Enter (the default button, No) and Esc in the confirm dialog.
            if let Some(confirm) = confirm
                && confirm != 0
                && IsDialogMessageW(hwnd_from(confirm), &msg).as_bool()
            {
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// The stock application icon, for when Windows refused the embedded one.
fn stock_icon() -> windows::Win32::UI::WindowsAndMessaging::HICON {
    // SAFETY: a stock icon.
    unsafe { LoadIconW(None, IDI_APPLICATION).unwrap_or_default() }
}

fn register_class(name: PCWSTR, proc_: windows::Win32::UI::WindowsAndMessaging::WNDPROC) -> Result<(), String> {
    let big = icon::icons().big;
    // SAFETY: registers a class for windows of this process.
    unsafe {
        let instance = GetModuleHandleW(None).map_err(|e| e.message())?;
        let wc = WNDCLASSW {
            lpfnWndProc: proc_,
            hInstance: instance.into(),
            lpszClassName: name,
            hCursor: LoadCursorW(None, IDC_ARROW).map_err(|e| e.message())?,
            hIcon: if big.0.is_null() { stock_icon() } else { big },
            hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as isize as *mut _),
            ..Default::default()
        };
        // 0 when the class exists already (a second prompt on the same thread).
        RegisterClassW(&wc);
    }
    Ok(())
}

fn create_main() -> Result<HWND, String> {
    register_class(MAIN_CLASS, Some(main_proc))?;
    let (w, h) = (440, 672);
    // SAFETY: a top-level window of our own class.
    let hwnd = unsafe {
        let mut area = RECT::default();
        let _ = SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut area as *mut RECT as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
        let (x, y) = if area.right > area.left {
            (area.right - w - 12, area.bottom - h - 12)
        } else {
            (100, 100)
        };
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            MAIN_CLASS,
            w!("Freefall"),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU,
            x,
            y,
            w,
            h,
            None,
            None,
            None,
            None,
        )
        .map_err(|e| format!("cannot create the Freefall window: {}", e.message()))?
    };
    icon::apply_window_icons(hwnd);
    let edit = w!("EDIT");
    let button = w!("BUTTON");
    let label = w!("STATIC");
    let tab = WS_TABSTOP.0;
    control(hwnd, label, "Freefall", 0, ID_STATUS, [12, 10, 404, 20]);
    control(hwnd, label, "", 0, ID_SHARING, [12, 32, 404, 48]);
    control(hwnd, label, "Mode:", 0, 0, [12, 90, 40, 20]);
    control(
        hwnd,
        w!("COMBOBOX"),
        "",
        tab | CBS_DROPDOWNLIST as u32 | WS_VSCROLL.0,
        ID_MODE,
        [56, 86, 220, 200],
    );
    for m in MODES {
        combo_add(hwnd, ID_MODE, &format!("{}: {}", mode::label(m), mode::hint(m)));
    }
    control(
        hwnd,
        button,
        "Settings...",
        tab | BS_PUSHBUTTON as u32,
        ID_SETTINGS,
        [296, 85, 120, 26],
    );
    // Live mode: toggle, mute, state and the latest transcript/activity.
    control(
        hwnd,
        button,
        "Start Live",
        tab | BS_PUSHBUTTON as u32,
        ID_LIVE,
        [12, 120, 120, 28],
    );
    control(
        hwnd,
        button,
        "Mute mic",
        tab | BS_PUSHBUTTON as u32,
        ID_LIVE_MUTE,
        [136, 120, 92, 28],
    );
    control(hwnd, label, "Live off", 0, ID_LIVE_STATE, [234, 125, 182, 20]);
    control(
        hwnd,
        label,
        "Talk while it watches and acts.",
        0,
        ID_LIVE_TEXT,
        [12, 152, 404, 38],
    );
    control(
        hwnd,
        edit,
        "",
        tab | WS_BORDER.0 | ES_AUTOHSCROLL as u32,
        ID_TASK,
        [12, 196, 404, 26],
    );
    control(
        hwnd,
        button,
        "Send",
        tab | BS_DEFPUSHBUTTON as u32,
        ID_SEND,
        [12, 230, 90, 30],
    );
    control(
        hwnd,
        button,
        "Stop",
        tab | BS_PUSHBUTTON as u32,
        ID_STOP,
        [108, 230, 90, 30],
    );
    control(
        hwnd,
        button,
        "",
        tab | BS_PUSHBUTTON as u32,
        ID_PTT,
        [204, 230, 212, 30],
    );
    control(hwnd, label, "", 0, ID_REPLY, [12, 268, 404, 46]);
    control(
        hwnd,
        edit,
        "",
        WS_BORDER.0 | WS_VSCROLL.0 | (ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL) as u32,
        ID_LOG,
        [12, 320, 404, 312],
    );
    Ok(hwnd)
}

fn show(hwnd: HWND) {
    // SAFETY: our own window.
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        if let Some(task) = item(hwnd, ID_TASK) {
            let _ = SetFocus(Some(task));
        }
    }
    // The HUD is shown only while the task window is shown.
    if with_app(|a| a.hwnd == hwnd).unwrap_or(false) {
        with_app(sync_hud);
    }
}

fn toggle(hwnd: HWND) {
    // SAFETY: our own window.
    if unsafe { IsWindowVisible(hwnd).as_bool() } {
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        with_app(sync_hud);
    } else {
        show(hwnd);
    }
}

fn tray(hwnd: HWND, action: windows::Win32::UI::Shell::NOTIFY_ICON_MESSAGE, tip: &str) {
    let mut data = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAY,
        // The app's small icon from the embedded .ico, or the stock icon when
        // Windows refused it.
        hIcon: {
            let tray = icon::icons().tray;
            if tray.0.is_null() { stock_icon() } else { tray }
        },
        ..Default::default()
    };
    for (slot, c) in data.szTip.iter_mut().take(127).zip(tip.encode_utf16()) {
        *slot = c;
    }
    // SAFETY: `data` is filled for our own window.
    unsafe {
        let _ = Shell_NotifyIconW(action, &data);
    }
}

fn log(app: &App, line: &str) {
    let hwnd = app.hwnd;
    // Keep the log bounded: drop it when it gets long.
    if let Some(h) = item(hwnd, ID_LOG)
        // SAFETY: a child of our own window.
        && unsafe { GetWindowTextLengthW(h) } > LOG_LIMIT
    {
        set_text(hwnd, ID_LOG, "");
    }
    send(hwnd, ID_LOG, EM_SETSEL, usize::MAX, -1);
    let t = wide(&format!("{line}\r\n"));
    send(hwnd, ID_LOG, EM_REPLACESEL, 0, t.as_ptr() as isize);
}

fn reply(app: &App, text: &str) {
    set_text(app.hwnd, ID_REPLY, text);
}

/// Bring every control in line with the state.
fn refresh(app: &mut App) {
    let hwnd = app.hwnd;
    let running = app.running.as_ref().map(|r| r.mode);
    let live_on = app.live.is_on();
    // The status line and the tray tooltip carry a persistent warning while
    // safety confirmations are off (the setting itself stays as the user set it).
    // Live is its own session: the status says Live while it is on.
    let state = if live_on {
        match running {
            Some(m) => format!("Live ({})", mode::label(m)),
            None => "Live".into(),
        }
    } else {
        status::readiness(&app.brain_status, running)
    };
    let mut headline = if app.settings.confirmations {
        format!("Freefall: {state}")
    } else {
        format!("Freefall: {state} - {}", status::CONFIRMATIONS_OFF)
    };
    // Drive selected with the remembered opt-in from Setup: say why no
    // typed-`drive` dialog appears (status line and tray tooltip alike).
    if let Some(note) = status::drive_note(app.mode, app.settings.allow_drive) {
        headline = format!("{headline} - {note}");
    }
    set_text(hwnd, ID_STATUS, &headline);
    let url = app
        .brain
        .as_ref()
        .map(|b| b.url.clone())
        .unwrap_or_else(|| app.settings.brain_url.clone());
    let private = app.settings.private_app.as_deref();
    let sharing = if running.is_some() {
        if live_on {
            let what = match private {
                Some(a) => format!("only the windows of {a} (Private mode)"),
                None => "your full screen".into(),
            };
            let to = match app.recipients.as_deref() {
                Some(r) => format!("the brain at {url}, which sends it and your voice to {r}"),
                None => format!("the brain at {url}"),
            };
            format!("Live is sharing {what} and your microphone with {to}. Esc twice or Stop ends Live.")
        } else {
            status::sharing(private, &url, app.recipients.as_deref())
        }
    } else {
        let what = private.map_or("your full screen".to_string(), |a| format!("only the windows of {a}"));
        format!("Not sharing. A task or Live shares {what} with the brain, after you accept who receives it.")
    };
    set_text(hwnd, ID_SHARING, &sharing);
    // The mode list's Drive entry follows the remembered opt-in.
    if app.combo_drive_allowed != app.settings.allow_drive {
        app.combo_drive_allowed = app.settings.allow_drive;
        if let Some(i) = MODES.iter().position(|m| *m == Mode::Drive) {
            send(hwnd, ID_MODE, CB_DELETEITEM, i, 0);
            let entry = wide(&format!(
                "{}: {}",
                mode::label(Mode::Drive),
                mode::hint_for(Mode::Drive, app.settings.allow_drive)
            ));
            send(hwnd, ID_MODE, CB_INSERTSTRING, i, entry.as_ptr() as isize);
        }
    }
    if let Some(i) = MODES.iter().position(|m| *m == app.mode) {
        send(hwnd, ID_MODE, CB_SETCURSEL, i, 0);
    }
    enable(hwnd, ID_SEND, running.is_none());
    enable(hwnd, ID_STOP, running.is_some() || live_on);
    enable(hwnd, ID_LIVE, app.brain.is_some() || live_on);
    set_text(hwnd, ID_LIVE, app.live.button());
    enable(hwnd, ID_LIVE_MUTE, live_on);
    set_text(hwnd, ID_LIVE_MUTE, if app.live.muted() { "Unmute" } else { "Mute mic" });
    set_text(hwnd, ID_LIVE_STATE, &app.live.headline());
    set_text(hwnd, ID_LIVE_TEXT, &app.live.body());
    set_text(hwnd, ID_PTT, &voice::label(&app.ptt.state, &app.settings.hotkey));
    tray(hwnd, NIM_MODIFY, &headline);
    sync_hud(app);
}

/// Bring the HUD in line with the app's real state. Called from `refresh`
/// (every UI-visible transition) and from the 100 ms HUD poll timer while a
/// speaker can end asynchronously. The HUD is hidden while the task window is
/// hidden (closed to the tray), after Stop, and whenever nothing is active.
fn sync_hud(app: &mut App) {
    if !app.live.is_on() {
        app.listening_only = false;
    }
    // SAFETY: query on the app's own window.
    let window_shown = unsafe { IsWindowVisible(app.hwnd).as_bool() };
    let live_phase = app.live.phase();
    let live_on = app.live.is_on();
    let live_active = live_on && matches!(live_phase, LivePhase::Live | LivePhase::Muted) && !app.stopping;
    let live_running = app.running.as_ref().is_some_and(Running::is_live);
    let task_running = !app.stopping
        && if live_running {
            live_on && live_phase == LivePhase::Connecting
        } else {
            app.running.is_some()
        };
    let ptt_listening = !app.stopping && matches!(app.ptt.state, voice::State::Listening);
    let live_speaking = live_active
        && (app.live_voice_playing.load(Ordering::SeqCst) || app.live.speaking() == Some(LiveSpeaker::Agent));
    let speaking = !app.stopping && app.speech.active();
    app.hud_model = HudModel {
        task_running,
        ptt_listening,
        live_active,
        live_muted: app.live.muted(),
        live_speaking,
        speaking,
        listening_only: app.listening_only,
    };
    let state = if window_shown {
        app.hud_model.state()
    } else {
        HudState::Hidden
    };
    let mut error = None;
    if let Some(h) = app.hud.as_mut() {
        h.set(state);
        error = h.last_error().map(str::to_string);
    }
    if let Some(e) = error
        && !app.hud_noted
    {
        app.hud_noted = true;
        log(app, &format!("hud: {e}"));
    }
    // Poll while a speaker can finish without an event: the Windows voice
    // worker ends on its own, and the Live speaker's flag changes on its
    // playback thread. Stop polling as soon as neither needs it.
    let need_poll = !app.stopping && (app.live.is_on() || app.speech.active());
    match (need_poll, app.hud_poll) {
        (true, false) => {
            // SAFETY: a timer on our own window.
            unsafe {
                SetTimer(Some(app.hwnd), TIMER_HUD_POLL, HUD_POLL_MS, None);
            }
            app.hud_poll = true;
        }
        (false, true) => {
            // SAFETY: our own timer.
            unsafe {
                let _ = KillTimer(Some(app.hwnd), TIMER_HUD_POLL);
            }
            app.hud_poll = false;
        }
        _ => {}
    }
}

fn register_hotkey(app: &mut App) {
    // SAFETY: our own window's hotkey.
    unsafe {
        let _ = UnregisterHotKey(Some(app.hwnd), HOTKEY_ID);
    }
    app.hotkey_ok = false;
    match hotkey::parse(&app.settings.hotkey) {
        Ok(k) => {
            // SAFETY: as above.
            let r = unsafe {
                RegisterHotKey(
                    Some(app.hwnd),
                    HOTKEY_ID,
                    HOT_KEY_MODIFIERS(k.modifiers) | MOD_NOREPEAT,
                    k.vk,
                )
            };
            match r {
                Ok(()) => app.hotkey_ok = true,
                Err(_) => log(
                    app,
                    &format!(
                        "hotkey {} is taken by another app; choose another in Settings",
                        app.settings.hotkey
                    ),
                ),
            }
        }
        Err(e) => log(app, &e),
    }
}

/// Start the brain (or find one) off the window thread.
fn start_brain(app: &mut App) {
    if app.running.is_some() {
        log(app, "the brain restarts after the running task");
        return;
    }
    // Stops a brain the app started before (new keys or settings).
    app.brain = None;
    app.brain_notes_shown = 0;
    app.brain_status = status::Brain::Starting;
    let tx = app.brain_tx.clone();
    let hwnd = app.hwnd.0 as isize;
    let s = app.settings.clone();
    let spawned = std::thread::Builder::new()
        .name("freefall-brain-start".into())
        .spawn(move || {
            let (keys, failed) = credentials::all(&CredentialManager);
            let env = settings::brain_env(&s, &keys);
            let mut result = crate::brain::start_or_attach(&s.brain_url, &s.brain_python, &env);
            if let Ok(b) = &mut result {
                b.notes.extend(failed.into_iter().map(|f| format!("key left out: {f}")));
            }
            let _ = tx.send(result);
            // SAFETY: wakes our own window from another thread.
            unsafe {
                let _ = PostMessageW(Some(hwnd_from(hwnd)), WM_BRAIN, WPARAM(0), LPARAM(0));
            }
        });
    if let Err(e) = spawned {
        app.brain_status = status::Brain::Off(format!("cannot start the brain: {e}"));
    }
}

fn on_brain(app: &mut App) {
    while let Ok(result) = app.brain_rx.try_recv() {
        match result {
            Ok(b) => {
                for n in &b.notes {
                    log(app, &format!("brain: {n}"));
                }
                app.brain_status = b.status();
                app.brain = Some(b);
            }
            Err(e) => {
                log(app, &format!("brain: {e}"));
                app.brain_status = status::Brain::Off(first_line(&e));
            }
        }
    }
    refresh(app);
}

/// The brain's notes, and whether it is still there.
fn watch_brain(app: &mut App) {
    let Some(b) = app.brain.as_mut() else { return };
    let notes = b.brain_notes();
    let exited = b.exited();
    for n in notes.iter().skip(app.brain_notes_shown) {
        log(app, &format!("brain: {n}"));
    }
    app.brain_notes_shown = notes.len();
    if let Some(why) = exited {
        log(app, &why);
        app.brain = None;
        app.brain_status =
            status::Brain::Off("the brain stopped; see the log, then Settings > Save to start it".into());
        refresh(app);
    }
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or_default().to_string()
}

/// The request for the selected mode, as typed text or as a spoken task.
fn request(app: &App, kind: session::RequestKind, text: String) -> session::Request {
    let b = app.brain.as_ref().expect("the caller checked the brain first");
    session::Request {
        brain_url: b.url.clone(),
        owner_token: b.owner_token.clone(),
        mode: app.mode,
        kind,
        text,
        private_app: app.settings.private_app.clone(),
        seconds: app.settings.task_seconds,
        fake: app.options.fake,
        consent_file: consent::default_path(),
        confirmations: app.settings.confirmations,
        allow_drive: app.settings.allow_drive,
        overlay: app.overlay.is_some(),
        live_provider: None,
        speak: false,
        live: freefall_client_core::live::LiveControls::new(),
        live_voice: None,
    }
}

/// The request for Live mode: its own voice + screen session, until stopped
/// (`seconds: 0`), in the selected mode. In Drive, Live asks for the typed
/// word per start unless `allow_drive` was remembered from Setup; the app's
/// question/answer layer answers it there. "Speak replies" decides whether
/// the Live model's voice plays.
fn live_request(app: &App, provider: String) -> session::Request {
    let b = app.brain.as_ref().expect("the caller checked the brain first");
    session::Request {
        brain_url: b.url.clone(),
        owner_token: b.owner_token.clone(),
        mode: app.mode,
        kind: session::RequestKind::Live,
        text: String::new(),
        private_app: app.settings.private_app.clone(),
        seconds: 0,
        fake: app.options.fake,
        consent_file: consent::default_path(),
        confirmations: app.settings.confirmations,
        allow_drive: app.settings.allow_drive,
        overlay: app.overlay.is_some(),
        live_provider: Some(provider),
        speak: app.settings.speak_replies,
        live: freefall_client_core::live::LiveControls::new(),
        live_voice: Some(Arc::clone(&app.live_voice_playing)),
    }
}

/// Start a session on its worker thread, with the dialogs and the
/// notification that wakes this window.
fn start_session(app: &App, req: session::Request) -> Result<Running, String> {
    let prepare = if app.options.fake {
        session::fake_prepare()
    } else {
        session::windows_prepare()
    };
    let hwnd = app.hwnd.0 as isize;
    let notify: session::Notify = Arc::new(move || {
        // SAFETY: wakes our own window from the worker thread.
        unsafe {
            let _ = PostMessageW(Some(hwnd_from(hwnd)), WM_WORKER, WPARAM(0), LPARAM(0));
        }
    });
    session::start(req, prepare, Box::new(ask), app.events_tx.clone(), notify)
}

/// Why no task can start now: one is running, or there is no brain.
fn cannot_start(app: &App) -> Option<String> {
    if app.running.is_some() {
        return Some(if app.live.is_on() {
            "Live is on. Stop Live first.".into()
        } else {
            "A task is running. Stop it first.".into()
        });
    }
    if app.brain.is_none() {
        return Some(format!("No brain yet: {}", status::readiness(&app.brain_status, None)));
    }
    None
}

/// The task field's text, sent as a typed task.
fn send_task(app: &mut App) {
    if app.running.is_some() {
        let why = if app.live.is_on() {
            "Live is on. Stop Live first."
        } else {
            "A task is running. Stop it first."
        };
        reply(app, why);
        return;
    }
    let text = get_text(app.hwnd, ID_TASK).trim().to_string();
    if text.is_empty() {
        reply(app, "Type a task first.");
        return;
    }
    if let Some(why) = cannot_start(app) {
        reply(app, &why);
        return;
    }
    app.stopping = false;
    let req = request(app, session::RequestKind::Text, text.clone());
    match start_session(app, req) {
        Ok(r) => {
            log(app, &format!("> {text} ({})", mode::label(app.mode)));
            reply(app, "Working...");
            set_text(app.hwnd, ID_TASK, "");
            app.recipients = None;
            app.running = Some(r);
            // A Guide task gets the overlay at once (empty and click-through
            // until the brain draws); other modes only show it if a drawing
            // actually arrives.
            app.clear_overlay();
            if app.mode == Mode::Guide {
                app.show_overlay();
            }
        }
        Err(e) => reply(app, &e),
    }
    refresh(app);
}

fn on_worker(app: &mut App) {
    while let Ok(e) = app.events_rx.try_recv() {
        match e {
            Event::Line(line) => {
                if let Some(r) = status::recipients(&line) {
                    app.recipients = Some(r);
                }
                // A spoken task's lines: the runner says when the microphone
                // really opened, and what the brain heard.
                if line == runner::LISTENING {
                    app.ptt.listening();
                } else if let Some(heard) = status::heard(&line) {
                    app.ptt.heard(heard);
                }
                if let Some(said) = status::said(&line) {
                    reply(app, said);
                    // Spoken replies: only `say:` replies are ever spoken, and
                    // never over a running Live session (its voice plays there).
                    if !app.live.is_on() {
                        app.speech.speak(said);
                    }
                    if let Some(why) = app.speech.unavailable()
                        && !app.speech_noted
                    {
                        app.speech_noted = true;
                        log(app, &format!("speech: {why}"));
                    }
                }
                log(app, &line);
            }
            Event::Confirm { request, reply, since } => app.open_confirm(request, reply, since),
            Event::Draw(update) => app.on_draw(update),
            Event::Live(update) => {
                // The app only mirrors the brain's "listening only" mode for
                // the HUD, from the user's final transcript; the brain
                // enforces it (no tools, no voice, transcripts keep flowing).
                if let LiveUpdate::Transcript(t) = &update
                    && t.role == LiveSpeaker::User
                    && t.is_final == Some(true)
                    && let Some(cmd) = crate::live::listen_only_command(&t.text)
                {
                    let on = cmd == crate::live::ListenOnlyCommand::On;
                    if app.listening_only != on {
                        app.listening_only = on;
                        log(
                            app,
                            if on {
                                "live: listening only on (transcribing only; say \"stop listening only\" to resume)"
                            } else {
                                "live: listening only off"
                            },
                        );
                    }
                }
                app.live.apply(&update);
            }
            Event::Finished { mode: m, result } => {
                // A dialog still open when the task is over (the worker's own
                // countdown ran out, or Stop) says no and closes.
                app.deny_confirm();
                app.stopping = false;
                let was_live = app.running.as_ref().is_some_and(Running::is_live);
                app.running = None;
                // Drive falls back to Dry-run after a run unless the opt-in was
                // remembered from Setup; then Drive stays selected.
                app.mode = mode::after_run_allowed(m, app.settings.allow_drive);
                // The task ended (done, stopped or failed): the drawings go.
                app.clear_overlay();
                let ours = app.brain.as_ref().is_some_and(|b| b.owner_token.is_some());
                match result {
                    Ok(()) => {
                        log(app, "task ended");
                        app.ptt.finish(None);
                        if was_live {
                            app.live.finished(None);
                            reply(app, "Live stopped.");
                        }
                    }
                    Err(e) => {
                        let e = if ours { e } else { freefall_windows::explain(e) };
                        log(app, &format!("error: {e}"));
                        if was_live {
                            app.live.finished(Some(&first_line(&e)));
                            reply(app, &format!("Live: {}", first_line(&e)));
                        } else {
                            reply(app, &format!("Error: {}", first_line(&e)));
                        }
                        // A failed spoken task shows why in the button until
                        // the next press (or Stop).
                        app.ptt.finish(Some(&first_line(&e)));
                    }
                }
                if m == Mode::Drive {
                    if app.settings.allow_drive {
                        log(
                            app,
                            "Drive ended; Drive stays selected (allowed - you typed drive once in Setup)",
                        );
                    } else {
                        log(
                            app,
                            "Drive ended; the next task is Dry-run unless you choose Drive again",
                        );
                    }
                }
            }
        }
    }
    refresh(app);
}

/// A consent question from the running task, on the worker thread.
fn ask(kind: Ask, question: &str) -> Option<String> {
    let text = mode::dialog_text(question);
    match kind {
        Ask::Recipients => {
            let yes = message(
                None,
                &format!("{text}\n\nAccept and send the screen?"),
                "Freefall: who receives your screen",
                MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2 | MB_TOPMOST | MB_SETFOREGROUND,
            );
            mode::answer(kind, yes, "")
        }
        Ask::Drive => {
            let (ok, typed) = prompt_drive(&text);
            mode::answer(kind, ok, &typed)
        }
    }
}

/// Why Live cannot start now, checked before anything is sent: the offered
/// provider, a saved key for the brain the app started, and voice kept local.
/// A missing key or a refused provider leaves Live off and says why.
fn live_preflight(app: &App) -> Result<String, String> {
    let ours = app.brain.as_ref().is_some_and(|b| b.owner_token.is_some());
    let fake = app.options.fake;
    crate::live::preflight(
        &app.settings.live_provider,
        &app.settings.stt,
        ours,
        fake,
        |name| matches!(CredentialManager.get(name), Ok(Some(key)) if !key.is_empty()),
    )
}

/// Live turned on: its own session (voice + screen) on the worker thread, in
/// the selected mode. Off by default; nothing opens before the checks pass.
fn start_live(app: &mut App) {
    if app.live.is_on() {
        return;
    }
    if let Some(why) = cannot_start(app) {
        reply(app, &why);
        refresh(app);
        return;
    }
    let spec = match live_preflight(app) {
        Ok(spec) => spec,
        Err(why) => {
            app.live.refuse(&why);
            reply(app, &format!("Live: {why}"));
            log(app, &format!("live: {why}"));
            refresh(app);
            return;
        }
    };
    app.stopping = false;
    app.listening_only = false;
    app.live_voice_playing.store(false, Ordering::SeqCst);
    let req = live_request(app, spec.clone());
    // A spoken reply in progress gives way to Live.
    app.speech.stop();
    app.live.start();
    match start_session(app, req) {
        Ok(r) => {
            log(app, &format!("> (live {spec}) ({})", mode::label(app.mode)));
            reply(app, "Live: connecting...");
            app.recipients = None;
            app.running = Some(r);
            app.clear_overlay();
            if app.mode == Mode::Guide {
                app.show_overlay();
            }
            // Live runs in the background: get the task window out of the way
            // when it was on screen. The floating HUD shows Listening /
            // Proceeding / Speaking; the tray "Show Freefall" or the taskbar
            // brings the window back.
            // SAFETY: queries and minimises our own window.
            unsafe {
                if IsWindowVisible(app.hwnd).as_bool() {
                    let _ = ShowWindow(app.hwnd, SW_MINIMIZE);
                }
            }
        }
        Err(e) => {
            app.live.refuse(&e);
            reply(app, &format!("Live: {e}"));
            log(app, &format!("error: {e}"));
        }
    }
    refresh(app);
}

/// End Live now: the toggle, a mode change or the window closing. The worker
/// closes the microphone and speaker and sends `live.stop`.
fn end_live(app: &mut App, why: &str) {
    if !app.live.is_on() {
        return;
    }
    app.live.stop();
    if let Some(r) = &app.running
        && r.is_live()
    {
        r.stop();
        log(app, why);
    }
    refresh(app);
}

/// The Live toggle (window button or tray item).
fn toggle_live(app: &mut App) {
    if app.live.is_on() {
        app.live.stop();
        if let Some(r) = &app.running
            && r.is_live()
        {
            r.stop();
        }
        log(app, "Live stopped");
        reply(app, "Live stopped.");
        refresh(app);
    } else {
        start_live(app);
    }
}

/// The Mute button: pause or resume microphone audio of a running Live
/// session (the session stays on, the agent's voice keeps playing).
fn toggle_mute(app: &mut App) {
    if !app.live.is_on() {
        return;
    }
    let muted = !app.live.muted();
    app.live.set_muted(muted);
    if let Some(r) = &app.running
        && r.is_live()
    {
        r.set_muted(muted);
    }
    reply(
        app,
        if muted {
            "Live: microphone muted."
        } else {
            "Live: listening."
        },
    );
    refresh(app);
}

fn select_mode(app: &mut App, requested: Mode) {
    match mode::select(app.mode, requested, Source::Menu)
        .and_then(|m| mode::available(m, app.settings.private_app.as_deref()).map(|()| m))
    {
        Ok(m) => {
            if m != app.mode {
                // Moving away from the mode the drawings belong to clears
                // them, and Live ends (it is restarted in the new mode only
                // when the user turns it on again).
                app.clear_overlay();
                if app.live.is_on() {
                    app.live.stop();
                    if let Some(r) = &app.running
                        && r.is_live()
                    {
                        r.stop();
                        log(app, "Live stopped: the mode changed");
                    }
                }
            }
            app.mode = m;
            if m == Mode::Drive {
                if app.settings.allow_drive {
                    reply(
                        app,
                        "Drive: allowed - you typed drive once in Setup. Tasks and Live run without asking again; \
                         switch modes anytime or turn Allow Drive off in Run setup again or Settings.",
                    );
                } else {
                    reply(
                        app,
                        "Drive: each task asks you to type drive first. Drive is never kept after the task.",
                    );
                }
            }
        }
        Err(e) => reply(app, &e),
    }
    refresh(app);
}

fn stop(app: &mut App) {
    // Stop during a confirmation says no at once, so the waiting task goes on
    // and sees the stop instead of sitting until the countdown runs out.
    app.deny_confirm();
    // Stop removes every drawing at once (the worker's clear follows).
    app.clear_overlay();
    if let Some(r) = &app.running {
        // Running::stop also signals the spoken task's Enter wait, so the
        // worker never stays blocked when the button is still held.
        r.stop();
        log(app, "Stop pressed: stopping everything");
    }
    if app.ptt_release.take().is_some() {
        // SAFETY: our own timer.
        unsafe {
            let _ = KillTimer(Some(app.hwnd), TIMER_PTT);
        }
    }
    app.stopping = true;
    app.ptt.cancel();
    app.speech.stop();
    // Stop (window or tray) ends Live too: the speaker is flushed at once,
    // the microphone and speaker close and the brain gets live.stop.
    if app.live.is_on() {
        app.live.stop();
        log(app, "Live stopped: Stop pressed");
    }
    refresh(app);
}

/// Push to talk pressed: start a spoken task on the worker if none runs.
/// The hold starts in "Starting..." and becomes "Listening..." only when the
/// worker reports the runner's listening line (after any consent dialogs and
/// the first frame). The mode stays as selected: voice never selects Drive,
/// and in Drive the runner still asks for the typed word in its dialog.
fn ptt_press(app: &mut App, release: u32) {
    // The talk shortcut and button silence a spoken reply at once.
    app.speech.stop();
    if app.ptt.active() {
        return; // autorepeat or a second press during the same hold
    }
    if let Some(why) = cannot_start(app) {
        reply(app, &why);
        refresh(app);
        return;
    }
    app.stopping = false;
    let req = request(app, session::RequestKind::Voice, String::new());
    app.ptt.press();
    match start_session(app, req) {
        Ok(r) => {
            log(app, &format!("> (voice) ({})", mode::label(app.mode)));
            reply(app, "Starting...");
            app.recipients = None;
            app.running = Some(r);
            app.ptt_release = Some(release);
            app.clear_overlay();
            if app.mode == Mode::Guide {
                app.show_overlay();
            }
            // SAFETY: a timer on our own window.
            unsafe { SetTimer(Some(app.hwnd), TIMER_PTT, 40, None) };
        }
        Err(e) => {
            app.ptt.fail(first_line(&e));
            reply(app, &e);
        }
    }
    refresh(app);
}

/// Push to talk released: let the recording finish. If the runner is still
/// in its consent dialogs or connecting, the release is remembered: the
/// recording stops as soon as the runner reaches its wait and never goes
/// back to Listening.
fn ptt_release(app: &mut App) {
    app.ptt_release = None;
    // SAFETY: our own timer.
    unsafe {
        let _ = KillTimer(Some(app.hwnd), TIMER_PTT);
    }
    if app.ptt.release()
        && let Some(r) = &app.running
    {
        r.release();
    }
    refresh(app);
}

fn ptt_poll(app: &mut App) {
    let Some(vk) = app.ptt_release else {
        // SAFETY: our own timer.
        unsafe {
            let _ = KillTimer(Some(app.hwnd), TIMER_PTT);
        }
        return;
    };
    // SAFETY: reads the key state.
    let down = unsafe { GetAsyncKeyState(vk as i32) } as u16 & 0x8000 != 0;
    if down {
        return;
    }
    ptt_release(app);
}

/// Quit always confirms; a running task is stopped first.
fn quit(hwnd: HWND) {
    let running = with_app(|a| a.running.is_some()).unwrap_or(false);
    let question = if running {
        "A task or Live is running. Stop it and quit Freefall? Its microphone and speaker close and the brain \
         Freefall started stops too."
    } else {
        "Quit Freefall? The brain Freefall started stops too."
    };
    if !message(
        Some(hwnd),
        question,
        "Quit Freefall",
        MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2,
    ) {
        return;
    }
    // A confirmation still open says no and closes, so the worker is never
    // left waiting for an answer while quit waits for it.
    let running = with_app(|a| {
        a.deny_confirm();
        a.running.take()
    })
    .flatten();
    if let Some(r) = running {
        r.stop_and_wait(Duration::from_secs(5));
    }
    with_app(App::clear_overlay);
    tray(hwnd, NIM_DELETE, "");
    // Drop the brain (it stops) and the rest of the state.
    APP.with(|cell| drop(cell.borrow_mut().take()));
    let settings = SETTINGS_HWND.with(Cell::get);
    // SAFETY: our own windows.
    unsafe {
        if settings != 0 {
            let _ = DestroyWindow(hwnd_from(settings));
        }
        let _ = DestroyWindow(hwnd);
        PostQuitMessage(0);
    }
}

fn tray_menu(hwnd: HWND) {
    let Some((current, running, live_on, allow_drive)) =
        with_app(|a| (a.mode, a.running.is_some(), a.live.is_on(), a.settings.allow_drive))
    else {
        return;
    };
    // SAFETY: a popup menu owned here and destroyed below.
    let chosen = unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(menu, MF_STRING, MENU_SHOW, w!("Show Freefall"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        for (i, m) in MODES.iter().enumerate() {
            let label = match (*m, allow_drive) {
                (Mode::Drive, true) => wide("Drive (allowed - typed once in Setup)"),
                (Mode::Drive, false) => wide("Drive (type drive before each task)"),
                _ => wide(mode::label(*m)),
            };
            let flags = if *m == current {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING
            };
            let _ = AppendMenuW(menu, flags, MENU_MODE + i, PCWSTR(label.as_ptr()));
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        // Live: a toggle (checked while Live is on).
        let live_label = wide(if live_on { "Live: on (Stop Live)" } else { "Live" });
        let live_flags = if live_on { MF_STRING | MF_CHECKED } else { MF_STRING };
        let _ = AppendMenuW(menu, live_flags, MENU_LIVE, PCWSTR(live_label.as_ptr()));
        let stop_flags = if running || live_on {
            MF_STRING
        } else {
            MF_STRING | MF_GRAYED
        };
        let _ = AppendMenuW(menu, stop_flags, MENU_STOP, w!("Stop"));
        let _ = AppendMenuW(menu, MF_STRING, MENU_SETTINGS, w!("Settings..."));
        let setup_label = wide(setup::RUN_AGAIN);
        let _ = AppendMenuW(menu, MF_STRING, MENU_SETUP, PCWSTR(setup_label.as_ptr()));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, MENU_QUIT, w!("Quit"));
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let chosen = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
            pt.x,
            pt.y,
            None,
            hwnd,
            None,
        )
        .0 as usize;
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        chosen
    };
    match chosen {
        MENU_SHOW => show(hwnd),
        MENU_LIVE => {
            with_app(toggle_live);
        }
        MENU_STOP => {
            with_app(stop);
        }
        MENU_SETTINGS => open_settings(),
        MENU_SETUP => run_setup(hwnd),
        MENU_QUIT => quit(hwnd),
        c if (MENU_MODE..MENU_MODE + MODES.len()).contains(&c) => {
            with_app(|a| select_mode(a, MODES[c - MENU_MODE]));
        }
        _ => {}
    }
}

extern "system" fn main_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let low = (wparam.0 & 0xFFFF) as i32;
    let high = ((wparam.0 >> 16) & 0xFFFF) as u32;
    match msg {
        WM_TRAY => {
            match (lparam.0 & 0xFFFF) as u32 {
                WM_LBUTTONUP => toggle(hwnd),
                WM_RBUTTONUP => tray_menu(hwnd),
                _ => {}
            }
            LRESULT(0)
        }
        WM_WORKER => {
            with_app(on_worker);
            LRESULT(0)
        }
        WM_BRAIN => {
            with_app(on_brain);
            LRESULT(0)
        }
        WM_SHOW_APP => {
            show(hwnd);
            LRESULT(0)
        }
        WM_STT => {
            with_app(on_stt);
            LRESULT(0)
        }
        WM_HOTKEY if wparam.0 as i32 == HOTKEY_ID => {
            with_app(|a| {
                if let Ok(k) = hotkey::parse(&a.settings.hotkey) {
                    ptt_press(a, k.vk);
                }
            });
            LRESULT(0)
        }
        WM_TIMER => {
            match wparam.0 {
                TIMER_PTT => {
                    with_app(ptt_poll);
                }
                TIMER_BRAIN => {
                    with_app(watch_brain);
                }
                TIMER_HUD_POLL => {
                    with_app(sync_hud);
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_PARENTNOTIFY if low as u32 == WM_LBUTTONDOWN => {
            // The push-to-talk button held with the mouse.
            let pt = POINT {
                x: (lparam.0 & 0xFFFF) as i16 as i32,
                y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
            };
            // SAFETY: hit-tests our own window.
            let hit = unsafe { ChildWindowFromPoint(hwnd, pt) };
            if item(hwnd, ID_PTT) == Some(hit) {
                with_app(|a| ptt_press(a, VK_LBUTTON));
            }
            // SAFETY: default handling.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_COMMAND => {
            match (low, high) {
                (ID_SEND, _) => {
                    with_app(send_task);
                }
                (ID_HIDE, _) => {
                    // SAFETY: our own window.
                    unsafe {
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    }
                    with_app(sync_hud);
                }
                (ID_STOP, BN_CLICKED) => {
                    with_app(stop);
                }
                (ID_LIVE, BN_CLICKED) => {
                    with_app(toggle_live);
                }
                (ID_LIVE_MUTE, BN_CLICKED) => {
                    with_app(toggle_mute);
                }
                (ID_SETTINGS, BN_CLICKED) => open_settings(),
                (ID_MODE, CBN_SELCHANGE) => {
                    let i = send(hwnd, ID_MODE, CB_GETCURSEL, 0, 0);
                    if let Some(m) = usize::try_from(i).ok().and_then(|i| MODES.get(i)) {
                        let m = *m;
                        with_app(|a| select_mode(a, m));
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            // Closing the window hides it; Quit is in the tray menu. Live
            // ends (microphone and speaker close) and the overlay goes with it.
            with_app(|a| {
                end_live(a, "Live stopped: the window closed");
                a.clear_overlay();
            });
            // SAFETY: our own window.
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            with_app(sync_hud);
            LRESULT(0)
        }
        _ => {
            let recreated = TASKBAR_CREATED.with(Cell::get);
            if recreated != 0 && msg == recreated {
                tray(hwnd, NIM_ADD, "Freefall");
                with_app(refresh);
            }
            // SAFETY: default handling for everything else.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

// ---------------------------------------------------------------- settings

/// Where to open a `width` x `height` window: centered in the work area (the
/// screen without the taskbar), never off its top-left corner.
fn centered(width: i32, height: i32) -> (i32, i32) {
    // SAFETY: reads the work area; out stays zero when the call fails.
    let mut area = RECT::default();
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut area as *mut RECT as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_ok()
    };
    if !ok || area.right <= area.left || area.bottom <= area.top {
        return (100, 100);
    }
    (
        (area.left + ((area.right - area.left) - width).max(0) / 2).max(area.left),
        (area.top + ((area.bottom - area.top) - height).max(0) / 2).max(area.top),
    )
}

fn open_settings() {
    let existing = SETTINGS_HWND.with(Cell::get);
    if existing != 0 {
        show(hwnd_from(existing));
        return;
    }
    if register_class(SETTINGS_CLASS, Some(settings_proc)).is_err() {
        return;
    }
    // Two columns: the brain, keys and privacy on the left; speech on the
    // right, with the four local speech models.
    let (width, height) = (960, 790);
    let (x, y) = centered(width, height);
    // SAFETY: a top-level window of our own class.
    let Ok(hwnd) = (unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST,
            SETTINGS_CLASS,
            w!("Freefall Settings"),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
            x,
            y,
            width,
            height,
            None,
            None,
            None,
            None,
        )
    }) else {
        return;
    };
    icon::apply_window_icons(hwnd);
    SETTINGS_HWND.with(|c| c.set(hwnd.0 as isize));
    let (edit, button, label) = (w!("EDIT"), w!("BUTTON"), w!("STATIC"));
    let tab = WS_TABSTOP.0;
    let field = tab | WS_BORDER.0 | ES_AUTOHSCROLL as u32;
    let mut y = 12;
    let row = |y: &mut i32, text: &str, h: i32| {
        control(hwnd, label, text, 0, 0, [12, *y + 3, 150, 20]);
        let top = *y;
        *y += h + 8;
        top
    };
    let top = row(&mut y, "Planner (provider:model)", 24);
    control(hwnd, edit, "", field, ID_PROVIDER, [166, top, 306, 24]);
    let top = row(&mut y, "API key name", 24);
    control(
        hwnd,
        w!("COMBOBOX"),
        "",
        tab | CBS_DROPDOWNLIST as u32 | WS_VSCROLL.0,
        ID_KEY_NAME,
        [166, top, 306, 220],
    );
    for name in KEY_NAMES {
        combo_add(hwnd, ID_KEY_NAME, name);
    }
    let top = row(&mut y, "API key", 24);
    control(hwnd, edit, "", field | ES_PASSWORD as u32, ID_KEY, [166, top, 306, 24]);
    let top = row(&mut y, "", 26);
    control(
        hwnd,
        button,
        "Save key",
        tab | BS_PUSHBUTTON as u32,
        ID_KEY_SAVE,
        [166, top, 100, 26],
    );
    control(
        hwnd,
        button,
        "Remove key",
        tab | BS_PUSHBUTTON as u32,
        ID_KEY_REMOVE,
        [272, top, 100, 26],
    );
    control(hwnd, label, "", 0, ID_KEY_STATUS, [12, y, 460, 52]);
    y += 58;
    let top = row(&mut y, "Speech-to-text", 24);
    control(
        hwnd,
        w!("COMBOBOX"),
        "",
        tab | CBS_DROPDOWN as u32 | WS_VSCROLL.0,
        ID_STT,
        [166, top, 306, 200],
    );
    for c in STT_CHOICES.iter().filter(|c| !c.is_empty()) {
        combo_add(hwnd, ID_STT, c);
    }
    control(
        hwnd,
        label,
        "Empty: the brain's own setting.",
        0,
        0,
        [166, y - 4, 306, 18],
    );
    y += 18;
    control(
        hwnd,
        button,
        "Safety confirmations (ask before send, delete, pay, credentials)",
        tab | BS_AUTOCHECKBOX as u32,
        ID_CONFIRM,
        [12, y, 460, 22],
    );
    y += 24;
    // Persistent warning while the checkbox is off (and stays off as saved).
    control(hwnd, label, "", 0, ID_CONFIRM_WARN, [12, y, 460, 32]);
    y += 34;
    // Allow Drive mode: remembered from Setup (or typed once here). Turning it
    // off brings back the typed-`drive` prompt before every Drive task.
    control(
        hwnd,
        button,
        "Allow Drive mode (type drive once; Drive tasks then run without asking again)",
        tab | BS_AUTOCHECKBOX as u32,
        ID_ALLOW_DRIVE,
        [12, y, 460, 22],
    );
    y += 24;
    control(
        hwnd,
        label,
        "Type drive to allow it (once):",
        0,
        0,
        [12, y + 3, 150, 20],
    );
    control(hwnd, edit, "", field, ID_ALLOW_DRIVE_WORD, [166, y, 306, 24]);
    y += 32;
    control(
        hwnd,
        button,
        "Launch Freefall at login",
        tab | BS_AUTOCHECKBOX as u32,
        ID_LOGIN,
        [12, y, 460, 22],
    );
    y += 26;
    control(
        hwnd,
        button,
        "Speak replies (Windows built-in voice)",
        tab | BS_AUTOCHECKBOX as u32,
        ID_SPEAK,
        [12, y, 460, 22],
    );
    y += 30;
    control(
        hwnd,
        button,
        "Share the full screen",
        tab | WS_GROUP.0 | BS_AUTORADIOBUTTON as u32,
        ID_FULL,
        [12, y, 460, 22],
    );
    y += 24;
    control(
        hwnd,
        button,
        "Private: share only this app",
        BS_AUTORADIOBUTTON as u32,
        ID_PRIVATE,
        [12, y, 200, 22],
    );
    control(hwnd, edit, "", field | WS_GROUP.0, ID_PRIVATE_APP, [216, y, 256, 24]);
    y += 34;
    let top = row(&mut y, "Hold-to-talk hotkey", 24);
    control(hwnd, edit, "", field, ID_HOTKEY, [166, top, 306, 24]);
    let top = row(&mut y, "Brain address", 24);
    control(hwnd, edit, "", field, ID_BRAIN_URL, [166, top, 306, 24]);
    let top = row(&mut y, "Brain Python (optional)", 24);
    control(hwnd, edit, "", field, ID_BRAIN_PYTHON, [166, top, 306, 24]);
    let top = row(&mut y, "Live provider (optional)", 24);
    control(hwnd, edit, "", field, ID_LIVE_PROVIDER, [166, top, 306, 24]);
    control(
        hwnd,
        label,
        "Empty: gemini-live:gemini-live-1 (needs GEMINI_API_KEY). Or openai-realtime:<model> (OPENAI_API_KEY).",
        0,
        0,
        [166, y - 4, 306, 30],
    );
    y += 28;
    control(
        hwnd,
        button,
        setup::RUN_AGAIN,
        tab | BS_PUSHBUTTON as u32,
        ID_SETUP_AGAIN,
        [12, y, 160, 30],
    );
    control(
        hwnd,
        button,
        "Save",
        tab | BS_DEFPUSHBUTTON as u32,
        ID_SAVE,
        [266, y, 100, 30],
    );
    control(
        hwnd,
        button,
        "Close",
        tab | BS_PUSHBUTTON as u32,
        IDCANCEL.0,
        [372, y, 100, 30],
    );
    control(hwnd, label, "", 0, ID_SETTINGS_NOTE, [12, y + 36, 460, 40]);

    // Right column: speech. The current speech-to-text value (the stt
    // setting, handed to the brain as FREEFALL_STT) and the four local models
    // the brain can download, remove and run on this PC.
    let (x0, w) = (500, 428);
    control(
        hwnd,
        label,
        "Local speech models (on this PC, no key)",
        0,
        0,
        [x0, 14, w, 20],
    );
    control(hwnd, label, "", 0, ID_STT_CURRENT, [x0, 38, w, 34]);
    control(hwnd, label, "", 0, ID_STT_STATE, [x0, 76, w, 52]);
    for (i, m) in stt::MODELS.iter().enumerate() {
        let top = 134 + i as i32 * 28;
        let i = i as i32;
        control(hwnd, label, m.spec, 0, ID_MODEL_STATE + i, [x0, top + 4, 200, 18]);
        control(
            hwnd,
            button,
            "Install",
            tab | BS_PUSHBUTTON as u32,
            ID_MODEL_INSTALL + i,
            [x0 + 204, top, 72, 24],
        );
        control(
            hwnd,
            button,
            "Remove",
            tab | BS_PUSHBUTTON as u32,
            ID_MODEL_REMOVE + i,
            [x0 + 280, top, 72, 24],
        );
        control(
            hwnd,
            button,
            "Use",
            tab | BS_PUSHBUTTON as u32,
            ID_MODEL_USE + i,
            [x0 + 356, top, 72, 24],
        );
    }
    control(hwnd, label, "", 0, ID_STT_OP, [x0, 250, w, 40]);
    let downloads = stt::MODELS
        .iter()
        .map(|m| format!("{}: {}, {}.", m.spec, m.size, m.note))
        .collect::<Vec<_>>()
        .join(" ");
    control(
        hwnd,
        label,
        &format!(
            "Downloads: {downloads} Files come from Hugging Face, pinned by revision and checked by SHA-256. \
             The brain downloads them with the Python it runs on (the bundled brain, or Brain Python above). \
             Removing a model deletes its files."
        ),
        0,
        0,
        [x0, 298, w, 280],
    );
    with_app(|app| fill_settings(app, hwnd));
    show(hwnd);
    open_stt(hwnd);
}

fn fill_settings(app: &mut App, hwnd: HWND) {
    let s = &app.settings;
    set_text(hwnd, ID_PROVIDER, &s.provider);
    let key = settings::key_name(&s.provider).unwrap_or(KEY_NAMES[0]);
    if let Some(i) = KEY_NAMES.iter().position(|k| *k == key) {
        send(hwnd, ID_KEY_NAME, CB_SETCURSEL, i, 0);
    }
    set_text(hwnd, ID_STT, &s.stt);
    set_checked(hwnd, ID_CONFIRM, s.confirmations);
    confirm_warning(hwnd, s.confirmations);
    set_checked(hwnd, ID_ALLOW_DRIVE, s.allow_drive);
    set_text(hwnd, ID_ALLOW_DRIVE_WORD, "");
    enable(hwnd, ID_ALLOW_DRIVE_WORD, s.allow_drive);
    set_checked(hwnd, ID_LOGIN, s.launch_at_login);
    set_checked(hwnd, ID_SPEAK, s.speak_replies);
    set_checked(hwnd, ID_FULL, s.private_app.is_none());
    set_checked(hwnd, ID_PRIVATE, s.private_app.is_some());
    set_text(hwnd, ID_PRIVATE_APP, s.private_app.as_deref().unwrap_or_default());
    set_text(hwnd, ID_HOTKEY, &s.hotkey);
    set_text(hwnd, ID_BRAIN_URL, &s.brain_url);
    set_text(hwnd, ID_BRAIN_PYTHON, &s.brain_python);
    set_text(hwnd, ID_LIVE_PROVIDER, &s.live_provider);
    key_status(hwnd);
    refresh_stt_view(app, hwnd);
}

// ------------------------------------------------------- local speech models

/// The window that shows the speech controls: the Settings window when it is
/// open, else `fallback` (the task window, whose ids do not match, so updates
/// are no-ops). Does not touch the app state, so it is safe while it is borrowed.
fn stt_window(fallback: HWND) -> HWND {
    let settings = SETTINGS_HWND.with(Cell::get);
    if settings != 0 { hwnd_from(settings) } else { fallback }
}

/// Bring the speech controls in line with the saved stt setting, the cached
/// model status and the running (or finished) command.
fn refresh_stt_view(app: &App, hwnd: HWND) {
    set_text(hwnd, ID_STT_CURRENT, &stt::now_text(&app.settings.stt));
    set_text(hwnd, ID_STT_STATE, &stt::runtime_text(app.stt_status.as_ref()));
    let checked = app.stt_status.as_ref().and_then(|r| r.as_ref().ok());
    for i in 0..stt::MODELS.len() {
        set_text(hwnd, ID_MODEL_STATE + i as i32, &stt::model_label(i, checked));
        let [install, remove, use_] = stt::buttons(app.stt_ops.phase(), checked, &app.settings.stt, i);
        for (id, button) in [
            (ID_MODEL_INSTALL + i as i32, install),
            (ID_MODEL_REMOVE + i as i32, remove),
            (ID_MODEL_USE + i as i32, use_),
        ] {
            set_text(hwnd, id, &button.label);
            enable(hwnd, id, button.enabled);
        }
    }
    set_text(hwnd, ID_STT_OP, app.stt_ops.label().as_deref().unwrap_or_default());
}

/// Start `request` on its worker thread: the guard refuses a second command
/// while one runs. The worker resolves the same brain Python the app starts
/// the brain with, runs the CLI with no console window and reports back
/// through the channel and `WM_STT`. Runs no process on the window thread.
fn start_stt(app: &mut App, request: stt::Request) -> Result<(), String> {
    app.stt_ops.begin(request)?;
    let tx = app.stt_tx.clone();
    let hwnd = app.hwnd.0 as isize;
    let python_setting = app.settings.brain_python.clone();
    let spawned = std::thread::Builder::new()
        .name("freefall-speech-model".into())
        .spawn(move || {
            let wake = |tx: &Sender<SttMsg>, msg: SttMsg| {
                let _ = tx.send(msg);
                // SAFETY: wakes our own window from the worker thread.
                unsafe {
                    let _ = PostMessageW(Some(hwnd_from(hwnd)), WM_STT, WPARAM(0), LPARAM(0));
                }
            };
            let progress = |percent| wake(&tx, SttMsg::Progress(percent));
            let done = stt::run(request, &python_setting, &progress);
            wake(&tx, SttMsg::Done(done));
        });
    if let Err(e) = spawned {
        let why = format!("cannot start the speech-model worker: {e}");
        let _ = app.stt_ops.finish(Err(why.clone()));
        return Err(why);
    }
    Ok(())
}

/// Start a command from the Settings window (a button, or the status check
/// when the window opens), log its start and refresh the controls.
fn start_model_op(hwnd: HWND, request: stt::Request) {
    with_app(|app| {
        let result = start_stt(app, request);
        match result {
            Ok(()) => {
                if request != stt::Request::Status {
                    log(app, &format!("speech-model: {}...", request.doing()));
                }
                refresh_stt_view(app, hwnd);
            }
            Err(e) => {
                log(app, &format!("speech-model: {e}"));
                set_text(hwnd, ID_SETTINGS_NOTE, &e);
            }
        }
    });
}

/// Settings opened: draw the speech panel and check the installed models
/// (unless a command is already running; its report refreshes the panel).
fn open_stt(hwnd: HWND) {
    let check = with_app(|app| {
        refresh_stt_view(app, hwnd);
        !app.stt_ops.busy()
    })
    .unwrap_or(false);
    if check {
        start_model_op(hwnd, stt::Request::Status);
    }
}

/// The speech-model worker reported: progress, or a finished command with its
/// refreshed status. Logs one short line (done, or why it failed) and
/// updates the speech panel and the cached status.
fn on_stt(app: &mut App) {
    while let Ok(msg) = app.stt_rx.try_recv() {
        match msg {
            SttMsg::Progress(percent) => app.stt_ops.progress(percent),
            SttMsg::Done(done) => {
                if app.stt_ops.running() != Some(done.request) {
                    continue; // a report for nothing that is running any more
                }
                let stt::Finished {
                    request,
                    result,
                    status,
                } = done;
                if status.is_some() {
                    app.stt_status = status;
                }
                let outcome = match request {
                    stt::Request::Status => match &result {
                        Err(e) => Err(format!("cannot check local speech models: {e}")),
                        Ok(_) => match app.stt_status.as_ref().and_then(|r| r.as_ref().ok()) {
                            Some(s) if s.runtime_problem().is_none() => {
                                let ready = s.installed_specs();
                                Ok(format!(
                                    "on-device speech is available; {}",
                                    if ready.is_empty() {
                                        "no models downloaded yet".to_string()
                                    } else {
                                        format!("installed: {}", ready.join(", "))
                                    }
                                ))
                            }
                            Some(s) => Ok(format!(
                                "on-device speech cannot run here: {}",
                                s.runtime_problem().unwrap_or_default()
                            )),
                            None => Err("cannot check local speech models".to_string()),
                        },
                    },
                    _ => match &result {
                        Ok(message) => Ok(message.clone()),
                        Err(e) => Err(format!("{} failed: {e}", request.doing())),
                    },
                };
                match &outcome {
                    Ok(message) if request == stt::Request::Status => log(app, &format!("speech-model: {message}")),
                    Ok(message) => log(app, &format!("speech-model: {message}.")),
                    Err(why) => log(app, &format!("speech-model: {why}")),
                }
                // The status label shows what the command did or why it failed.
                app.stt_ops.finish(result);
            }
        }
    }
    let hwnd = stt_window(app.hwnd);
    refresh_stt_view(app, hwnd);
}

/// "Use": set the `stt` setting to the model's spec, save it and restart the
/// brain the app started so it picks up FREEFALL_STT (the same restart Save
/// does when the speech-to-text value changes). Works without a command.
fn use_model(hwnd: HWND, index: usize) {
    let Some(model) = stt::MODELS.get(index) else { return };
    let Some(value) = stt::use_value(model.spec) else {
        return;
    };
    let Some(mut s) = with_app(|a| a.settings.clone()) else {
        return;
    };
    let before = s.stt.clone();
    s.stt = value.to_string();
    let path = with_app(|a| a.settings_path.clone()).flatten();
    if let Some(p) = &path
        && let Err(e) = s.save(p)
    {
        set_text(hwnd, ID_SETTINGS_NOTE, &e);
        return;
    }
    let changed = s.stt != before;
    set_text(hwnd, ID_STT, &s.stt);
    with_app(|a| {
        log(
            a,
            &format!("speech-model: Speech-to-text set to {value} (local model, audio stays on this PC)"),
        );
        a.settings = s;
        if changed {
            start_brain(a);
        }
        refresh(a);
        refresh_stt_view(a, hwnd);
    });
    set_text(
        hwnd,
        ID_SETTINGS_NOTE,
        &if changed {
            format!("Speech-to-text is {value}. The brain restarts to use it.")
        } else {
            format!("Speech-to-text is already {value}.")
        },
    );
}

/// The catalog index a model button id belongs to (`base + index`).
fn model_button(id: i32, base: i32) -> Option<usize> {
    let i = id.checked_sub(base)?;
    (0..stt::MODELS.len() as i32).contains(&i).then_some(i as usize)
}

/// The Settings window's warning under "Safety confirmations": shown while
/// the checkbox (and so the saved setting) is off, empty while on.
fn confirm_warning(hwnd: HWND, confirmations: bool) {
    set_text(
        hwnd,
        ID_CONFIRM_WARN,
        status::confirmations_warning(confirmations).unwrap_or(""),
    );
}

/// Which keys are kept: names only, never a value.
fn key_status(hwnd: HWND) {
    let saved: Vec<&str> = KEY_NAMES
        .iter()
        .copied()
        .filter(|n| matches!(CredentialManager.get(n), Ok(Some(_))))
        .collect();
    let text = if saved.is_empty() {
        "No key saved. Keys stay in Windows Credential Manager and reach only the brain Freefall starts.".into()
    } else {
        format!(
            "Saved in Windows Credential Manager: {}. They reach only the brain Freefall starts.",
            saved.join(", ")
        )
    };
    set_text(hwnd, ID_KEY_STATUS, &text);
}

fn selected_key_name(hwnd: HWND) -> Option<&'static str> {
    usize::try_from(send(hwnd, ID_KEY_NAME, CB_GETCURSEL, 0, 0))
        .ok()
        .and_then(|i| KEY_NAMES.get(i).copied())
}

fn save_key(hwnd: HWND, remove: bool) {
    let note = |t: &str| set_text(hwnd, ID_SETTINGS_NOTE, t);
    let Some(name) = selected_key_name(hwnd) else {
        note("Choose the key name first.");
        return;
    };
    let result = if remove {
        CredentialManager.delete(name)
    } else {
        let key = Secret::new(get_text(hwnd, ID_KEY).trim());
        // The field is cleared whatever happens: the key is not left on screen.
        set_text(hwnd, ID_KEY, "");
        CredentialManager.set(name, &key)
    };
    match result {
        Ok(()) => {
            note(&if remove {
                format!("{name} removed. The brain restarts without it.")
            } else {
                format!("{name} saved. The brain restarts to use it.")
            });
            with_app(start_brain);
            with_app(refresh);
        }
        Err(e) => note(&e),
    }
    key_status(hwnd);
}

fn save_settings(hwnd: HWND) {
    let note = |t: &str| set_text(hwnd, ID_SETTINGS_NOTE, t);
    let Some(mut s) = with_app(|a| a.settings.clone()) else {
        return;
    };
    let before = s.clone();
    s.provider = get_text(hwnd, ID_PROVIDER);
    s.stt = get_text(hwnd, ID_STT);
    s.confirmations = checked(hwnd, ID_CONFIRM);
    // Allow Drive mode: turning it on when it was off needs the typed word
    // `drive` once (the same rule as Setup and the core gate); already on
    // stays on without retyping; off returns to the per-task prompt.
    s.allow_drive = checked(hwnd, ID_ALLOW_DRIVE);
    let form = setup::Form {
        allow_drive: s.allow_drive,
        confirmations: s.confirmations,
        typed_drive: get_text(hwnd, ID_ALLOW_DRIVE_WORD),
    };
    if let Err(e) = setup::validate(&before, &form) {
        note(&e);
        return;
    }
    s.launch_at_login = checked(hwnd, ID_LOGIN);
    s.speak_replies = checked(hwnd, ID_SPEAK);
    s.private_app = if checked(hwnd, ID_PRIVATE) {
        let app = get_text(hwnd, ID_PRIVATE_APP).trim().to_string();
        if app.is_empty() {
            note("Name the app Private mode shares (for example notepad).");
            return;
        }
        Some(app)
    } else {
        None
    };
    s.hotkey = get_text(hwnd, ID_HOTKEY).trim().to_string();
    if let Err(e) = hotkey::parse(&s.hotkey) {
        note(&e);
        return;
    }
    s.brain_url = get_text(hwnd, ID_BRAIN_URL).trim().to_string();
    if let Err(e) = freefall_client_core::transport::loopback_addr(&s.brain_url) {
        note(&e);
        return;
    }
    s.brain_python = get_text(hwnd, ID_BRAIN_PYTHON).trim().to_string();
    s.live_provider = get_text(hwnd, ID_LIVE_PROVIDER).trim().to_string();
    if let Err(e) = crate::live::spec(&s.live_provider, with_app(|a| a.options.fake).unwrap_or(false)) {
        note(&e);
        return;
    }
    let mut problems = Vec::new();
    if s.launch_at_login != before.launch_at_login {
        let exe = std::env::current_exe().unwrap_or_default();
        if let Err(e) = login::set(s.launch_at_login, &exe) {
            problems.push(e);
            s.launch_at_login = before.launch_at_login;
        }
    }
    let path = with_app(|a| a.settings_path.clone()).flatten();
    if let Some(p) = &path
        && let Err(e) = s.save(p)
    {
        problems.push(e);
    }
    let restart = setup::brain_restart_needed(&before, &s);
    with_app(|a| {
        a.settings = s.clone();
        a.speech.set_enabled(s.speak_replies);
        if mode::available(a.mode, a.settings.private_app.as_deref()).is_err() {
            a.mode = Mode::DryRun;
        }
        if s.hotkey != before.hotkey || !a.hotkey_ok {
            register_hotkey(a);
        }
        if restart || matches!(a.brain_status, status::Brain::Off(_)) {
            start_brain(a);
        }
        refresh(a);
        refresh_stt_view(a, hwnd);
    });
    // The typed word is not kept in the window once saved (it is not a key;
    // the remembered preference is `allow_drive` in the settings file).
    set_text(hwnd, ID_ALLOW_DRIVE_WORD, "");
    if problems.is_empty() {
        let confirm = if s.confirmations {
            ""
        } else {
            " Safety confirmations are OFF: the brain skips its confirmations; quitting an app or closing a window still asks."
        };
        let drive = if s.allow_drive {
            " Drive mode is allowed (you typed drive once); Drive stays selected after a task."
        } else {
            " Drive mode asks you to type drive before every task."
        };
        note(&format!("Saved.{confirm}{drive}"));
    } else {
        note(&problems.join(" "));
    }
    confirm_warning(hwnd, s.confirmations);
}

extern "system" fn settings_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let low = (wparam.0 & 0xFFFF) as i32;
    let high = ((wparam.0 >> 16) & 0xFFFF) as u32;
    match msg {
        WM_COMMAND => {
            match (low, high) {
                // Enter in a field sends IDOK.
                (ID_SAVE, _) | (1, _) => save_settings(hwnd),
                (ID_KEY_SAVE, BN_CLICKED) => save_key(hwnd, false),
                (ID_KEY_REMOVE, BN_CLICKED) => save_key(hwnd, true),
                (ID_CONFIRM, BN_CLICKED) => confirm_warning(hwnd, checked(hwnd, ID_CONFIRM)),
                (ID_ALLOW_DRIVE, BN_CLICKED) => {
                    let on = checked(hwnd, ID_ALLOW_DRIVE);
                    enable(hwnd, ID_ALLOW_DRIVE_WORD, on);
                    if on && let Some(e) = item(hwnd, ID_ALLOW_DRIVE_WORD) {
                        // SAFETY: our own control.
                        unsafe {
                            let _ = SetFocus(Some(e));
                        }
                    }
                }
                (ID_SETUP_AGAIN, BN_CLICKED) => {
                    if let Some(main) = with_app(|a| a.hwnd) {
                        run_setup(main);
                    }
                }
                (id, BN_CLICKED) if model_button(id, ID_MODEL_INSTALL).is_some() => {
                    let i = model_button(id, ID_MODEL_INSTALL).unwrap_or(0);
                    start_model_op(hwnd, stt::Request::Install(stt::MODELS[i].spec));
                }
                (id, BN_CLICKED) if model_button(id, ID_MODEL_REMOVE).is_some() => {
                    let i = model_button(id, ID_MODEL_REMOVE).unwrap_or(0);
                    start_model_op(hwnd, stt::Request::Remove(stt::MODELS[i].spec));
                }
                (id, BN_CLICKED) if model_button(id, ID_MODEL_USE).is_some() => {
                    use_model(hwnd, model_button(id, ID_MODEL_USE).unwrap_or(0));
                }
                (id, _) if id == IDCANCEL.0 => close_settings(hwnd),
                _ => {}
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            close_settings(hwnd);
            LRESULT(0)
        }
        // SAFETY: default handling for everything else.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn close_settings(hwnd: HWND) {
    // The key field never outlives the window.
    set_text(hwnd, ID_KEY, "");
    set_text(hwnd, ID_ALLOW_DRIVE_WORD, "");
    SETTINGS_HWND.with(|c| c.set(0));
    // SAFETY: our own window.
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
}

// ------------------------------------------------------------ setup dialog

/// The one-time Setup dialog (first launch after install or update) and
/// "Run setup again...". Shown on the window thread until Finish setup (the
/// form is validated, saved, and applied: brain restart, UI and status
/// refresh) or Later / X (nothing is saved; setup stays not done for this
/// version, so it appears again on the next start). At most one at a time.
fn run_setup(owner: HWND) {
    let open = SETUP_HWND.with(Cell::get);
    if open != 0 {
        show(hwnd_from(open));
        return;
    }
    loop {
        let Some((before, path)) = with_app(|a| (a.settings.clone(), a.settings_path.clone())) else {
            return;
        };
        let form = match setup_dialog(owner, &before) {
            Some(SetupClose::Finish(form)) => form,
            Some(SetupClose::Later) | None => {
                with_app(|app| {
                    log(
                        app,
                        "setup: closed without finishing; Setup shows again on the next start",
                    )
                });
                return;
            }
        };
        let saved = match setup::apply(&before, &form, setup::APP_VERSION) {
            Ok(s) => s,
            Err(e) => {
                message(Some(owner), &e, setup::TITLE, MB_OK | MB_ICONERROR | MB_TOPMOST);
                continue;
            }
        };
        if let Some(p) = &path
            && let Err(e) = saved.save(p)
        {
            message(Some(owner), &e, setup::TITLE, MB_OK | MB_ICONERROR | MB_TOPMOST);
            continue;
        }
        with_app(|app| apply_setup(app, saved));
        return;
    }
}

/// Finish setup was saved: update the app's settings, restart the brain the
/// app started if what it is given changed (or it is not running), refresh
/// the task window, tray tooltip, an open Settings window and the Drive
/// hint, and log what the policy is now.
fn apply_setup(app: &mut App, saved: Settings) {
    let before = std::mem::replace(&mut app.settings, saved.clone());
    app.speech.set_enabled(saved.speak_replies);
    if mode::available(app.mode, app.settings.private_app.as_deref()).is_err() {
        app.mode = Mode::DryRun;
    }
    if saved.hotkey != before.hotkey || !app.hotkey_ok {
        register_hotkey(app);
    }
    if setup::brain_restart_needed(&before, &saved) || matches!(app.brain_status, status::Brain::Off(_)) {
        start_brain(app);
    }
    log(
        app,
        &format!(
            "setup: finished (app version {}); Allow Drive: {}; safety confirmations: {}",
            saved.setup_version,
            if saved.allow_drive {
                "on (no typed drive prompt per task; Drive stays selected)"
            } else {
                "off (type drive before every Drive task)"
            },
            if saved.confirmations { "on" } else { "OFF" }
        ),
    );
    refresh(app);
    // An open Settings window shows the same policies: bring it in line.
    let settings = SETTINGS_HWND.with(Cell::get);
    if settings != 0 {
        fill_settings(app, hwnd_from(settings));
    }
}

/// Shows the modal Setup dialog for `settings` and waits until Finish setup,
/// Later or X (or the message loop ends). The main window is disabled while
/// it is open; the nested loop still dispatches brain and worker messages so
/// the app keeps running. None only when the dialog cannot be created.
fn setup_dialog(owner: HWND, settings: &Settings) -> Option<SetupClose> {
    register_class(SETUP_CLASS, Some(setup_proc)).ok()?;
    let (width, height) = (660, 470);
    let (x, y) = centered(width, height);
    let title = wide(setup::TITLE);
    // SAFETY: a top-level window of our own class on this thread.
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST,
            SETUP_CLASS,
            PCWSTR(title.as_ptr()),
            WS_POPUP | WS_CAPTION | WS_SYSMENU,
            x,
            y,
            width,
            height,
            Some(owner),
            None,
            None,
            None,
        )
    }
    .ok()?;
    icon::apply_window_icons(hwnd);
    let (edit, button, label) = (w!("EDIT"), w!("BUTTON"), w!("STATIC"));
    let tab = WS_TABSTOP.0;
    let field = tab | WS_BORDER.0 | ES_AUTOHSCROLL as u32;
    control(hwnd, label, setup::INTRO, 0, 0, [16, 12, 620, 50]);
    control(
        hwnd,
        label,
        &setup::summary(settings),
        0,
        ID_SETUP_SUMMARY,
        [16, 68, 620, 54],
    );
    control(
        hwnd,
        button,
        setup::DRIVE_LABEL,
        tab | BS_AUTOCHECKBOX as u32,
        ID_SETUP_DRIVE,
        [16, 132, 620, 22],
    );
    control(hwnd, label, setup::DRIVE_ASK, 0, 0, [16, 163, 220, 20]);
    control(hwnd, edit, "", field, ID_SETUP_DRIVE_WORD, [242, 158, 200, 24]);
    control(
        hwnd,
        label,
        "Leave unticked to keep typing drive before every Drive task (the default).",
        0,
        0,
        [16, 188, 620, 20],
    );
    control(
        hwnd,
        button,
        setup::CONFIRM_LABEL,
        tab | BS_AUTOCHECKBOX as u32,
        ID_SETUP_CONFIRM,
        [16, 222, 620, 22],
    );
    control(hwnd, label, setup::CONFIRM_NOTE, 0, 0, [16, 248, 620, 54]);
    control(hwnd, label, "", 0, ID_SETUP_NOTE, [16, 310, 620, 56]);
    control(
        hwnd,
        button,
        setup::SETTINGS,
        tab | BS_PUSHBUTTON as u32,
        ID_SETUP_SETTINGS,
        [16, 382, 110, 30],
    );
    control(
        hwnd,
        button,
        setup::FINISH,
        tab | BS_DEFPUSHBUTTON as u32,
        IDOK.0,
        [372, 382, 140, 30],
    );
    control(
        hwnd,
        button,
        setup::LATER,
        tab | BS_PUSHBUTTON as u32,
        IDCANCEL.0,
        [524, 382, 110, 30],
    );
    // The form starts from the saved settings. A Drive word already
    // remembered needs no retyping; turning it on from off needs the word.
    set_checked(hwnd, ID_SETUP_DRIVE, settings.allow_drive);
    set_checked(hwnd, ID_SETUP_CONFIRM, settings.confirmations);
    set_text(hwnd, ID_SETUP_DRIVE_WORD, "");
    enable(hwnd, ID_SETUP_DRIVE_WORD, settings.allow_drive);
    set_text(
        hwnd,
        ID_SETUP_NOTE,
        if settings.allow_drive {
            "Drive is already allowed from an earlier Setup: leave it ticked to keep it, or untick it to ask for the typed word before every Drive task again."
        } else {
            ""
        },
    );
    SETUP_RESULT.with(|r| *r.borrow_mut() = None);
    SETUP_HWND.with(|c| c.set(hwnd.0 as isize));
    // SAFETY: our own windows on this thread.
    unsafe {
        let _ = EnableWindow(owner, false);
    }
    show(hwnd);
    if let Some(finish) = item(hwnd, IDOK.0) {
        // SAFETY: our own control.
        unsafe {
            let _ = SetFocus(Some(finish));
        }
    }
    let mut msg = MSG::default();
    let result = loop {
        if let Some(r) = SETUP_RESULT.with(|r| r.borrow_mut().take()) {
            break Some(r);
        }
        // SAFETY: this thread's message loop for the dialog.
        unsafe {
            if freefall_windows::hooks::pumped(GetMessageW(&mut msg, None, 0, 0).0)
                != freefall_windows::hooks::Pumped::Message
            {
                break None;
            }
            if !IsDialogMessageW(hwnd, &msg).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    };
    SETUP_HWND.with(|c| c.set(0));
    // SAFETY: our own windows on this thread.
    unsafe {
        let _ = DestroyWindow(hwnd);
        let _ = EnableWindow(owner, true);
        let _ = SetForegroundWindow(owner);
    }
    result
}

extern "system" fn setup_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let low = (wparam.0 & 0xFFFF) as i32;
    match msg {
        WM_COMMAND => {
            match (low, ((wparam.0 >> 16) & 0xFFFF) as u32) {
                (ID_SETUP_DRIVE, BN_CLICKED) => {
                    let on = checked(hwnd, ID_SETUP_DRIVE);
                    enable(hwnd, ID_SETUP_DRIVE_WORD, on);
                    if on {
                        set_text(
                            hwnd,
                            ID_SETUP_NOTE,
                            "Type drive in the box once, then Finish setup. Leave it unticked to keep the typed prompt before every Drive task.",
                        );
                        if let Some(e) = item(hwnd, ID_SETUP_DRIVE_WORD) {
                            // SAFETY: our own control.
                            unsafe {
                                let _ = SetFocus(Some(e));
                            }
                        }
                    } else {
                        set_text(
                            hwnd,
                            ID_SETUP_NOTE,
                            "Allow Drive is off: every Drive task and Drive Live asks you to type drive first, and Drive falls back to Dry-run after a task.",
                        );
                    }
                }
                (id, _) if id == IDOK.0 => {
                    let before = with_app(|a| a.settings.clone()).unwrap_or_default();
                    let form = setup::Form {
                        allow_drive: checked(hwnd, ID_SETUP_DRIVE),
                        confirmations: checked(hwnd, ID_SETUP_CONFIRM),
                        typed_drive: get_text(hwnd, ID_SETUP_DRIVE_WORD),
                    };
                    match setup::validate(&before, &form) {
                        Ok(()) => SETUP_RESULT.with(|r| *r.borrow_mut() = Some(SetupClose::Finish(form))),
                        Err(e) => {
                            set_text(hwnd, ID_SETUP_NOTE, &e);
                            if let Some(edit) = item(hwnd, ID_SETUP_DRIVE_WORD) {
                                // SAFETY: our own control.
                                unsafe {
                                    let _ = SetFocus(Some(edit));
                                }
                            }
                        }
                    }
                }
                (id, _) if id == IDCANCEL.0 => SETUP_RESULT.with(|r| *r.borrow_mut() = Some(SetupClose::Later)),
                (ID_SETUP_SETTINGS, BN_CLICKED) => open_settings(),
                _ => {}
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            SETUP_RESULT.with(|r| *r.borrow_mut() = Some(SetupClose::Later));
            LRESULT(0)
        }
        // SAFETY: default handling for everything else.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

// ------------------------------------------------------------ drive prompt

/// The Drive question with a text field, on the calling (worker) thread.
/// Returns whether OK was pressed and what was typed. Closing or Cancel is
/// no; there is no default text, so only typing `drive` allows Drive.
fn prompt_drive(question: &str) -> (bool, String) {
    if register_class(PROMPT_CLASS, Some(prompt_proc)).is_err() {
        return (false, String::new());
    }
    PROMPT_RESULT.with(|r| *r.borrow_mut() = None);
    // SAFETY: a top-level window of our own class on this thread.
    let Ok(hwnd) = (unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST,
            PROMPT_CLASS,
            w!("Freefall: allow Drive mode for this task?"),
            WS_POPUP | WS_CAPTION | WS_SYSMENU,
            300,
            240,
            460,
            250,
            None,
            None,
            None,
            None,
        )
    }) else {
        return (false, String::new());
    };
    icon::apply_window_icons(hwnd);
    let label = format!("{question}\n\nType drive and press OK to allow it for this task only.");
    control(hwnd, w!("STATIC"), &label, 0, 0, [12, 12, 420, 110]);
    control(
        hwnd,
        w!("EDIT"),
        "",
        WS_TABSTOP.0 | WS_BORDER.0 | ES_AUTOHSCROLL as u32,
        ID_PROMPT_EDIT,
        [12, 128, 420, 24],
    );
    control(
        hwnd,
        w!("BUTTON"),
        "OK",
        WS_TABSTOP.0 | BS_DEFPUSHBUTTON as u32,
        IDOK.0,
        [226, 166, 100, 30],
    );
    control(
        hwnd,
        w!("BUTTON"),
        "Cancel",
        WS_TABSTOP.0 | BS_PUSHBUTTON as u32,
        IDCANCEL.0,
        [332, 166, 100, 30],
    );
    show(hwnd);
    if let Some(e) = item(hwnd, ID_PROMPT_EDIT) {
        // SAFETY: our own control.
        unsafe {
            let _ = SetFocus(Some(e));
        }
    }
    let mut msg = MSG::default();
    let result = loop {
        if let Some(r) = PROMPT_RESULT.with(|r| r.borrow_mut().take()) {
            break r;
        }
        // SAFETY: this thread's message loop for the prompt.
        unsafe {
            if freefall_windows::hooks::pumped(GetMessageW(&mut msg, None, 0, 0).0)
                != freefall_windows::hooks::Pumped::Message
            {
                break (false, String::new());
            }
            if !IsDialogMessageW(hwnd, &msg).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    };
    // SAFETY: our own window.
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
    result
}

extern "system" fn prompt_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let answer = |r: (bool, String)| PROMPT_RESULT.with(|p| *p.borrow_mut() = Some(r));
    match msg {
        WM_COMMAND if (wparam.0 & 0xFFFF) as i32 == IDOK.0 => {
            answer((true, get_text(hwnd, ID_PROMPT_EDIT)));
            LRESULT(0)
        }
        WM_COMMAND if (wparam.0 & 0xFFFF) as i32 == IDCANCEL.0 => {
            answer((false, String::new()));
            LRESULT(0)
        }
        WM_CLOSE => {
            answer((false, String::new()));
            LRESULT(0)
        }
        // SAFETY: default handling for everything else.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

// --------------------------------------------------------- confirm dialog

/// The brain's confirmation dialog on the window thread: the brain's
/// summary, Yes and No buttons (No is the default button) and a countdown
/// line. Closing it or Esc is No; the timer says No when the worker's
/// countdown runs out. Yes starts disabled: it is enabled only after
/// [`confirm::ARM_DELAY`] since the dialog appeared and disabled again near
/// the worker's deadline ([`confirm::EXPIRY_GUARD`]), so a stray keypress or
/// a late click cannot approve, and the countdown runs from the worker's wait
/// start (`since`) rather than from when the dialog appeared. It is a
/// topmost window the app's message loop keeps pumping, so Stop in the
/// window or tray still reaches the task (see [`App::deny_confirm`]).
fn create_confirm_dialog(summary: &str, countdown_s: f64, since: Instant) -> Option<(HWND, confirm::Window)> {
    register_class(CONFIRM_CLASS, Some(confirm_proc)).ok()?;
    // SAFETY: a top-level window of our own class on the window thread.
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST,
            CONFIRM_CLASS,
            w!("Freefall: confirm this action?"),
            WS_POPUP | WS_CAPTION | WS_SYSMENU,
            320,
            220,
            520,
            250,
            None,
            None,
            None,
            None,
        )
    }
    .ok()?;
    icon::apply_window_icons(hwnd);
    let label = format!("The brain wants to:\n\n{}", summary.trim());
    control(hwnd, w!("STATIC"), &label, 0, ID_CONFIRM_SUMMARY, [14, 12, 480, 100]);
    control(hwnd, w!("STATIC"), "", 0, ID_CONFIRM_COUNTDOWN, [14, 118, 480, 22]);
    control(
        hwnd,
        w!("BUTTON"),
        "Yes",
        WS_TABSTOP.0 | BS_PUSHBUTTON as u32,
        IDYES.0,
        [288, 160, 100, 30],
    );
    control(
        hwnd,
        w!("BUTTON"),
        "No",
        WS_TABSTOP.0 | BS_DEFPUSHBUTTON as u32,
        IDNO.0,
        [396, 160, 100, 30],
    );
    // Yes stays disabled until the arming delay after the dialog appeared:
    // the 100 ms timer enables it (and disables it near expiry).
    enable(hwnd, IDYES.0, false);
    show(hwnd);
    if let Some(no) = item(hwnd, IDNO.0) {
        // SAFETY: our own control.
        unsafe {
            let _ = SetFocus(Some(no));
        }
    }
    let window = confirm::Window::new(countdown_s, since, Instant::now());
    set_text(hwnd, ID_CONFIRM_COUNTDOWN, &window.countdown_text(Instant::now()));
    // SAFETY: a timer on our own dialog window.
    unsafe {
        SetTimer(Some(hwnd), TIMER_CONFIRM, 100, None);
    }
    Some((hwnd, window))
}

/// The answer from the dialog window: only Yes approves; No, Cancel, Esc and
/// closing the window are No. Yes counts only while [`confirm::Window::yes_enabled`]
/// allows it (armed, and before the worker's deadline); a Yes that is too
/// early or too late is ignored. A window not tracked any more is just closed.
fn answer_confirm_window(hwnd: HWND, approved: bool) {
    with_app(|app| {
        let Some(open) = app.confirm.as_ref().filter(|c| c.hwnd == hwnd) else {
            // SAFETY: our own dialog window.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            return;
        };
        if approved && !open.window.yes_enabled(Instant::now()) {
            return;
        }
        app.answer_confirm(approved);
    });
}

extern "system" fn confirm_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let low = (wparam.0 & 0xFFFF) as i32;
    match msg {
        WM_COMMAND => {
            if low == IDYES.0 {
                answer_confirm_window(hwnd, true);
            } else if low == IDNO.0 || low == IDCANCEL.0 {
                answer_confirm_window(hwnd, false);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            answer_confirm_window(hwnd, false);
            LRESULT(0)
        }
        WM_KEYDOWN if wparam.0 as u32 == VK_ESCAPE.0 as u32 => {
            answer_confirm_window(hwnd, false);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_CONFIRM => {
            with_app(|app| app.tick_confirm());
            LRESULT(0)
        }
        // SAFETY: default handling for everything else.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
