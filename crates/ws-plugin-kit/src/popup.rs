//! Win11 26H2 native Acrylic rounded popup card window.
//!
//! Uses a lightweight non-layered `WS_POPUP` (`WS_EX_TOOLWINDOW | WS_EX_TOPMOST`)
//! enhanced with:
//! - `DwmExtendFrameIntoClientArea(-1)`
//! - `DWMWA_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND`
//! - `DWMWA_SYSTEMBACKDROP_TYPE = DWMSBT_TRANSIENTWINDOW` (Win11 native Acrylic)
//! - `DWMWA_USE_IMMERSIVE_DARK_MODE` synced to light/dark theme
//!
//! Renders purely via software [`DcCanvas`] (`ID2D1DCRenderTarget` + 32-bit top-down
//! premultiplied BGRA `CreateDIBSection`) blitted with `BitBlt(SRCCOPY)` into the DWM
//! window DC. Because `BitBlt(SRCCOPY)` from a 32-bit DIB preserves the premultiplied
//! alpha channel into the DWM glass surface, native Win11 Acrylic shines cleanly through
//! while completely avoiding `d3d11.dll` / GPU driver (`nvwgf2umx.dll`) ~60 MB commit
//! overhead (keeping total plugin private commit well under ~15 MB). The backing DIB
//! surface is also released whenever the popup is hidden.

#![cfg(windows)]

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::mem::size_of;
use std::rc::Rc;
use std::time::{Duration, Instant};

use windows::core::{w, BOOL, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmExtendFrameIntoClientArea, DwmSetWindowAttribute, DWMSBT_TRANSIENTWINDOW,
    DWMWA_EXCLUDED_FROM_PEEK, DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, ClientToScreen, EndPaint, EnumDisplaySettingsW, GetDC, GetMonitorInfoW,
    InvalidateRect, MonitorFromPoint, MonitorFromRect, MonitorFromWindow, ReleaseDC, DEVMODEW,
    ENUM_CURRENT_SETTINGS, HDC, MONITORINFO, MONITORINFOEXW, MONITOR_DEFAULTTONEAREST, PAINTSTRUCT,
    SRCCOPY,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{MARGINS, WM_MOUSELEAVE};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_ESCAPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetCursorPos,
    GetWindowLongPtrW, GetWindowRect, IsWindow, LoadCursorW, RegisterClassExW, SetCursor,
    SetForegroundWindow, SetWindowLongPtrW, SetWindowPos, ShowWindow, CREATESTRUCTW, CS_HREDRAW,
    CS_VREDRAW, GWLP_USERDATA, HWND_TOPMOST, IDC_ARROW, IDC_HAND, MA_NOACTIVATE, SWP_NOACTIVATE,
    SWP_SHOWWINDOW, SW_HIDE, SW_SHOW, SW_SHOWNOACTIVATE, WA_INACTIVE, WM_ACTIVATE, WM_DESTROY,
    WM_DPICHANGED, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_NCCREATE, WM_PAINT, WM_SETCURSOR, WNDCLASSEXW, WS_CLIPCHILDREN,
    WS_CLIPSIBLINGS, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use crate::d2d::{rgba, with_alpha, Canvas, D2dContext, DcCanvas, Rect, Theme};
use crate::rpc::log_stderr;

/// Query the current display refresh rate (Hz) of the monitor hosting `hwnd`.
///
/// Falls back to `60` if the display frequency cannot be queried or is out of `[24, 480]`.
pub fn monitor_refresh_hz(hwnd: HWND) -> u32 {
    if hwnd.is_invalid() {
        return 60;
    }
    unsafe {
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if mon.is_invalid() {
            return 60;
        }
        let mut mi = MONITORINFOEXW::default();
        mi.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if !GetMonitorInfoW(mon, &mut mi.monitorInfo as *mut MONITORINFO).as_bool() {
            return 60;
        }
        let mut dm = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        if EnumDisplaySettingsW(
            PCWSTR(mi.szDevice.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut dm,
        )
        .as_bool()
            && (24..=480).contains(&dm.dmDisplayFrequency)
        {
            return dm.dmDisplayFrequency;
        }
    }
    60
}

/// Compute smooth adaptive animation FPS from `monitor_hz` (aligned with upstream `HeroStage.cs`
/// integer-divisor cadence: `60->60`, `120->120`, `144->72`, `165->82`, `240->120`, clamped to
/// `[60, 120]`, invalid values fallback to `60`).
pub fn adaptive_anim_fps(monitor_hz: u32) -> u32 {
    if !(24..=1000).contains(&monitor_hz) {
        return 60;
    }
    if monitor_hz <= 120 {
        return monitor_hz.max(60);
    }
    let div = monitor_hz.div_ceil(120).max(2);
    (monitor_hz / div).clamp(60, 120)
}

/// RAII guard for `GetDC` / `ReleaseDC` so partial `BitBlt` never leaks window DCs.
struct WindowDcGuard {
    hwnd: HWND,
    hdc: HDC,
}

impl WindowDcGuard {
    fn acquire(hwnd: HWND) -> Option<Self> {
        let hdc = unsafe { GetDC(Some(hwnd)) };
        if hdc.is_invalid() {
            None
        } else {
            Some(Self { hwnd, hdc })
        }
    }
}

impl Drop for WindowDcGuard {
    fn drop(&mut self) {
        if !self.hdc.is_invalid() {
            unsafe {
                let _ = ReleaseDC(Some(self.hwnd), self.hdc);
            }
            self.hdc = HDC::default();
        }
    }
}

/// Caller-defined hit-test action identifier.
pub type ActionId = u32;

/// Per-frame drawing & hit-test context passed to the popup paint callback.
pub struct PopupFrame<'a> {
    pub canvas: &'a Canvas<'a>,
    pub theme: Theme,
    pub width: f32,
    pub viewport_height: f32,
    pub scroll_y: f32,
    pub hover_action: Option<ActionId>,
    hits: &'a mut Vec<(Rect, ActionId)>,
}

impl<'a> PopupFrame<'a> {
    /// Register an interactive hit region in viewport DIP coordinates (same coords you draw at).
    #[inline]
    pub fn add_hit(&mut self, rect: Rect, action: ActionId) {
        if rect.w > 0.0 && rect.h > 0.0 {
            self.hits.push((rect, action));
        }
    }

    /// Returns `true` if `action` is currently hovered by the cursor.
    #[inline]
    pub fn is_hovered(&self, action: ActionId) -> bool {
        self.hover_action == Some(action)
    }

    /// Draw a thin Win11 overlay scrollbar on the right edge when `content_height > viewport_height`.
    pub fn draw_scrollbar(&self, content_height: f32) {
        if content_height <= self.viewport_height + 1.0 {
            return;
        }
        let track_margin = 6.0;
        let track_h = (self.viewport_height - track_margin * 2.0).max(16.0);
        let ratio = (self.viewport_height / content_height).clamp(0.12, 1.0);
        let thumb_h = (track_h * ratio).max(20.0);
        let max_scroll = (content_height - self.viewport_height).max(1.0);
        let frac = (self.scroll_y / max_scroll).clamp(0.0, 1.0);
        let thumb_y = track_margin + frac * (track_h - thumb_h);
        let thumb = Rect::new(self.width - 5.5, thumb_y, 3.0, thumb_h);
        self.canvas
            .fill_round_rect(thumb, 1.5, with_alpha(self.theme.text_muted, 0.55));
    }
}

/// Paint & interaction delegate for [`PopupWindow`].
pub struct PopupCallbacks {
    /// Draw the popup content and return total logical content height in DIPs.
    pub on_paint: Box<dyn FnMut(&mut PopupFrame<'_>) -> f32>,
    /// Invoked when the user clicks a registered hit region.
    pub on_action: Option<Box<dyn FnMut(ActionId)>>,
    /// Invoked when the popup is hidden (by click-outside, Esc, or `hide()`).
    pub on_close: Option<Box<dyn FnMut()>>,
}

#[derive(Clone, Copy)]
enum AnchorMode {
    AboveRect(RECT),
    Beside {
        owner_rect: RECT,
        anchor_y_screen: i32,
        prefer_left: bool,
    },
}

struct PopupInner {
    class_name: String,
    ctx: Rc<D2dContext>,
    hwnd: Cell<HWND>,
    no_activate: bool,
    acrylic_supported: Cell<bool>,
    theme: Cell<Theme>,
    dpi: Cell<u32>,
    visible: Cell<bool>,
    opened_at: Cell<Option<Instant>>,
    closed_at: Cell<Option<Instant>>,
    anchor_mode: Cell<AnchorMode>,
    logical_width: Cell<f32>,
    viewport_height: Cell<f32>,
    max_viewport_height: Cell<f32>,
    content_height: Cell<f32>,
    scroll_y: Cell<f32>,
    hover_action: Cell<Option<ActionId>>,
    tracking_mouse: Cell<bool>,
    hits: RefCell<Vec<(Rect, ActionId)>>,
    dc_canvas: RefCell<Option<DcCanvas>>,
    has_full_frame: Cell<bool>,
    callbacks: RefCell<PopupCallbacks>,
    on_paint_region: RefCell<Option<Box<dyn FnMut(&mut PopupFrame<'_>, Rect)>>>,
    on_hover_change: RefCell<Option<Box<dyn Fn(Option<ActionId>, i32)>>>,
    resizing_for_content: Cell<bool>,
    in_position: Cell<bool>,
}

/// Native Win11 Acrylic rounded popup card (pure software D2D DC renderer, zero D3D11 overhead).
#[derive(Clone)]
pub struct PopupWindow {
    inner: Rc<PopupInner>,
}

impl PopupWindow {
    /// Create a hidden popup window registered under `WinShun.Popup.<id>`.
    pub fn new(
        id: &str,
        ctx: Rc<D2dContext>,
        callbacks: PopupCallbacks,
    ) -> windows::core::Result<Self> {
        Self::new_with_mode(id, ctx, callbacks, false)
    }

    /// Create a non-activating Acrylic hover side-card (`WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW |
    /// WS_EX_TOPMOST`) that never steals focus from its owner popup.
    pub fn new_hover_card(
        id: &str,
        ctx: Rc<D2dContext>,
        callbacks: PopupCallbacks,
    ) -> windows::core::Result<Self> {
        Self::new_with_mode(id, ctx, callbacks, true)
    }

    fn new_with_mode(
        id: &str,
        ctx: Rc<D2dContext>,
        callbacks: PopupCallbacks,
        no_activate: bool,
    ) -> windows::core::Result<Self> {
        let class_name = format!("WinShun.Popup.{id}");
        let theme = Theme::current_system();
        let inner = Rc::new(PopupInner {
            class_name,
            ctx,
            hwnd: Cell::new(HWND::default()),
            no_activate,
            acrylic_supported: Cell::new(false),
            theme: Cell::new(theme),
            dpi: Cell::new(96),
            visible: Cell::new(false),
            opened_at: Cell::new(None),
            closed_at: Cell::new(None),
            anchor_mode: Cell::new(AnchorMode::AboveRect(RECT::default())),
            logical_width: Cell::new(360.0),
            viewport_height: Cell::new(320.0),
            max_viewport_height: Cell::new(720.0),
            content_height: Cell::new(320.0),
            scroll_y: Cell::new(0.0),
            hover_action: Cell::new(None),
            tracking_mouse: Cell::new(false),
            hits: RefCell::new(Vec::new()),
            dc_canvas: RefCell::new(None),
            has_full_frame: Cell::new(false),
            callbacks: RefCell::new(callbacks),
            on_paint_region: RefCell::new(None),
            on_hover_change: RefCell::new(None),
            resizing_for_content: Cell::new(false),
            in_position: Cell::new(false),
        });
        inner.create_window()?;
        Ok(Self { inner })
    }

    /// Register an optional hover-change listener `(hovered_action_id, screen_y)`.
    ///
    /// Fires only when the hovered hit ID changes or when the mouse leaves the window
    /// (`(None, 0)`), keeping [`PopupCallbacks`] 100% backwards-compatible.
    pub fn set_on_hover_change(&self, cb: Option<Box<dyn Fn(Option<ActionId>, i32)>>) {
        *self.inner.on_hover_change.borrow_mut() = cb;
    }

    /// Register an optional partial dirty-region painter `(frame, exact_clip_dip)` used by
    /// [`repaint_region`](Self::repaint_region) for zero-allocation high-FPS Hero animation updates.
    pub fn set_on_paint_region(&self, cb: Option<Box<dyn FnMut(&mut PopupFrame<'_>, Rect)>>) {
        *self.inner.on_paint_region.borrow_mut() = cb;
    }

    /// Query the current display refresh rate (Hz) of the monitor hosting this popup.
    pub fn monitor_refresh_hz(&self) -> u32 {
        monitor_refresh_hz(self.inner.hwnd.get())
    }

    /// Compute the recommended smooth animation FPS (`60..=120`) for this popup's monitor.
    pub fn adaptive_anim_fps(&self) -> u32 {
        adaptive_anim_fps(self.monitor_refresh_hz())
    }

    /// Current vertical scroll offset in logical DIPs.
    pub fn scroll_y(&self) -> f32 {
        self.inner.scroll_y.get()
    }

    /// Current visible viewport `(width_dip, height_dip)`.
    pub fn viewport_size(&self) -> (f32, f32) {
        (
            self.inner.logical_width.get(),
            self.inner.viewport_height.get(),
        )
    }

    /// Immediately repaint and `BitBlt` ONLY `clip_dip` inside the persistent 32-bit DIB
    /// without clearing or redrawing pixels outside `clip_dip` (`+0 MB` memory, zero flicker).
    ///
    /// Returns `true` if the partial repaint succeeded; returns `false` if skipped (hidden or
    /// empty rect) or if it fell back to a full [`invalidate`](Self::invalidate) (e.g. before
    /// the first full frame or when no partial painter is registered).
    pub fn repaint_region(&self, clip_dip: Rect) -> bool {
        self.inner.repaint_region(clip_dip)
    }

    /// Convenience alias for [`repaint_region`](Self::repaint_region).
    pub fn invalidate_region(&self, clip_dip: Rect) -> bool {
        self.inner.repaint_region(clip_dip)
    }

    /// Current screen-space bounding rectangle of this popup window, if valid.
    pub fn screen_rect(&self) -> Option<RECT> {
        let hwnd = self.inner.hwnd.get();
        if hwnd.is_invalid() || !unsafe { IsWindow(Some(hwnd)).as_bool() } {
            return None;
        }
        let mut r = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut r) }.is_ok() {
            Some(r)
        } else {
            None
        }
    }

    /// Whether the popup is currently visible.
    pub fn is_visible(&self) -> bool {
        self.inner.visible.get()
    }

    /// Returns `true` if the popup was auto-closed by click-outside within `ms` milliseconds
    /// (prevents flicker when clicking the taskbar capsule to close an already-open popup).
    pub fn recently_closed(&self, ms: u64) -> bool {
        self.inner
            .closed_at
            .get()
            .is_some_and(|t| t.elapsed() < Duration::from_millis(ms))
    }

    /// Update light/dark theme (syncs `DWMWA_USE_IMMERSIVE_DARK_MODE` and repaints if open).
    pub fn set_theme(&self, theme: Theme) {
        self.inner.theme.set(theme);
        self.inner.has_full_frame.set(false);
        self.inner.apply_dwm_theme();
        if self.inner.visible.get() {
            self.invalidate();
        }
    }

    /// Toggle popup anchored directly above `anchor_rect` (with built-in 220ms click-capsule debounce).
    pub fn toggle_anchored(&self, anchor_rect: RECT, logical_width: f32, estimated_height: f32) {
        if self.is_visible() {
            self.hide();
            return;
        }
        if self.recently_closed(220) {
            return;
        }
        self.show_anchored(anchor_rect, logical_width, estimated_height);
    }

    /// Show popup anchored directly above `anchor_rect` (8 DIP gap, clamped to monitor work area).
    pub fn show_anchored(&self, anchor_rect: RECT, logical_width: f32, estimated_height: f32) {
        self.inner.theme.set(Theme::current_system());
        self.inner.apply_dwm_theme();
        self.inner
            .anchor_mode
            .set(AnchorMode::AboveRect(anchor_rect));
        self.inner.logical_width.set(logical_width.max(200.0));
        self.inner.scroll_y.set(0.0);
        self.inner.hover_action.set(None);

        let activate = !self.inner.no_activate;
        self.inner
            .reposition_current(estimated_height, activate);
        let hwnd = self.inner.hwnd.get();
        self.inner.visible.set(true);
        self.inner.opened_at.set(Some(Instant::now()));
        self.inner.closed_at.set(None);
        unsafe {
            if activate {
                let _ = ShowWindow(hwnd, SW_SHOW);
                let _ = SetForegroundWindow(hwnd);
            } else {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }

    /// Show a non-activating side card beside `owner_rect` (10 DIP horizontal gap),
    /// vertically aligned with `anchor_y_screen` and clamped to the monitor work area.
    ///
    /// Automatically flips to the opposite side if the preferred side lacks room.
    pub fn show_beside(
        &self,
        owner_rect: RECT,
        anchor_y_screen: i32,
        width_dip: f32,
        prefer_left: bool,
    ) {
        self.inner.theme.set(Theme::current_system());
        self.inner.apply_dwm_theme();
        self.inner.anchor_mode.set(AnchorMode::Beside {
            owner_rect,
            anchor_y_screen,
            prefer_left,
        });
        self.inner.logical_width.set(width_dip.max(180.0));
        self.inner.scroll_y.set(0.0);

        let est_h = if self.inner.visible.get() {
            self.inner.content_height.get().max(120.0)
        } else {
            self.inner.content_height.get().clamp(160.0, 420.0)
        };
        self.inner.reposition_current(est_h, false);
        let hwnd = self.inner.hwnd.get();
        let was_visible = self.inner.visible.replace(true);
        self.inner.closed_at.set(None);
        unsafe {
            if !was_visible {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }

    /// Show popup near the current mouse cursor (e.g. from WinShun command / tray menu).
    pub fn show_near_cursor(&self, logical_width: f32, estimated_height: f32) {
        let mut pt = POINT::default();
        let _ = unsafe { GetCursorPos(&mut pt) };
        let anchor = RECT {
            left: pt.x - 16,
            top: pt.y - 4,
            right: pt.x + 16,
            bottom: pt.y + 4,
        };
        self.show_anchored(anchor, logical_width, estimated_height);
    }

    /// Hide popup and release its DIB render surface to keep idle memory minimal.
    pub fn hide(&self) {
        self.inner.hide_internal(false);
    }

    /// Request a repaint if the popup is currently open.
    pub fn invalidate(&self) {
        if !self.inner.visible.get() {
            return;
        }
        let hwnd = self.inner.hwnd.get();
        if !hwnd.is_invalid() && unsafe { IsWindow(Some(hwnd)).as_bool() } {
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
        }
    }

    /// Reset scroll position to top and repaint.
    pub fn scroll_to_top(&self) {
        self.inner.scroll_y.set(0.0);
        self.invalidate();
    }

    /// Destroy the native popup window cleanly on plugin shutdown.
    pub fn destroy(&self) {
        self.inner.destroy_window();
    }
}

impl Drop for PopupInner {
    fn drop(&mut self) {
        self.destroy_window();
    }
}

impl PopupInner {
    fn destroy_window(&self) {
        self.visible.set(false);
        self.has_full_frame.set(false);
        *self.dc_canvas.borrow_mut() = None;
        let hwnd = self.hwnd.replace(HWND::default());
        if !hwnd.is_invalid() && unsafe { IsWindow(Some(hwnd)).as_bool() } {
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                let _ = DestroyWindow(hwnd);
            }
        }
    }

    fn create_window(self: &Rc<Self>) -> windows::core::Result<()> {
        let hinst = unsafe { GetModuleHandleW(None) }?;
        let cls = HSTRING::from(&self.class_name);
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(popup_wnd_proc),
            hInstance: hinst.into(),
            lpszClassName: PCWSTR(cls.as_ptr()),
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassExW(&wc);
        }

        let raw_ptr = Rc::as_ptr(self) as *const c_void;
        let mut ex_style = WS_EX_TOOLWINDOW | WS_EX_TOPMOST;
        if self.no_activate {
            ex_style |= WS_EX_NOACTIVATE;
        }
        let hwnd = unsafe {
            CreateWindowExW(
                ex_style,
                PCWSTR(cls.as_ptr()),
                w!(""),
                WS_POPUP | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
                0,
                0,
                360,
                320,
                None,
                None,
                Some(hinst.into()),
                Some(raw_ptr),
            )
        }?;
        self.hwnd.set(hwnd);
        self.apply_dwm_chrome();
        Ok(())
    }

    fn apply_dwm_chrome(&self) {
        let hwnd = self.hwnd.get();
        if hwnd.is_invalid() {
            return;
        }
        unsafe {
            let margins = MARGINS {
                cxLeftWidth: -1,
                cxRightWidth: -1,
                cyTopHeight: -1,
                cyBottomHeight: -1,
            };
            let frame_ok = DwmExtendFrameIntoClientArea(hwnd, &margins).is_ok();

            let round = DWMWCP_ROUND;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                &round as *const _ as *const c_void,
                size_of::<u32>() as u32,
            );

            let exclude = BOOL(1);
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_EXCLUDED_FROM_PEEK,
                &exclude as *const _ as *const c_void,
                size_of::<BOOL>() as u32,
            );

            let backdrop = DWMSBT_TRANSIENTWINDOW;
            let acrylic_ok = DwmSetWindowAttribute(
                hwnd,
                DWMWA_SYSTEMBACKDROP_TYPE,
                &backdrop as *const _ as *const c_void,
                size_of::<u32>() as u32,
            )
            .is_ok();
            self.acrylic_supported.set(frame_ok && acrylic_ok);
        }
        self.apply_dwm_theme();
    }

    fn apply_dwm_theme(&self) {
        let hwnd = self.hwnd.get();
        if hwnd.is_invalid() {
            return;
        }
        let dark = BOOL(if self.theme.get().dark { 1 } else { 0 });
        unsafe {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                &dark as *const _ as *const c_void,
                size_of::<BOOL>() as u32,
            );
        }
    }

    fn reposition_current(&self, content_h: f32, activate: bool) {
        let logical_w = self.logical_width.get();
        match self.anchor_mode.get() {
            AnchorMode::AboveRect(anchor) => {
                self.position_above(anchor, logical_w, content_h, activate);
            }
            AnchorMode::Beside {
                owner_rect,
                anchor_y_screen,
                prefer_left,
            } => {
                self.position_beside(owner_rect, anchor_y_screen, logical_w, content_h, prefer_left);
            }
        }
    }

    fn monitor_work_area(anchor: RECT) -> RECT {
        let mon = unsafe {
            let m = MonitorFromRect(&anchor, MONITOR_DEFAULTTONEAREST);
            if m.is_invalid() {
                MonitorFromPoint(
                    POINT {
                        x: anchor.left,
                        y: anchor.top,
                    },
                    MONITOR_DEFAULTTONEAREST,
                )
            } else {
                m
            }
        };
        let mut mi = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetMonitorInfoW(mon, &mut mi).as_bool() } {
            mi.rcWork
        } else {
            RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1040,
            }
        }
    }

    fn position_above(&self, anchor: RECT, logical_w: f32, content_h: f32, activate: bool) {
        if self.in_position.replace(true) {
            return;
        }
        let hwnd = self.hwnd.get();
        if hwnd.is_invalid() {
            self.in_position.set(false);
            return;
        }
        let work = Self::monitor_work_area(anchor);

        let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
        self.dpi.set(dpi);
        let scale = dpi as f32 / 96.0;

        let work_w_dip = ((work.right - work.left) as f32 / scale).max(320.0);
        let work_h_dip = ((work.bottom - work.top) as f32 / scale).max(240.0);
        let max_h_dip = (work_h_dip * 0.82).max(180.0);
        let clamped_w_dip = logical_w.min(work_w_dip - 16.0).max(200.0);
        let clamped_h_dip = content_h.clamp(120.0, max_h_dip);

        self.logical_width.set(clamped_w_dip);
        self.max_viewport_height.set(max_h_dip);
        self.viewport_height.set(clamped_h_dip);
        self.content_height.set(content_h.max(clamped_h_dip));

        let max_scroll = (content_h - clamped_h_dip).max(0.0);
        if self.scroll_y.get() > max_scroll {
            self.scroll_y.set(max_scroll);
        }

        let phys_w = (clamped_w_dip * scale).ceil() as i32;
        let phys_h = (clamped_h_dip * scale).ceil() as i32;
        let gap = (8.0 * scale).round() as i32;
        let edge_margin = (8.0 * scale).round() as i32;

        // Horizontal: center over anchor, clamped inside work area
        let anchor_cx = (anchor.left + anchor.right) / 2;
        let mut x = anchor_cx - phys_w / 2;
        if x + phys_w > work.right - edge_margin {
            x = work.right - edge_margin - phys_w;
        }
        if x < work.left + edge_margin {
            x = work.left + edge_margin;
        }

        // Vertical: above anchor with 8 DIP gap; flip below if insufficient space above
        let mut y = anchor.top - gap - phys_h;
        if y < work.top + edge_margin {
            let below_y = anchor.bottom + gap;
            if below_y + phys_h <= work.bottom - edge_margin {
                y = below_y;
            } else {
                y = (work.bottom - edge_margin - phys_h).max(work.top + edge_margin);
            }
        }

        let flags = if activate && !self.no_activate {
            SWP_SHOWWINDOW
        } else {
            SWP_NOACTIVATE
        };
        unsafe {
            let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y, phys_w, phys_h, flags);
        }
        self.in_position.set(false);
    }

    fn position_beside(
        &self,
        owner_rect: RECT,
        anchor_y_screen: i32,
        logical_w: f32,
        content_h: f32,
        prefer_left: bool,
    ) {
        if self.in_position.replace(true) {
            return;
        }
        let hwnd = self.hwnd.get();
        if hwnd.is_invalid() {
            self.in_position.set(false);
            return;
        }
        let work = Self::monitor_work_area(owner_rect);

        let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
        self.dpi.set(dpi);
        let scale = dpi as f32 / 96.0;

        let work_w_dip = ((work.right - work.left) as f32 / scale).max(320.0);
        let work_h_dip = ((work.bottom - work.top) as f32 / scale).max(240.0);
        let max_h_dip = (work_h_dip * 0.86).max(180.0);
        let clamped_w_dip = logical_w.min(work_w_dip - 16.0).max(180.0);
        let clamped_h_dip = content_h.clamp(80.0, max_h_dip);

        self.logical_width.set(clamped_w_dip);
        self.max_viewport_height.set(max_h_dip);
        self.viewport_height.set(clamped_h_dip);
        self.content_height.set(content_h.max(clamped_h_dip));

        let max_scroll = (content_h - clamped_h_dip).max(0.0);
        if self.scroll_y.get() > max_scroll {
            self.scroll_y.set(max_scroll);
        }

        let phys_w = (clamped_w_dip * scale).ceil() as i32;
        let phys_h = (clamped_h_dip * scale).ceil() as i32;
        let gap = (10.0 * scale).round() as i32;
        let edge_margin = (8.0 * scale).round() as i32;

        let left_x = owner_rect.left - gap - phys_w;
        let right_x = owner_rect.right + gap;
        let max_x = (work.right - edge_margin - phys_w).max(work.left + edge_margin);
        let x = if prefer_left {
            if left_x >= work.left + edge_margin {
                left_x
            } else if right_x + phys_w <= work.right - edge_margin {
                right_x
            } else {
                left_x.clamp(work.left + edge_margin, max_x)
            }
        } else if right_x + phys_w <= work.right - edge_margin {
            right_x
        } else if left_x >= work.left + edge_margin {
            left_x
        } else {
            right_x.clamp(work.left + edge_margin, max_x)
        };

        // Align near anchor_y_screen (slightly above so the top card aligns with the hovered row)
        let y_bias = (28.0 * scale).round() as i32;
        let min_y = work.top + edge_margin;
        let max_y = (work.bottom - edge_margin - phys_h).max(min_y);
        let y = (anchor_y_screen - y_bias).clamp(min_y, max_y);

        unsafe {
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                x,
                y,
                phys_w,
                phys_h,
                SWP_NOACTIVATE,
            );
        }
        self.in_position.set(false);
    }

    fn notify_hover_change(&self, hit: Option<ActionId>, screen_y: i32) {
        if let Ok(cb_ref) = self.on_hover_change.try_borrow() {
            if let Some(ref cb) = *cb_ref {
                cb(hit, screen_y);
            }
        }
    }

    fn hide_internal(&self, from_deactivate: bool) {
        let was_visible = self.visible.replace(false);
        let prev_hover = self.hover_action.replace(None);
        self.tracking_mouse.set(false);
        if from_deactivate {
            self.closed_at.set(Some(Instant::now()));
        }
        let hwnd = self.hwnd.get();
        if !hwnd.is_invalid() && unsafe { IsWindow(Some(hwnd)).as_bool() } {
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
        }
        // Release backing DIB surface while closed so idle memory stays minimal
        self.has_full_frame.set(false);
        *self.dc_canvas.borrow_mut() = None;
        if prev_hover.is_some() {
            self.notify_hover_change(None, 0);
        }
        if was_visible {
            if let Ok(mut cbs) = self.callbacks.try_borrow_mut() {
                if let Some(ref mut cb) = cbs.on_close {
                    cb();
                }
            }
        }
    }

    fn repaint_region(&self, clip_dip: Rect) -> bool {
        if !self.visible.get() || clip_dip.w <= 0.5 || clip_dip.h <= 0.5 {
            return false;
        }
        let hwnd = self.hwnd.get();
        if hwnd.is_invalid() || !unsafe { IsWindow(Some(hwnd)).as_bool() } {
            return false;
        }
        if !self.has_full_frame.get() {
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            return false;
        }
        let Ok(mut region_cb_slot) = self.on_paint_region.try_borrow_mut() else {
            return false;
        };
        let Some(ref mut region_cb) = *region_cb_slot else {
            drop(region_cb_slot);
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            return false;
        };

        let mut rc = RECT::default();
        if unsafe { GetClientRect(hwnd, &mut rc) }.is_err() {
            return false;
        }
        let phys_w = (rc.right - rc.left).max(1);
        let phys_h = (rc.bottom - rc.top).max(1);
        let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
        if self.dpi.get() != dpi {
            drop(region_cb_slot);
            self.dpi.set(dpi);
            self.has_full_frame.set(false);
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            return false;
        }
        let scale = dpi as f32 / 96.0;
        let dip_w = phys_w as f32 / scale;
        let dip_h = phys_h as f32 / scale;
        let theme = self.theme.get();
        let acrylic = self.acrylic_supported.get();

        let Ok(mut dc_slot) = self.dc_canvas.try_borrow_mut() else {
            return false;
        };
        let Some(ref mut dc) = *dc_slot else {
            drop(dc_slot);
            drop(region_cb_slot);
            self.has_full_frame.set(false);
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            return false;
        };

        let mut scratch_hits: Vec<(Rect, ActionId)> = Vec::new();
        let scroll_y = self.scroll_y.get();
        let hover_action = self.hover_action.get();
        match dc.render_region(&self.ctx, phys_w, phys_h, dpi as f32, clip_dip, |canvas, exact_clip| {
            // Paint background inside the already-zeroed dirty rect (zero double-blending)
            if acrylic {
                canvas.fill_rect(exact_clip, theme.surface_tint);
            } else {
                canvas.fill_rect(exact_clip, theme.surface_fallback);
            }
            let mut frame = PopupFrame {
                canvas,
                theme,
                width: dip_w,
                viewport_height: dip_h,
                scroll_y,
                hover_action,
                hits: &mut scratch_hits,
            };
            (region_cb)(&mut frame, exact_clip);
            // Re-draw overlay scrollbar inside clip so right-edge thumb never flickers against full paint()
            frame.draw_scrollbar(self.content_height.get());
            // Re-stroke hairline window border inside clip so top rounded corners stay seamless
            canvas.stroke_round_rect(
                Rect::new(0.5, 0.5, (dip_w - 1.0).max(1.0), (dip_h - 1.0).max(1.0)),
                8.0,
                theme.window_border,
                1.0,
            );
        }) {
            Ok(Some(((), px_rect))) => {
                if let Some(guard) = WindowDcGuard::acquire(hwnd) {
                    if let Err(e) = dc.blit_region(guard.hdc, px_rect) {
                        log_stderr(&format!(
                            "[ws-plugin-kit/popup] partial BitBlt failed: 0x{:08X} ({e})",
                            e.code().0 as u32
                        ));
                        return false;
                    }
                    true
                } else {
                    false
                }
            }
            Ok(None) => {
                // Surface size mismatch (just resized) -> schedule full paint
                drop(dc_slot);
                drop(region_cb_slot);
                self.has_full_frame.set(false);
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
                false
            }
            Err(e) => {
                log_stderr(&format!(
                    "[ws-plugin-kit/popup] DcCanvas::render_region failed: 0x{:08X} ({e})",
                    e.code().0 as u32
                ));
                *dc_slot = None;
                self.has_full_frame.set(false);
                false
            }
        }
    }

    fn paint(&self) {
        let hwnd = self.hwnd.get();
        if hwnd.is_invalid() {
            return;
        }
        let mut ps = PAINTSTRUCT::default();
        let paint_dc = unsafe { BeginPaint(hwnd, &mut ps) };

        let mut rc = RECT::default();
        let _ = unsafe { GetClientRect(hwnd, &mut rc) };
        let phys_w = (rc.right - rc.left).max(1);
        let phys_h = (rc.bottom - rc.top).max(1);
        let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
        self.dpi.set(dpi);
        let scale = dpi as f32 / 96.0;
        let dip_w = phys_w as f32 / scale;
        let dip_h = phys_h as f32 / scale;
        let theme = self.theme.get();
        let acrylic = self.acrylic_supported.get();

        let mut new_hits: Vec<(Rect, ActionId)> = Vec::new();
        let mut measured_content_h = dip_h;

        {
            let mut dc_slot = self.dc_canvas.borrow_mut();
            if dc_slot.is_none() {
                match DcCanvas::new(&self.ctx) {
                    Ok(dc) => *dc_slot = Some(dc),
                    Err(e) => {
                        log_stderr(&format!(
                            "[ws-plugin-kit/popup] DcCanvas::new failed: 0x{:08X} ({e})",
                            e.code().0 as u32
                        ));
                    }
                }
            }
            if let Some(ref mut dc) = *dc_slot {
                match dc.render(&self.ctx, phys_w, phys_h, dpi as f32, |canvas| {
                    if acrylic {
                        // Clear to transparent + translucent tint so DWM Acrylic shines through
                        canvas.clear(rgba(0, 0.0));
                        canvas.fill_rect(Rect::new(0.0, 0.0, dip_w, dip_h), theme.surface_tint);
                    } else {
                        canvas.clear(theme.surface_fallback);
                    }

                    if let Ok(mut cbs) = self.callbacks.try_borrow_mut() {
                        let mut frame = PopupFrame {
                            canvas,
                            theme,
                            width: dip_w,
                            viewport_height: dip_h,
                            scroll_y: self.scroll_y.get(),
                            hover_action: self.hover_action.get(),
                            hits: &mut new_hits,
                        };
                        measured_content_h = (cbs.on_paint)(&mut frame).max(80.0);
                        frame.draw_scrollbar(measured_content_h);
                    }

                    // Subtle hairline inner border
                    canvas.stroke_round_rect(
                        Rect::new(0.5, 0.5, (dip_w - 1.0).max(1.0), (dip_h - 1.0).max(1.0)),
                        8.0,
                        theme.window_border,
                        1.0,
                    );
                }) {
                    Ok(()) => {
                        let res = unsafe {
                            BitBlt(
                                paint_dc,
                                0,
                                0,
                                phys_w,
                                phys_h,
                                Some(dc.surface().hdc()),
                                0,
                                0,
                                SRCCOPY,
                            )
                        };
                        if let Err(e) = res {
                            log_stderr(&format!(
                                "[ws-plugin-kit/popup] BitBlt failed: 0x{:08X} ({e})",
                                e.code().0 as u32
                            ));
                        } else {
                            self.has_full_frame.set(true);
                        }
                    }
                    Err(e) => {
                        log_stderr(&format!(
                            "[ws-plugin-kit/popup] DcCanvas::render failed: 0x{:08X} ({e})",
                            e.code().0 as u32
                        ));
                        *dc_slot = None;
                        self.has_full_frame.set(false);
                    }
                }
            }
        }

        unsafe {
            let _ = EndPaint(hwnd, &ps);
        }

        *self.hits.borrow_mut() = new_hits;

        // Auto-adapt popup height if content height changed meaningfully
        let prev_content = self.content_height.get();
        self.content_height.set(measured_content_h);
        let min_h = if self.no_activate { 80.0 } else { 120.0 };
        let desired_vp = measured_content_h.clamp(min_h, self.max_viewport_height.get());
        let current_vp = self.viewport_height.get();
        if !self.resizing_for_content.get()
            && ((measured_content_h - prev_content).abs() > 2.0
                || (desired_vp - current_vp).abs() > 2.0)
            && (desired_vp - current_vp).abs() > 2.0
        {
            self.resizing_for_content.set(true);
            self.reposition_current(measured_content_h, false);
            self.resizing_for_content.set(false);
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
        }
    }

    fn hit_test_with_rect(&self, px_x: i32, px_y: i32) -> Option<(ActionId, Rect)> {
        let scale = self.dpi.get().max(96) as f32 / 96.0;
        let x = px_x as f32 / scale;
        let y = px_y as f32 / scale;
        let hits = self.hits.borrow();
        for &(rect, action) in hits.iter().rev() {
            if rect.contains(x, y) {
                return Some((action, rect));
            }
        }
        None
    }

    fn hit_test(&self, px_x: i32, px_y: i32) -> Option<ActionId> {
        self.hit_test_with_rect(px_x, px_y).map(|(a, _)| a)
    }
}

unsafe fn inner_from_hwnd(hwnd: HWND) -> Option<Rc<PopupInner>> {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const PopupInner;
    if ptr.is_null() {
        return None;
    }
    Rc::increment_strong_count(ptr);
    Some(Rc::from_raw(ptr))
}

unsafe extern "system" fn popup_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_NCCREATE {
        let cs = &*(lparam.0 as *const CREATESTRUCTW);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let Some(inner) = inner_from_hwnd(hwnd) else {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    };

    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            inner.paint();
            LRESULT(0)
        }
        WM_MOUSEACTIVATE if inner.no_activate => LRESULT(MA_NOACTIVATE as isize),
        WM_ACTIVATE => {
            if !inner.no_activate {
                let state = (wparam.0 & 0xFFFF) as u32;
                if state == WA_INACTIVE {
                    let just_opened = inner
                        .opened_at
                        .get()
                        .is_some_and(|t| t.elapsed() < Duration::from_millis(150));
                    if !just_opened && inner.visible.get() {
                        inner.hide_internal(true);
                    }
                }
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            if wparam.0 as u16 == VK_ESCAPE.0 && inner.visible.get() {
                inner.hide_internal(false);
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_SETCURSOR => {
            let id = if inner.hover_action.get().is_some() {
                IDC_HAND
            } else {
                IDC_ARROW
            };
            if let Ok(cur) = LoadCursorW(None, id) {
                SetCursor(Some(cur));
            }
            LRESULT(1)
        }
        WM_MOUSEMOVE => {
            if !inner.tracking_mouse.get() {
                inner.tracking_mouse.set(true);
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut tme);
            }
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let hit_info = inner.hit_test_with_rect(x, y);
            let hit = hit_info.map(|(a, _)| a);
            if inner.hover_action.replace(hit) != hit {
                let _ = InvalidateRect(Some(hwnd), None, false);
                let screen_y = if let Some((_, rect)) = hit_info {
                    let scale = inner.dpi.get().max(96) as f32 / 96.0;
                    let mut pt = POINT {
                        x,
                        y: ((rect.y + rect.h * 0.5) * scale).round() as i32,
                    };
                    let _ = ClientToScreen(hwnd, &mut pt);
                    pt.y
                } else {
                    let mut pt = POINT { x, y };
                    let _ = ClientToScreen(hwnd, &mut pt);
                    pt.y
                };
                inner.notify_hover_change(hit, screen_y);
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            inner.tracking_mouse.set(false);
            if inner.hover_action.replace(None).is_some() {
                let _ = InvalidateRect(Some(hwnd), None, false);
                inner.notify_hover_change(None, 0);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            if let Some(action) = inner.hit_test(x, y) {
                if let Ok(mut cbs) = inner.callbacks.try_borrow_mut() {
                    if let Some(ref mut cb) = cbs.on_action {
                        cb(action);
                    }
                }
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let max_scroll = (inner.content_height.get() - inner.viewport_height.get()).max(0.0);
            if max_scroll > 0.0 {
                let step = -(delta / 120.0) * 44.0;
                let next = (inner.scroll_y.get() + step).clamp(0.0, max_scroll);
                if (next - inner.scroll_y.get()).abs() > 0.1 {
                    inner.scroll_y.set(next);
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let new_dpi = (wparam.0 & 0xFFFF) as u32;
            inner.dpi.set(new_dpi.max(96));
            if inner.visible.get() {
                inner.reposition_current(inner.content_height.get(), false);
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            inner.has_full_frame.set(false);
            *inner.dc_canvas.borrow_mut() = None;
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::adaptive_anim_fps;

    #[test]
    fn adaptive_anim_fps_divides_high_refresh_monitors_cleanly() {
        assert_eq!(adaptive_anim_fps(0), 60);
        assert_eq!(adaptive_anim_fps(60), 60);
        assert_eq!(adaptive_anim_fps(75), 75);
        assert_eq!(adaptive_anim_fps(120), 120);
        assert_eq!(adaptive_anim_fps(144), 72);
        assert_eq!(adaptive_anim_fps(165), 82);
        assert_eq!(adaptive_anim_fps(240), 120);
        assert_eq!(adaptive_anim_fps(360), 120);
    }
}
