//! The listening/proceeding status HUD: a small always-on-top, floating,
//! draggable pill near the bottom-centre of the primary monitor that shows
//! what Freefall is doing right now.
//!
//! The state machine ([`HudModel`], [`HudState`]) is OS-neutral and tested on
//! any OS. The Windows window ([`Hud`]) is a small floating, layered,
//! no-activate tool window: `WS_EX_LAYERED | WS_EX_TOOLWINDOW |
//! WS_EX_NOACTIVATE | WS_EX_TOPMOST`, shown with `SW_SHOWNOACTIVATE` and
//! `MA_NOACTIVATE` on `WM_MOUSEACTIVATE`. `WM_NCHITTEST` answers `HTCAPTION`,
//! so the pill can be dragged anywhere with the mouse without being activated
//! or taking focus; it has no taskbar entry. Its position starts at the
//! bottom-centre of the primary work area, and once dragged it stays where
//! the user put it (clamped to the work area) for the rest of the run. It
//! draws with GDI+ into a premultiplied ARGB DIB section (the overlay's
//! technique) and presents it with `UpdateLayeredWindow`; a `WM_TIMER` on its
//! own window (40 ms, 25 frames a second, dispatched by the app's existing
//! message loop, and only while it is shown) advances the animation. Hiding
//! the HUD stops the timer; dropping it destroys the window and releases
//! every handle.

/// Scale a `0xAARRGGBB` colour's alpha by `alpha` (clamped to 0..=1).
#[cfg(any(windows, test))]
fn argb(color: u32, alpha: f32) -> u32 {
    let a = (((color >> 24) & 0xff) as f32 * alpha.clamp(0.0, 1.0)).round() as u32;
    (a.min(255) << 24) | (color & 0x00ff_ffff)
}

/// What the HUD shows. Priority, highest first: Speaking, Proceeding,
/// ListeningOnly, Listening; Hidden when nothing is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HudState {
    /// Nothing to show: the HUD window is hidden and its timer stopped.
    #[default]
    Hidden,
    /// Push-to-talk is recording, or Live's microphone is active and unmuted.
    Listening,
    /// A typed or spoken task is running, or Live is connecting.
    Proceeding,
    /// A spoken reply is being read aloud, or the Live agent's voice is playing.
    Speaking,
    /// Live's "listening only" mode is on (see the Live README section): the
    /// microphone is still transcribed, nothing is acted or spoken.
    ListeningOnly,
}

impl HudState {
    /// The label drawn in the pill; empty when hidden.
    pub fn label(self) -> &'static str {
        match self {
            HudState::Hidden => "",
            HudState::Listening => "Listening…",
            HudState::Proceeding => "Proceeding…",
            HudState::Speaking => "Speaking…",
            HudState::ListeningOnly => "Listening only",
        }
    }

    /// The accent colour as opaque `0xAARRGGBB`: blue for Listening, amber
    /// for Proceeding, violet for Speaking, green for Listening only.
    pub fn accent(self) -> u32 {
        match self {
            HudState::Hidden => 0,
            HudState::Listening => 0xff4c_8dff,
            HudState::Proceeding => 0xffff_b020,
            HudState::Speaking => 0xffb5_8cff,
            HudState::ListeningOnly => 0xff3d_dc97,
        }
    }

    pub fn visible(self) -> bool {
        self != HudState::Hidden
    }
}

/// The pure inputs that decide the HUD state. No OS handles: the window
/// thread fills it from the app's real state on every change and on its
/// 100 ms poll (for the asynchronously ending speakers).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HudModel {
    /// A typed or spoken task is running (or Live is connecting).
    pub task_running: bool,
    /// Push-to-talk is recording (the runner reported the microphone open).
    pub ptt_listening: bool,
    /// Live is on (phase Live or Muted, not Connecting).
    pub live_active: bool,
    /// Live's microphone is muted.
    pub live_muted: bool,
    /// The Live agent is speaking: its voice is playing or the brain
    /// reported `live.activity` active for the agent.
    pub live_speaking: bool,
    /// A Windows `say:` reply is queued/being read by the built-in voice.
    pub speaking: bool,
    /// Live's "listening only" mode is on (from the user's final transcript).
    pub listening_only: bool,
}

impl HudModel {
    pub fn new() -> Self {
        Self::default()
    }

    /// The state with the highest priority among the active inputs.
    pub fn state(&self) -> HudState {
        if self.speaking || self.live_speaking {
            HudState::Speaking
        } else if self.task_running {
            HudState::Proceeding
        } else if self.listening_only && self.live_active {
            HudState::ListeningOnly
        } else if self.ptt_listening || (self.live_active && !self.live_muted) {
            HudState::Listening
        } else {
            HudState::Hidden
        }
    }
}

/// The Windows HUD window. Created hidden; lives on the UI thread (not `Send`).
#[cfg(windows)]
pub use imp::Hud;

/// On other OSes the HUD window does not exist; the pure model above still
/// compiles and is tested.
#[cfg(not(windows))]
pub struct Hud;

#[cfg(not(windows))]
impl Hud {
    pub fn new() -> Result<Hud, String> {
        Err("the HUD window is implemented on Windows only".into())
    }
    pub fn set(&mut self, _state: HudState) {}
    pub fn hide(&mut self) {}
    pub fn is_visible(&self) -> bool {
        false
    }
    pub fn state(&self) -> HudState {
        HudState::Hidden
    }
    pub fn last_error(&self) -> Option<&str> {
        None
    }
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::ptr;

    use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, CreateCompatibleDC,
        CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HBITMAP, HDC, HGDIOBJ, ReleaseDC,
        SelectObject,
    };
    use windows::Win32::Graphics::GdiPlus::{
        DashCapRound, FillModeWinding, GdipAddPathArc, GdipClosePathFigure, GdipCreateBitmapFromScan0, GdipCreateFont,
        GdipCreateFontFamilyFromName, GdipCreatePath, GdipCreatePen1, GdipCreateSolidFill, GdipCreateStringFormat,
        GdipDeleteBrush, GdipDeleteFont, GdipDeleteFontFamily, GdipDeleteGraphics, GdipDeletePath, GdipDeletePen,
        GdipDeleteStringFormat, GdipDisposeImage, GdipDrawEllipse, GdipDrawPath, GdipDrawString, GdipFillEllipse,
        GdipFillPath, GdipFillRectangle, GdipGetGenericFontFamilySansSerif, GdipGetImageGraphicsContext,
        GdipGraphicsClear, GdipSetPenLineCap197819, GdipSetPixelOffsetMode, GdipSetSmoothingMode,
        GdipSetStringFormatAlign, GdipSetStringFormatLineAlign, GdipSetTextRenderingHint, GdiplusShutdown,
        GdiplusStartup, GdiplusStartupInput, GpBitmap, GpBrush, GpFont, GpFontFamily, GpGraphics, GpImage, GpPath,
        GpPen, GpSolidFill, GpStringFormat, LineCapRound, PixelOffsetModeHighQuality, RectF, SmoothingModeAntiAlias,
        StringAlignmentCenter, StringAlignmentNear, TextRenderingHintAntiAliasGridFit, UnitPixel,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::HiDpi::GetDpiForSystem;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, GWLP_USERDATA, GetWindowLongPtrW, GetWindowRect, HTCAPTION,
        HWND_TOPMOST, KillTimer, MA_NOACTIVATE, RegisterClassW, SPI_GETWORKAREA, SW_HIDE, SW_SHOWNOACTIVATE,
        SWP_NOACTIVATE, SWP_NOSIZE, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SetTimer, SetWindowLongPtrW, SetWindowPos,
        ShowWindow, SystemParametersInfoW, ULW_ALPHA, UpdateLayeredWindow, WM_CLOSE, WM_DESTROY, WM_ERASEBKGND,
        WM_EXITSIZEMOVE, WM_MOUSEACTIVATE, WM_NCHITTEST, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
        WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
    };
    use windows::core::{PCWSTR, w};

    use super::{HudState, argb};

    const HUD_CLASS: PCWSTR = w!("FreefallHud");
    const TIMER_ID: usize = 0xF1;
    /// Animation timer: 25 frames a second.
    const TICK_MS: u32 = 40;
    /// Base pill size at 96 DPI; scaled by the system DPI. Small on purpose:
    /// a floating indicator, not a panel.
    const BASE_W: f32 = 216.0;
    const BASE_H: f32 = 40.0;
    /// Gap between the pill and the bottom of the work area (taskbar).
    const BASE_MARGIN: f32 = 24.0;
    /// `PixelFormat32bppPARGB` (gdipluspixelformats.h).
    const PIXEL_FORMAT_32BPP_PARGB: i32 = 0x000E_200B;
    /// The pill fill: translucent dark, premultiplied by GDI+ on the PARGB surface.
    const PILL_FILL: u32 = 0xe614_1822;
    const PILL_BORDER: u32 = 0x40ff_ffff;
    const TEXT_COLOR: u32 = 0xfff2_44f8;
    /// Regular font style.
    const FONT_STYLE_REGULAR: i32 = 0;

    /// The HUD window and its drawing state. Boxed so `GWLP_USERDATA` stays
    /// valid when the `Hud` moves on the UI thread.
    pub struct Hud {
        state: Box<State>,
    }

    struct State {
        hwnd: HWND,
        gdiplus: usize,
        screen_dc: HDC,
        surface: Option<Surface>,
        width: i32,
        height: i32,
        scale: f32,
        state: HudState,
        shown: bool,
        timer: bool,
        frame: u64,
        /// Where the user dragged the pill, in physical screen pixels; None:
        /// the starting spot at the bottom-centre of the work area.
        user_pos: Option<(i32, i32)>,
        error: Option<String>,
    }

    impl Hud {
        /// Creates the HUD window hidden: a small layered, no-activate,
        /// draggable tool window, topmost, sized for the primary monitor.
        /// Fails with a reason when Windows or GDI+ cannot provide it; the app
        /// keeps running without a HUD.
        pub fn new() -> Result<Hud, String> {
            // SAFETY: every handle created here is released on the error paths
            // and by `Drop for Hud` on success.
            unsafe {
                let instance = GetModuleHandleW(None).map_err(|e| format!("hud: no module handle: {}", e.message()))?;
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(hud_proc),
                    hInstance: instance.into(),
                    lpszClassName: HUD_CLASS,
                    ..Default::default()
                };
                // 0 when the class is already registered.
                RegisterClassW(&wc);

                let mut gdiplus = 0usize;
                let input = GdiplusStartupInput {
                    GdiplusVersion: 1,
                    DebugEventCallback: 0,
                    SuppressBackgroundThread: false.into(),
                    SuppressExternalCodecs: false.into(),
                };
                if GdiplusStartup(&mut gdiplus, &input, ptr::null_mut()).0 != 0 {
                    return Err("hud: GDI+ did not start".into());
                }
                let screen_dc = GetDC(None);
                if screen_dc.0.is_null() {
                    GdiplusShutdown(gdiplus);
                    return Err("hud: no screen device context".into());
                }
                // Physical pixels: the app sets per-monitor DPI awareness v2
                // before any window exists (`ui::run`).
                let dpi = GetDpiForSystem().max(96) as f32;
                let scale = (dpi / 96.0).clamp(1.0, 3.0);
                let width = (BASE_W * scale).round() as i32;
                let height = (BASE_H * scale).round() as i32;
                let hwnd = match CreateWindowExW(
                    WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
                    HUD_CLASS,
                    w!("Freefall HUD"),
                    WS_POPUP,
                    0,
                    0,
                    width,
                    height,
                    None,
                    None,
                    None,
                    None,
                ) {
                    Ok(hwnd) => hwnd,
                    Err(e) => {
                        ReleaseDC(None, screen_dc);
                        GdiplusShutdown(gdiplus);
                        return Err(format!("hud: cannot create the window: {}", e.message()));
                    }
                };
                let surface = match Surface::new(screen_dc, width, height) {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = DestroyWindow(hwnd);
                        ReleaseDC(None, screen_dc);
                        GdiplusShutdown(gdiplus);
                        return Err(e);
                    }
                };
                let state = Box::new(State {
                    hwnd,
                    gdiplus,
                    screen_dc,
                    surface: Some(surface),
                    width,
                    height,
                    scale,
                    state: HudState::Hidden,
                    shown: false,
                    timer: false,
                    frame: 0,
                    user_pos: None,
                    error: None,
                });
                // SAFETY: `state` is boxed, so its address stays put; `Drop`
                // clears this before the box is freed.
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, std::ptr::addr_of!(*state) as isize);
                Ok(Hud { state })
            }
        }

        /// Shows `state`, or hides the window and stops the timer for
        /// [`HudState::Hidden`]. Same state while already shown is a no-op
        /// (the animation timer keeps running).
        pub fn set(&mut self, state: HudState) {
            let st = &mut *self.state;
            if state == HudState::Hidden {
                st.hide_window();
                st.state = HudState::Hidden;
                return;
            }
            if st.shown && st.state == state {
                return;
            }
            if !st.shown || st.state != state {
                st.frame = 0;
            }
            st.state = state;
            if let Err(e) = st.present() {
                st.error = Some(e);
                st.hide_window();
                return;
            }
            st.show_window();
            st.arm_timer();
        }

        /// Hides the HUD (stops its timer).
        pub fn hide(&mut self) {
            let st = &mut *self.state;
            st.hide_window();
            st.state = HudState::Hidden;
        }

        pub fn is_visible(&self) -> bool {
            self.state.shown
        }

        pub fn state(&self) -> HudState {
            self.state.state
        }

        /// The last presentation error, if any (the HUD fails soft: an error
        /// keeps the app running and leaves the window hidden).
        pub fn last_error(&self) -> Option<&str> {
            self.state.error.as_deref()
        }

        /// The raw window handle, for tests and diagnostics.
        pub fn hwnd(&self) -> isize {
            self.state.hwnd.0 as isize
        }
    }

    impl Drop for Hud {
        fn drop(&mut self) {
            let st = &mut *self.state;
            // SAFETY: clear the user data before the boxed state is freed so
            // no message dispatched meanwhile can reach it.
            unsafe {
                if !st.hwnd.0.is_null() {
                    let _ = KillTimer(Some(st.hwnd), TIMER_ID);
                    let _ = SetWindowLongPtrW(st.hwnd, GWLP_USERDATA, 0);
                    let _ = DestroyWindow(st.hwnd);
                }
            }
            st.surface = None;
            // SAFETY: handles created in `Hud::new` and owned here.
            unsafe {
                ReleaseDC(None, st.screen_dc);
                GdiplusShutdown(st.gdiplus);
            }
        }
    }

    struct Surface {
        mem_dc: HDC,
        bitmap: HBITMAP,
        old: HGDIOBJ,
        bits: *mut u32,
        width: i32,
        height: i32,
    }

    impl Surface {
        /// A top-down 32-bit DIB section selected into a memory DC.
        unsafe fn new(screen_dc: HDC, width: i32, height: i32) -> Result<Surface, String> {
            // SAFETY: GDI handles are deleted on every error path and in Drop.
            unsafe {
                let mem_dc = CreateCompatibleDC(Some(screen_dc));
                if mem_dc.0.is_null() {
                    return Err("hud: no memory device context".into());
                }
                let bmi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: width,
                        biHeight: -height,
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let mut raw: *mut c_void = ptr::null_mut();
                let bitmap = match CreateDIBSection(Some(screen_dc), &bmi, DIB_RGB_COLORS, &mut raw, None, 0) {
                    Ok(bitmap) if !raw.is_null() => bitmap,
                    Ok(bitmap) => {
                        let _ = DeleteObject(HGDIOBJ(bitmap.0));
                        let _ = DeleteDC(mem_dc);
                        return Err("hud: the drawing surface has no pixels".into());
                    }
                    Err(e) => {
                        let _ = DeleteDC(mem_dc);
                        return Err(format!("hud: cannot allocate the drawing surface: {}", e.message()));
                    }
                };
                let old = SelectObject(mem_dc, HGDIOBJ(bitmap.0));
                Ok(Surface {
                    mem_dc,
                    bitmap,
                    old,
                    bits: raw as *mut u32,
                    width,
                    height,
                })
            }
        }
    }

    impl Drop for Surface {
        fn drop(&mut self) {
            // SAFETY: handles created in `Surface::new`.
            unsafe {
                let _ = SelectObject(self.mem_dc, self.old);
                let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
                let _ = DeleteDC(self.mem_dc);
            }
        }
    }

    impl State {
        fn hide_window(&mut self) {
            self.stop_timer();
            // SAFETY: our own window.
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            self.shown = false;
        }

        /// The primary monitor's work area (above the taskbar), with a
        /// fallback when the call fails.
        fn work_area(&self) -> (i32, i32, i32, i32) {
            // SAFETY: reads the work area; stays zero when the call fails.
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
            if ok && area.right > area.left && area.bottom > area.top {
                (area.left, area.top, area.right, area.bottom)
            } else {
                (0, 0, 1280, 720)
            }
        }

        /// Where to present the pill: where the user dragged it (clamped so
        /// it stays reachable on this monitor), or the bottom-centre of the
        /// work area.
        fn position(&self) -> (i32, i32) {
            let (left, top, right, bottom) = self.work_area();
            if let Some((x, y)) = self.user_pos {
                return (
                    x.clamp(left, (right - self.width).max(left)),
                    y.clamp(top, (bottom - self.height).max(top)),
                );
            }
            self.bottom_center()
        }

        fn show_window(&mut self) {
            let (x, y) = self.position();
            // SAFETY: our own window; shown without activation, topmost.
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    x,
                    y,
                    self.width,
                    self.height,
                    SWP_NOACTIVATE | SWP_NOSIZE,
                );
            }
            self.shown = true;
        }

        /// Bottom-centre of the primary monitor's work area (above the taskbar).
        fn bottom_center(&self) -> (i32, i32) {
            let (left, top, right, bottom) = self.work_area();
            let margin = (BASE_MARGIN * self.scale).round() as i32;
            (
                left + ((right - left) - self.width).max(0) / 2,
                (bottom - self.height - margin).max(top),
            )
        }

        fn stop_timer(&mut self) {
            if self.timer {
                // SAFETY: the timer on our own window.
                unsafe {
                    let _ = KillTimer(Some(self.hwnd), TIMER_ID);
                }
                self.timer = false;
            }
        }

        fn arm_timer(&mut self) {
            if self.timer {
                return;
            }
            // SAFETY: a periodic timer on our own window; its WM_TIMER is
            // dispatched by the app's message loop while the HUD is visible.
            unsafe {
                let _ = SetTimer(Some(self.hwnd), TIMER_ID, TICK_MS, None);
            }
            self.timer = true;
        }

        /// Renders the current state and frame into the DIB and presents it
        /// at the bottom-centre of the primary monitor.
        fn present(&mut self) -> Result<(), String> {
            let Some(surface) = self.surface.as_ref() else {
                return Err("hud: no drawing surface".into());
            };
            // SAFETY: the surface's pixels are valid for `width * height`
            // while `surface` is borrowed; GDI+ writes into them.
            unsafe {
                render(surface, self.state, self.frame, self.scale)?;
            }
            let (x, y) = self.position();
            let dst = POINT { x, y };
            let size = SIZE {
                cx: surface.width,
                cy: surface.height,
            };
            let src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            // SAFETY: valid handles and descriptors for the call's duration.
            unsafe {
                UpdateLayeredWindow(
                    self.hwnd,
                    Some(self.screen_dc),
                    Some(&dst),
                    Some(&size),
                    Some(surface.mem_dc),
                    Some(&src),
                    COLORREF(0),
                    Some(&blend),
                    ULW_ALPHA,
                )
                .map_err(|e| format!("hud: UpdateLayeredWindow failed: {}", e.message()))
            }
        }

        /// Timer tick: one animation frame. Stops and hides on error or when
        /// nothing should be shown (never ticks while hidden).
        fn tick(&mut self) {
            if !self.shown || !self.state.visible() {
                self.hide_window();
                return;
            }
            self.frame = self.frame.wrapping_add(1);
            if let Err(e) = self.present() {
                self.error = Some(e);
                self.hide_window();
            }
        }
    }

    /// The HUD's window procedure: draggable (caption hit test, no activate),
    /// never closes, never posts a quit. `WM_TIMER` advances the animation;
    /// `WM_EXITSIZEMOVE` remembers where the user dropped the pill.
    unsafe extern "system" fn hud_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        match msg {
            WM_NCHITTEST => LRESULT(HTCAPTION as isize),
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_EXITSIZEMOVE => {
                // SAFETY: the pointer is our boxed state, set for the
                // window's whole life and cleared before it is freed.
                unsafe {
                    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State;
                    if !ptr.is_null() {
                        let mut rect = RECT::default();
                        if GetWindowRect(hwnd, &mut rect).is_ok() {
                            (*ptr).user_pos = Some((rect.left, rect.top));
                        }
                    }
                }
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_CLOSE | WM_DESTROY => LRESULT(0),
            WM_TIMER => {
                // SAFETY: the pointer is our boxed state, set for the
                // window's whole life and cleared before it is freed.
                unsafe {
                    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State;
                    if !ptr.is_null() {
                        (*ptr).tick();
                    }
                }
                LRESULT(0)
            }
            _ => {
                // SAFETY: messages we do not handle go to the default proc.
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
    }

    /// Clears the surface and draws the pill, its animated indicator and the
    /// state label into it with GDI+.
    unsafe fn render(surface: &Surface, state: HudState, frame: u64, scale: f32) -> Result<(), String> {
        // SAFETY: `surface.bits` points at `width * height` u32 pixels for the
        // call; every GDI+ object created here is deleted before returning.
        unsafe {
            let mut bitmap: *mut GpBitmap = ptr::null_mut();
            let status = GdipCreateBitmapFromScan0(
                surface.width,
                surface.height,
                surface.width * 4,
                PIXEL_FORMAT_32BPP_PARGB,
                Some(surface.bits as *const u8),
                &mut bitmap,
            );
            if status.0 != 0 || bitmap.is_null() {
                return Err(format!("hud: GDI+ bitmap failed ({})", status.0));
            }
            let mut graphics: *mut GpGraphics = ptr::null_mut();
            let status = GdipGetImageGraphicsContext(bitmap as *mut GpImage, &mut graphics);
            if status.0 != 0 || graphics.is_null() {
                let _ = GdipDisposeImage(bitmap as *mut GpImage);
                return Err(format!("hud: GDI+ graphics failed ({})", status.0));
            }
            let result = draw_pill(
                graphics,
                surface.width as f32,
                surface.height as f32,
                state,
                frame,
                scale,
            );
            let _ = GdipDeleteGraphics(graphics);
            let _ = GdipDisposeImage(bitmap as *mut GpImage);
            result
        }
    }

    unsafe fn draw_pill(g: *mut GpGraphics, w: f32, h: f32, state: HudState, frame: u64, s: f32) -> Result<(), String> {
        // SAFETY: `g` is live; every GDI+ object made here is deleted before
        // returning on the success and error paths.
        unsafe {
            GdipGraphicsClear(g, 0);
            let _ = GdipSetSmoothingMode(g, SmoothingModeAntiAlias);
            let _ = GdipSetPixelOffsetMode(g, PixelOffsetModeHighQuality);
            let _ = GdipSetTextRenderingHint(g, TextRenderingHintAntiAliasGridFit);
            if state == HudState::Hidden {
                return Ok(());
            }
            let accent = state.accent();

            // Rounded translucent dark pill: a rounded rectangle path of four
            // corner arcs joined around the pill.
            let r = h / 2.0;
            let mut path: *mut GpPath = ptr::null_mut();
            if GdipCreatePath(FillModeWinding, &mut path).0 == 0 && !path.is_null() {
                let _ = GdipAddPathArc(path, 0.0, 0.0, 2.0 * r, 2.0 * r, 180.0, 90.0);
                let _ = GdipAddPathArc(path, w - 2.0 * r, 0.0, 2.0 * r, 2.0 * r, 270.0, 90.0);
                let _ = GdipAddPathArc(path, w - 2.0 * r, h - 2.0 * r, 2.0 * r, 2.0 * r, 0.0, 90.0);
                let _ = GdipAddPathArc(path, 0.0, h - 2.0 * r, 2.0 * r, 2.0 * r, 90.0, 90.0);
                let _ = GdipClosePathFigure(path);
                let mut brush: *mut GpSolidFill = ptr::null_mut();
                if GdipCreateSolidFill(PILL_FILL, &mut brush).0 == 0 && !brush.is_null() {
                    let _ = GdipFillPath(g, brush as *mut GpBrush, path);
                    let _ = GdipDeleteBrush(brush as *mut GpBrush);
                }
                let mut pen: *mut GpPen = ptr::null_mut();
                if GdipCreatePen1(PILL_BORDER, (1.0 * s).max(1.0), UnitPixel, &mut pen).0 == 0 && !pen.is_null() {
                    let _ = GdipSetPenLineCap197819(pen, LineCapRound, LineCapRound, DashCapRound);
                    let _ = GdipDrawPath(g, pen, path);
                    let _ = GdipDeletePen(pen);
                }
                let _ = GdipDeletePath(path);
            }

            // Animated indicator in the left slot (about 36*s wide).
            let slot_x = 16.0 * s;
            let cy = h / 2.0;
            match state {
                HudState::Listening | HudState::ListeningOnly => {
                    let bars = 5;
                    let bar_w = 4.0 * s;
                    let gap = 4.0 * s;
                    let speed = if state == HudState::ListeningOnly { 0.38 } else { 0.58 };
                    for i in 0..bars {
                        let phase = frame as f32 * speed + i as f32 * 0.9;
                        let amp = 0.5 + 0.5 * phase.sin();
                        let bh = (6.0 + 14.0 * amp * amp) * s;
                        let x = slot_x + i as f32 * (bar_w + gap);
                        fill_rect(g, argb(accent, 0.92), x, cy - bh / 2.0, bar_w, bh);
                    }
                }
                HudState::Proceeding => {
                    let count = 3;
                    let step = 10.0 * s;
                    let radius = 3.2 * s;
                    for i in 0..count {
                        let phase = frame as f32 * 0.8 + i as f32 * (std::f32::consts::TAU / count as f32);
                        let dy = phase.sin() * 3.2 * s;
                        let alpha = 0.45 + 0.55 * (0.5 + 0.5 * phase.cos());
                        let cx = slot_x + 6.0 * s + i as f32 * step;
                        fill_ellipse(
                            g,
                            argb(accent, alpha),
                            cx - radius,
                            cy + dy - radius,
                            2.0 * radius,
                            2.0 * radius,
                        );
                    }
                }
                HudState::Speaking => {
                    let center_x = slot_x + 18.0 * s;
                    let pulse = 0.5 + 0.5 * (frame as f32 * 0.9).sin();
                    let radius = (4.0 + 1.6 * pulse) * s;
                    fill_ellipse(g, accent, center_x - radius, cy - radius, 2.0 * radius, 2.0 * radius);
                    // Two expanding rings fading out.
                    let max_r = 17.0 * s;
                    for k in 0..2 {
                        let prog = ((frame as f32 + k as f32 * 9.0) % 18.0) / 18.0;
                        let rr = radius + prog * (max_r - radius);
                        let alpha = (1.0 - prog) * 0.65;
                        if alpha > 0.02 {
                            stroke_ellipse(
                                g,
                                argb(accent, alpha),
                                (2.0 * s).max(1.0),
                                center_x - rr,
                                cy - rr,
                                2.0 * rr,
                                2.0 * rr,
                            );
                        }
                    }
                }
                HudState::Hidden => {}
            }

            // The label: Segoe UI (or the generic sans serif) vertically centred.
            let mut family: *mut GpFontFamily = ptr::null_mut();
            let named =
                GdipCreateFontFamilyFromName(w!("Segoe UI"), ptr::null_mut(), &mut family).0 == 0 && !family.is_null();
            if !named {
                family = ptr::null_mut();
                if GdipGetGenericFontFamilySansSerif(&mut family).0 != 0 || family.is_null() {
                    return Ok(());
                }
            }
            let mut font: *mut GpFont = ptr::null_mut();
            let font_ok =
                GdipCreateFont(family, 14.5 * s, FONT_STYLE_REGULAR, UnitPixel, &mut font).0 == 0 && !font.is_null();
            if font_ok {
                let mut format: *mut GpStringFormat = ptr::null_mut();
                let format_ok = GdipCreateStringFormat(0, 0, &mut format).0 == 0 && !format.is_null();
                if format_ok {
                    let _ = GdipSetStringFormatAlign(format, StringAlignmentNear);
                    let _ = GdipSetStringFormatLineAlign(format, StringAlignmentCenter);
                }
                let mut brush: *mut GpSolidFill = ptr::null_mut();
                let brush_ok = GdipCreateSolidFill(TEXT_COLOR, &mut brush).0 == 0 && !brush.is_null();
                if brush_ok {
                    let text: Vec<u16> = state.label().encode_utf16().collect();
                    let layout = RectF {
                        X: 64.0 * s,
                        Y: 0.0,
                        Width: (w - 80.0 * s).max(1.0),
                        Height: h,
                    };
                    let _ = GdipDrawString(
                        g,
                        PCWSTR(text.as_ptr()),
                        text.len() as i32,
                        font,
                        &layout,
                        if format_ok { format } else { ptr::null() },
                        brush as *const GpBrush,
                    );
                }
                if brush_ok && !brush.is_null() {
                    let _ = GdipDeleteBrush(brush as *mut GpBrush);
                }
                if format_ok && !format.is_null() {
                    let _ = GdipDeleteStringFormat(format);
                }
                let _ = GdipDeleteFont(font);
            }
            let _ = GdipDeleteFontFamily(family);
            Ok(())
        }
    }

    unsafe fn fill_rect(g: *mut GpGraphics, color: u32, x: f32, y: f32, w: f32, h: f32) {
        // SAFETY: `g` is live; the brush is deleted before returning.
        unsafe {
            let mut brush: *mut GpSolidFill = ptr::null_mut();
            if GdipCreateSolidFill(color, &mut brush).0 == 0 && !brush.is_null() {
                let _ = GdipFillRectangle(g, brush as *mut GpBrush, x, y, w, h);
                let _ = GdipDeleteBrush(brush as *mut GpBrush);
            }
        }
    }

    unsafe fn fill_ellipse(g: *mut GpGraphics, color: u32, x: f32, y: f32, w: f32, h: f32) {
        // SAFETY: `g` is live; the brush is deleted before returning.
        unsafe {
            let mut brush: *mut GpSolidFill = ptr::null_mut();
            if GdipCreateSolidFill(color, &mut brush).0 == 0 && !brush.is_null() {
                let _ = GdipFillEllipse(g, brush as *mut GpBrush, x, y, w, h);
                let _ = GdipDeleteBrush(brush as *mut GpBrush);
            }
        }
    }

    unsafe fn stroke_ellipse(g: *mut GpGraphics, color: u32, width: f32, x: f32, y: f32, w: f32, h: f32) {
        // SAFETY: `g` is live; the pen is deleted before returning.
        unsafe {
            let mut pen: *mut GpPen = ptr::null_mut();
            if GdipCreatePen1(color, width, UnitPixel, &mut pen).0 == 0 && !pen.is_null() {
                let _ = GdipDrawEllipse(g, pen, x, y, w, h);
                let _ = GdipDeletePen(pen);
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::time::{Duration, Instant};
        use windows::Win32::Foundation::WPARAM;
        use windows::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, GWL_EXSTYLE, GetWindowRect, IsWindowVisible, MSG, PM_REMOVE, PeekMessageW, SendMessageW,
            TranslateMessage, WS_EX_TRANSPARENT,
        };

        #[test]
        fn gdiplus_draws_a_visible_pill_with_each_states_accent() {
            // No window is created: a DIB section and GDI+ only.
            // SAFETY: handles are released at the end of the test.
            unsafe {
                let mut token = 0usize;
                let input = GdiplusStartupInput {
                    GdiplusVersion: 1,
                    DebugEventCallback: 0,
                    SuppressBackgroundThread: false.into(),
                    SuppressExternalCodecs: false.into(),
                };
                assert_eq!(GdiplusStartup(&mut token, &input, ptr::null_mut()).0, 0);
                let screen = GetDC(None);
                assert!(!screen.0.is_null());
                let surface = Surface::new(screen, 280, 46).unwrap();
                let at = |x: usize, y: usize| *surface.bits.add(y * 280 + x);
                for state in [
                    HudState::Listening,
                    HudState::Proceeding,
                    HudState::Speaking,
                    HudState::ListeningOnly,
                ] {
                    render(&surface, state, 3, 1.0).unwrap();
                    // The middle of the pill is translucent dark; the left
                    // indicator slot holds opaque accent-coloured pixels.
                    let p = at(250, 23);
                    let (a, r, g, b) = ((p >> 24) & 0xff, (p >> 16) & 0xff, (p >> 8) & 0xff, p & 0xff);
                    assert!(a > 0x80 && r <= a && g <= a && b <= a, "{state:?}: pixel {p:#010x}");
                    let accent = state.accent();
                    let (ar, ag, ab) = ((accent >> 16) & 0xff, (accent >> 8) & 0xff, accent & 0xff);
                    let found = (0..46).any(|y| {
                        (16..52).any(|x| {
                            let q = at(x, y);
                            let (qa, qr, qg, qb) = ((q >> 24) & 0xff, (q >> 16) & 0xff, (q >> 8) & 0xff, q & 0xff);
                            qa > 0x40
                                && (qr as i32 - ar as i32).abs() < 24
                                && (qg as i32 - ag as i32).abs() < 24
                                && (qb as i32 - ab as i32).abs() < 24
                        })
                    });
                    assert!(found, "{state:?}: no accent pixels in the indicator slot");
                    // The corners outside the rounded pill stay transparent.
                    assert_eq!(at(0, 0), 0, "{state:?}: corner outside the pill");
                }
                render(&surface, HudState::Hidden, 0, 1.0).unwrap();
                assert_eq!(at(140, 23), 0, "hidden clears the surface");
                drop(surface);
                ReleaseDC(None, screen);
                GdiplusShutdown(token);
            }
        }

        #[test]
        #[ignore = "creates a real layered window for a moment; run with --ignored on a desktop"]
        fn smoke_hud_shows_listening_and_hides_cleanly() {
            // As the app does before creating any window (ui::run).
            freefall_windows::win::dpi_aware();
            let mut hud = Hud::new().unwrap();
            assert!(!hud.is_visible());
            assert_eq!(hud.state(), HudState::Hidden);
            let hwnd = HWND(hud.hwnd() as *mut c_void);
            // SAFETY: queries on our own window.
            unsafe {
                let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
                let want = (WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST).0;
                assert_eq!(ex & want, want, "extended styles {ex:#x}");
                assert_eq!(ex & WS_EX_TRANSPARENT.0, 0, "draggable, not click-through");
                assert!(!IsWindowVisible(hwnd).as_bool(), "created hidden");
                let hit = SendMessageW(hwnd, WM_NCHITTEST, Some(WPARAM(0)), Some(LPARAM(0))).0;
                assert_eq!(hit, HTCAPTION as isize, "draggable by the pill");
            }
            hud.set(HudState::Listening);
            assert!(hud.is_visible());
            assert_eq!(hud.state(), HudState::Listening);
            assert!(hud.last_error().is_none(), "{:?}", hud.last_error());
            // SAFETY: queries on our own window; the smoke run pauses briefly
            // and pumps the animation timer, then hides it.
            unsafe {
                assert!(IsWindowVisible(hwnd).as_bool());
                let mut rect = RECT::default();
                let _ = GetWindowRect(hwnd, &mut rect);
                assert!(rect.right - rect.left >= 216 && rect.bottom - rect.top >= 40);
                let deadline = Instant::now() + Duration::from_millis(250);
                while Instant::now() < deadline {
                    let mut msg = MSG::default();
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                assert!(hud.last_error().is_none(), "{:?}", hud.last_error());
            }
            hud.hide();
            assert!(!hud.is_visible());
            assert_eq!(hud.state(), HudState::Hidden);
            // SAFETY: query on our own window.
            unsafe {
                assert!(!IsWindowVisible(hwnd).as_bool());
            }
            drop(hud);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_colors_and_priority_are_distinct() {
        assert_eq!(HudState::Hidden.label(), "");
        assert_eq!(HudState::Listening.label(), "Listening…");
        assert_eq!(HudState::Proceeding.label(), "Proceeding…");
        assert_eq!(HudState::Speaking.label(), "Speaking…");
        assert_eq!(HudState::ListeningOnly.label(), "Listening only");
        assert!(!HudState::Hidden.visible());
        assert!(HudState::Listening.visible());
        let accents: Vec<u32> = [
            HudState::Listening,
            HudState::Proceeding,
            HudState::Speaking,
            HudState::ListeningOnly,
        ]
        .into_iter()
        .map(HudState::accent)
        .collect();
        for (i, a) in accents.iter().enumerate() {
            assert_eq!(a >> 24, 0xff, "opaque accent");
            for (j, b) in accents.iter().enumerate() {
                assert!(i == j || a != b, "accent {i} equals {j}");
            }
        }
    }

    #[test]
    fn an_idle_model_is_hidden() {
        let m = HudModel::new();
        assert_eq!(m.state(), HudState::Hidden);
        // Muted Live with no task is hidden too; Live off hides listening-only.
        let mut m = HudModel::new();
        m.live_active = true;
        m.live_muted = true;
        assert_eq!(m.state(), HudState::Hidden);
        m.live_active = false;
        m.listening_only = true;
        assert_eq!(m.state(), HudState::Hidden, "listening-only belongs to Live");
    }

    #[test]
    fn listening_covers_push_to_talk_and_an_active_live_microphone() {
        let mut m = HudModel::new();
        m.ptt_listening = true;
        assert_eq!(m.state(), HudState::Listening);
        m.ptt_listening = false;
        m.live_active = true;
        assert_eq!(m.state(), HudState::Listening);
        m.live_muted = true;
        assert_eq!(m.state(), HudState::Hidden, "muted Live is not listening");
        m.live_muted = false;
        m.listening_only = true;
        assert_eq!(m.state(), HudState::ListeningOnly, "distinct listening-only state");
    }

    #[test]
    fn priority_is_speaking_then_proceeding_then_listening_only_then_listening() {
        let mut m = HudModel {
            ptt_listening: true,
            live_active: true,
            listening_only: true,
            task_running: true,
            speaking: true,
            live_speaking: true,
            ..Default::default()
        };
        assert_eq!(m.state(), HudState::Speaking, "a spoken reply wins");
        m.speaking = false;
        assert_eq!(m.state(), HudState::Speaking, "Live voice also wins");
        m.live_speaking = false;
        assert_eq!(m.state(), HudState::Proceeding);
        m.task_running = false;
        assert_eq!(m.state(), HudState::ListeningOnly);
        m.listening_only = false;
        assert_eq!(m.state(), HudState::Listening);
        m.ptt_listening = false;
        m.live_active = false;
        assert_eq!(m.state(), HudState::Hidden);
    }

    #[test]
    fn task_and_listening_signals_map_to_their_states() {
        // A typed/voice task running, with or without PTT.
        let mut m = HudModel::new();
        m.task_running = true;
        assert_eq!(m.state(), HudState::Proceeding);
        m.ptt_listening = true;
        assert_eq!(m.state(), HudState::Proceeding, "a running task outranks PTT listening");
        // A PTT recording without a task yet still shows Listening.
        let mut m = HudModel::new();
        m.ptt_listening = true;
        assert_eq!(m.state(), HudState::Listening);
        // Live agent activity speaking.
        let mut m = HudModel::new();
        m.live_active = true;
        m.live_speaking = true;
        assert_eq!(m.state(), HudState::Speaking);
    }

    #[test]
    fn accent_alpha_is_clamped() {
        assert_eq!(argb(0x80ff_0000, 1.0), 0x80ff_0000);
        assert_eq!(argb(0x80ff_0000, 0.5), 0x40ff_0000);
        assert_eq!(argb(0x80ff_0000, 2.0), 0x80ff_0000);
        assert_eq!(argb(0x80ff_0000, 0.0) >> 24, 0);
    }
}
