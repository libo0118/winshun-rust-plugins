//! Win11 26H2 native taskbar embedded capsule widget & cross-thread UI dispatcher.
//!
//! Architecture notes (verified against Win11 26H2 Build 26300):
//! - Uses a tiny hidden top-level host window to reliably receive `WM_SETTINGCHANGE`
//!   (`ImmersiveColorSet`), `WM_DISPLAYCHANGE`, `TaskbarCreated` (Explorer restarts),
//!   and cross-thread `UiDispatcher` wakeups (`WM_APP_WAKE`), because Windows only
//!   broadcasts those messages to top-level windows and destroys child windows when
//!   `Shell_TrayWnd` restarts.
//! - The visible capsule is a `WS_CHILD | WS_CLIPSIBLINGS` + `WS_EX_LAYERED |
//!   WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_NOPARENTNOTIFY` child of `Shell_TrayWnd`,
//!   kept at `HWND_TOP` (above `DesktopWindowXamlSource`), rendered via `DcCanvas`
//!   (`CreateDCRenderTarget` + `UpdateLayeredWindow(..., ULW_ALPHA)`).
//! - Deterministic right-anchor avoidance: starts at `TrayNotifyWnd.left - gap`, avoids
//!   `AgentSpeed.TaskbarWidget` and any visible `WinShun.TaskbarWidget.*` sibling whose
//!   class name is lexicographically greater (i.e. further right), and respects
//!   `ReBarWindow32.right + gap`.

#![cfg(windows)]

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::mem::size_of;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{ClientToScreen, MapWindowPoints};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowExW, FindWindowW,
    GetClassNameW, GetClientRect, GetMessageW, GetWindow, GetWindowLongPtrW, GetWindowRect,
    IsWindow, IsWindowVisible, KillTimer, LoadCursorW, PostMessageW, PostQuitMessage,
    RegisterClassExW, RegisterWindowMessageW, SetCursor, SetTimer, SetWindowLongPtrW,
    SetWindowPos, ShowWindow, TranslateMessage, CREATESTRUCTW, CS_HREDRAW, CS_VREDRAW,
    GWLP_USERDATA, GW_CHILD, GW_HWNDNEXT, GW_HWNDPREV, HWND_TOP, IDC_HAND, MSG, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SW_HIDE, SW_SHOWNOACTIVATE, WM_APP, WM_DESTROY, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_NCCREATE, WM_RBUTTONUP, WM_SETCURSOR, WM_SETTINGCHANGE, WM_TIMER,
    WNDCLASSEXW, WS_CHILD, WS_CLIPSIBLINGS, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_NOPARENTNOTIFY, WS_EX_TOOLWINDOW, WS_POPUP, WS_VISIBLE,
};

use crate::d2d::{rgb, rgba, with_alpha, Align, D2dContext, DcCanvas, Rect, Theme};

const WM_APP_WAKE: u32 = WM_APP + 0x10;
const WM_APP_QUIT: u32 = WM_APP + 0x11;
const TIMER_LAYOUT_ID: usize = 1;
const TIMER_LAYOUT_MS: u32 = 800;

/// Thread-safe handle for background network / RPC threads to schedule work on the UI thread.
#[derive(Clone)]
pub struct UiDispatcher {
    host_hwnd: isize,
    queue: Arc<Mutex<VecDeque<Box<dyn FnOnce() + Send>>>>,
}

impl UiDispatcher {
    /// Post a wakeup message to the UI thread (drains queued closures).
    pub fn wake(&self) {
        if self.host_hwnd != 0 {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(self.host_hwnd as *mut _)),
                    WM_APP_WAKE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }

    /// Execute `f` on the Win32 UI thread as soon as possible.
    pub fn post(&self, f: impl FnOnce() + Send + 'static) {
        if let Ok(mut q) = self.queue.lock() {
            q.push_back(Box::new(f));
        }
        self.wake();
    }

    /// Request the Win32 UI message loop to exit cleanly (e.g. on WinShun `shutdown`).
    pub fn quit(&self) {
        if self.host_hwnd != 0 {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(self.host_hwnd as *mut _)),
                    WM_APP_QUIT,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }
}

/// Visual content of a taskbar capsule (shared by `cpe-traffic` and `agent-speed`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CapsuleState {
    /// Optional `Segoe Fluent Icons` glyph codepoint (e.g. `0xE701` signal, `0xE945` speed).
    pub icon_glyph: Option<u32>,
    /// Primary text label (e.g. `"212.5G"` or `"186 tok/s"`).
    pub text: String,
    /// Optional secondary compact text (e.g. `"↓12.4M"` or `"赛车"`).
    pub sub_text: Option<String>,
    /// Optional RGB override (`0xRRGGBB`) for icon / accent highlight.
    pub accent_rgb: Option<u32>,
    /// Optional small active status dot RGB (`0xRRGGBB`, e.g. pink generating dot).
    pub dot_rgb: Option<u32>,
    /// Optional compact circular ring gauge ratio (`0.0..=1.0`).
    pub ring_ratio: Option<f32>,
    /// Optional color override for the ring gauge (defaults to `accent_rgb` or theme accent).
    pub ring_rgb: Option<u32>,
    /// Optional soft background tint (`0xRRGGBB`, e.g. active OTP highlight).
    pub highlight_bg_rgb: Option<u32>,
    /// Optional minimum logical width in DIPs to stabilize capsule width across digit changes.
    pub min_width_dip: f32,
}

/// Callbacks wired into [`TaskbarCapsule`].
pub struct TaskbarCallbacks {
    pub on_click: Option<Box<dyn FnMut(RECT)>>,
    pub on_right_click: Option<Box<dyn FnMut(POINT)>>,
    pub on_theme_change: Option<Box<dyn FnMut(Theme)>>,
}

impl Default for TaskbarCallbacks {
    fn default() -> Self {
        Self {
            on_click: None,
            on_right_click: None,
            on_theme_change: None,
        }
    }
}

struct CapsuleInner {
    slot_id: String,
    class_name: String,
    host_class_name: String,
    host_hwnd: Cell<HWND>,
    capsule_hwnd: Cell<HWND>,
    tray_hwnd: Cell<HWND>,
    taskbar_created_msg: u32,
    relayout_msg: u32,
    ctx: Rc<D2dContext>,
    dc_canvas: RefCell<DcCanvas>,
    theme: Cell<Theme>,
    dpi: Cell<u32>,
    visible: Cell<bool>,
    hover: Cell<bool>,
    tracking_mouse: Cell<bool>,
    last_rect: Cell<(i32, i32, i32, i32)>, // (x, y, w, h) in Shell_TrayWnd client coords
    known_obstacles: RefCell<Vec<(HWND, String)>>,
    known_siblings: RefCell<Vec<(HWND, String)>>,
    state: RefCell<CapsuleState>,
    callbacks: RefCell<TaskbarCallbacks>,
    queue: Arc<Mutex<VecDeque<Box<dyn FnOnce() + Send>>>>,
}

/// Win11 native taskbar embedded capsule widget.
///
/// Cloneable handle backed by `Rc` (single UI thread); use [`dispatcher`](Self::dispatcher)
/// to send updates from background threads.
#[derive(Clone)]
pub struct TaskbarCapsule {
    inner: Rc<CapsuleInner>,
}

impl TaskbarCapsule {
    /// Create a taskbar capsule registered under class `WinShun.TaskbarWidget.<slot_id>`.
    ///
    /// Lexicographically larger `slot_id` sits further right (e.g. `"20_agy"` to the right
    /// of `"10_cpe"`, both to the left of `AgentSpeed.TaskbarWidget`).
    pub fn new(
        slot_id: &str,
        ctx: Rc<D2dContext>,
        initial_visible: bool,
        callbacks: TaskbarCallbacks,
    ) -> windows::core::Result<Self> {
        let class_name = format!("WinShun.TaskbarWidget.{slot_id}");
        let host_class_name = format!("WinShun.TaskbarHost.{slot_id}");
        let dc_canvas = DcCanvas::new(&ctx)?;
        let theme = Theme::current_system();
        let taskbar_created_msg = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
        let relayout_msg = unsafe { RegisterWindowMessageW(w!("WinShun.TaskbarWidget.Relayout")) };
        let queue = Arc::new(Mutex::new(VecDeque::new()));

        let inner = Rc::new(CapsuleInner {
            slot_id: slot_id.to_string(),
            class_name,
            host_class_name,
            host_hwnd: Cell::new(HWND::default()),
            capsule_hwnd: Cell::new(HWND::default()),
            tray_hwnd: Cell::new(HWND::default()),
            taskbar_created_msg,
            relayout_msg,
            ctx,
            dc_canvas: RefCell::new(dc_canvas),
            theme: Cell::new(theme),
            dpi: Cell::new(96),
            visible: Cell::new(initial_visible),
            hover: Cell::new(false),
            tracking_mouse: Cell::new(false),
            last_rect: Cell::new((-1, -1, 0, 0)),
            known_obstacles: RefCell::new(Vec::new()),
            known_siblings: RefCell::new(Vec::new()),
            state: RefCell::new(CapsuleState::default()),
            callbacks: RefCell::new(callbacks),
            queue,
        });

        inner.register_classes()?;
        inner.create_host_window()?;
        inner.ensure_attached_and_layout(true);

        Ok(Self { inner })
    }

    /// Slot identifier (suffix of `WinShun.TaskbarWidget.<slot_id>`).
    pub fn slot_id(&self) -> &str {
        &self.inner.slot_id
    }

    /// Return a thread-safe [`UiDispatcher`] for background threads.
    pub fn dispatcher(&self) -> UiDispatcher {
        UiDispatcher {
            host_hwnd: self.inner.host_hwnd.get().0 as isize,
            queue: self.inner.queue.clone(),
        }
    }

    /// Current system taskbar theme (`SystemUsesLightTheme`).
    pub fn theme(&self) -> Theme {
        self.inner.theme.get()
    }

    /// Whether the capsule is currently enabled/visible.
    pub fn is_visible(&self) -> bool {
        self.inner.visible.get()
    }

    /// Show or hide the capsule completely (`SW_HIDE` zeroes taskbar footprint).
    pub fn set_visible(&self, visible: bool) {
        if self.inner.visible.replace(visible) == visible {
            return;
        }
        let hwnd = self.inner.capsule_hwnd.get();
        if !visible {
            self.inner.hover.set(false);
            self.inner.tracking_mouse.set(false);
            if !hwnd.is_invalid() && unsafe { IsWindow(Some(hwnd)).as_bool() } {
                unsafe {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                }
            }
            self.inner.last_rect.set((-1, -1, 0, 0));
            let tray = self.inner.tray_hwnd.get();
            if !tray.is_invalid() {
                self.inner.notify_left_siblings(tray);
            }
        } else {
            self.inner.ensure_attached_and_layout(true);
        }
    }

    /// Update capsule visual content; repaints & relayouts only if changed.
    pub fn set_state(&self, new_state: CapsuleState) {
        {
            let mut st = self.inner.state.borrow_mut();
            if *st == new_state {
                return;
            }
            *st = new_state;
        }
        if self.inner.visible.get() {
            self.inner.ensure_attached_and_layout(true);
        }
    }

    /// Replace callbacks after construction (useful when wiring popup handles).
    pub fn set_callbacks(&self, callbacks: TaskbarCallbacks) {
        *self.inner.callbacks.borrow_mut() = callbacks;
    }

    /// Current capsule screen rectangle (for anchoring popups).
    pub fn screen_rect(&self) -> Option<RECT> {
        let hwnd = self.inner.capsule_hwnd.get();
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

    /// Force an immediate layout + repaint pass.
    pub fn refresh(&self) {
        if self.inner.visible.get() {
            self.inner.ensure_attached_and_layout(true);
        }
    }

    /// Destroy native windows cleanly on shutdown.
    pub fn destroy(&self) {
        self.inner.destroy_windows();
    }
}

impl Drop for CapsuleInner {
    fn drop(&mut self) {
        self.destroy_windows();
    }
}

impl CapsuleInner {
    fn destroy_windows(&self) {
        let cap = self.capsule_hwnd.replace(HWND::default());
        if !cap.is_invalid() && unsafe { IsWindow(Some(cap)).as_bool() } {
            unsafe {
                SetWindowLongPtrW(cap, GWLP_USERDATA, 0);
                let _ = DestroyWindow(cap);
            }
        }
        let host = self.host_hwnd.replace(HWND::default());
        if !host.is_invalid() && unsafe { IsWindow(Some(host)).as_bool() } {
            unsafe {
                let _ = KillTimer(Some(host), TIMER_LAYOUT_ID);
                SetWindowLongPtrW(host, GWLP_USERDATA, 0);
                let _ = DestroyWindow(host);
            }
        }
    }
    fn register_classes(&self) -> windows::core::Result<()> {
        let hinst = unsafe { GetModuleHandleW(None) }?;
        let host_cls = HSTRING::from(&self.host_class_name);
        let host_wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(host_wnd_proc),
            hInstance: hinst.into(),
            lpszClassName: PCWSTR(host_cls.as_ptr()),
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassExW(&host_wc);
        }

        let cap_cls = HSTRING::from(&self.class_name);
        let cap_wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(capsule_wnd_proc),
            hInstance: hinst.into(),
            lpszClassName: PCWSTR(cap_cls.as_ptr()),
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassExW(&cap_wc);
        }
        Ok(())
    }

    fn create_host_window(self: &Rc<Self>) -> windows::core::Result<()> {
        let hinst = unsafe { GetModuleHandleW(None) }?;
        let host_cls = HSTRING::from(&self.host_class_name);
        let raw_ptr = Rc::as_ptr(self) as *const c_void;
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                PCWSTR(host_cls.as_ptr()),
                w!(""),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(hinst.into()),
                Some(raw_ptr),
            )
        }?;
        self.host_hwnd.set(hwnd);
        unsafe {
            let _ = SetTimer(Some(hwnd), TIMER_LAYOUT_ID, TIMER_LAYOUT_MS, None);
        }
        Ok(())
    }

    fn ensure_capsule_window(self: &Rc<Self>, tray: HWND) -> bool {
        let existing = self.capsule_hwnd.get();
        if !existing.is_invalid()
            && unsafe { IsWindow(Some(existing)).as_bool() }
            && self.tray_hwnd.get() == tray
        {
            return true;
        }
        if !existing.is_invalid() && unsafe { IsWindow(Some(existing)).as_bool() } {
            unsafe {
                let _ = DestroyWindow(existing);
            }
        }
        self.capsule_hwnd.set(HWND::default());
        self.tray_hwnd.set(HWND::default());
        self.last_rect.set((-1, -1, 0, 0));

        let Ok(hinst) = (unsafe { GetModuleHandleW(None) }) else {
            return false;
        };
        let cap_cls = HSTRING::from(&self.class_name);
        let raw_ptr = Rc::as_ptr(self) as *const c_void;
        let style = WS_CHILD
            | WS_CLIPSIBLINGS
            | if self.visible.get() {
                WS_VISIBLE
            } else {
                Default::default()
            };
        let ex_style = WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_NOPARENTNOTIFY;
        let Ok(hwnd) = (unsafe {
            CreateWindowExW(
                ex_style,
                PCWSTR(cap_cls.as_ptr()),
                w!(""),
                style,
                0,
                0,
                1,
                1,
                Some(tray),
                None,
                Some(hinst.into()),
                Some(raw_ptr),
            )
        }) else {
            return false;
        };
        self.capsule_hwnd.set(hwnd);
        self.tray_hwnd.set(tray);
        true
    }

    fn compute_logical_width(&self) -> f32 {
        let st = self.state.borrow();
        let pad_x = 10.0_f32;
        let mut w = pad_x * 2.0;
        let mut has_prev = false;

        if st.dot_rgb.is_some() {
            w += 7.0;
            has_prev = true;
        }
        if st.ring_ratio.is_some() {
            if has_prev {
                w += 5.0;
            }
            w += 15.0;
            has_prev = true;
        } else if st.icon_glyph.is_some() {
            if has_prev {
                w += 5.0;
            }
            w += 14.0;
            has_prev = true;
        }
        if !st.text.is_empty() {
            if has_prev {
                w += 5.0;
            }
            w += self.ctx.measure_text_width(&st.text, 12.0, true).ceil() + 4.0;
            has_prev = true;
        }
        if let Some(ref sub) = st.sub_text {
            if !sub.is_empty() {
                if has_prev {
                    w += 5.0;
                }
                w += self.ctx.measure_text_width(sub, 10.5, false).ceil() + 4.0;
            }
        }
        w += 2.0;
        let min_w = if st.min_width_dip.is_finite() {
            st.min_width_dip.max(0.0)
        } else {
            0.0
        };
        w.max(min_w).clamp(36.0, 260.0)
    }

    fn ensure_attached_and_layout(self: &Rc<Self>, force_paint: bool) {
        if !self.visible.get() {
            return;
        }
        let Ok(tray) = (unsafe { FindWindowW(w!("Shell_TrayWnd"), None) }) else {
            return;
        };
        if tray.is_invalid() || !unsafe { IsWindow(Some(tray)).as_bool() } {
            return;
        }
        if !self.ensure_capsule_window(tray) {
            return;
        }
        let hwnd = self.capsule_hwnd.get();

        let dpi = unsafe { GetDpiForWindow(tray) }.max(96);
        let dpi_changed = self.dpi.replace(dpi) != dpi;
        let scale = dpi as f32 / 96.0;

        let mut tray_client = RECT::default();
        if unsafe { GetClientRect(tray, &mut tray_client) }.is_err() {
            return;
        }
        let tray_h = tray_client.bottom.max((32.0 * scale).round() as i32);
        let gap = ((4.0 * scale).round() as i32).max(4);

        let logical_w = self.compute_logical_width();
        let mut phys_w = (logical_w * scale).ceil() as i32;

        // Right anchor = TrayNotifyWnd.left - gap
        let mut right = tray_client.right - gap;
        if let Ok(notify_hwnd) = unsafe { FindWindowExW(Some(tray), None, w!("TrayNotifyWnd"), None) }
        {
            if let Some(nr) = child_rect_in_tray(tray, notify_hwnd) {
                right = nr.left - gap;
            }
        }

        // Left boundary = ReBarWindow32.right + gap
        let mut left_limit = gap;
        if let Ok(rebar_hwnd) = unsafe { FindWindowExW(Some(tray), None, w!("ReBarWindow32"), None) }
        {
            if let Some(rr) = child_rect_in_tray(tray, rebar_hwnd) {
                left_limit = rr.right + gap;
            }
        }

        // Collect right-side sibling obstacles (AgentSpeed + lexicographically greater WinShun widgets).
        // On Win11 26H2, opening Quick Settings (Win+A) causes `GetWindow(tray, GW_CHILD)` to return
        // NULL, while `FindWindowExW(tray, None, class_name, None)` still succeeds. We detect
        // suppressed enumeration (`!saw_self`) and fall back to probing cached obstacles via
        // `FindWindowExW` (and never blindly jump if enumeration failed with zero known obstacles).
        let mut obstacles: Vec<(i32, i32)> = Vec::new();
        let mut fresh_obstacles: Vec<(HWND, String)> = Vec::new();
        let mut fresh_siblings: Vec<(HWND, String)> = Vec::new();
        let mut saw_self = false;
        let mut child = unsafe { GetWindow(tray, GW_CHILD) }.ok();
        let mut name_buf = [0u16; 128];
        while let Some(c) = child {
            if c == hwnd {
                saw_self = true;
            } else {
                let len = unsafe { GetClassNameW(c, &mut name_buf) } as usize;
                if len > 0 {
                    let cls = String::from_utf16_lossy(&name_buf[..len]);
                    if cls.starts_with("WinShun.TaskbarWidget.") {
                        fresh_siblings.push((c, cls.clone()));
                    }
                    if is_obstacle_class(&cls, &self.class_name) {
                        fresh_obstacles.push((c, cls));
                        if unsafe { IsWindowVisible(c).as_bool() } {
                            if let Some(cr) = child_rect_in_tray(tray, c) {
                                if cr.right > cr.left {
                                    obstacles.push((cr.left, cr.right));
                                }
                            }
                        }
                    }
                }
            }
            child = unsafe { GetWindow(c, GW_HWNDNEXT) }.ok();
        }

        if saw_self {
            *self.known_obstacles.borrow_mut() = fresh_obstacles;
            *self.known_siblings.borrow_mut() = fresh_siblings;
        } else {
            // Child enumeration suppressed (e.g. Win11 Quick Settings flyout open):
            // query live rects of cached obstacles via `FindWindowExW` (plus AgentSpeed).
            let mut probe_list = self.known_obstacles.borrow().clone();
            if !probe_list
                .iter()
                .any(|(_, cls)| cls == "AgentSpeed.TaskbarWidget")
            {
                probe_list.push((HWND::default(), "AgentSpeed.TaskbarWidget".to_string()));
            }
            let mut refreshed_obstacles: Vec<(HWND, String)> = Vec::new();
            for (cached_hwnd, cls) in probe_list {
                let cls_w = HSTRING::from(&cls);
                let live = unsafe {
                    FindWindowExW(Some(tray), None, PCWSTR(cls_w.as_ptr()), None)
                }
                .ok()
                .filter(|h| !h.is_invalid())
                .or_else(|| {
                    if !cached_hwnd.is_invalid()
                        && unsafe { IsWindow(Some(cached_hwnd)).as_bool() }
                    {
                        Some(cached_hwnd)
                    } else {
                        None
                    }
                });
                if let Some(obs_hwnd) = live {
                    refreshed_obstacles.push((obs_hwnd, cls));
                    if unsafe { IsWindowVisible(obs_hwnd).as_bool() } {
                        if let Some(cr) = child_rect_in_tray(tray, obs_hwnd) {
                            if cr.right > cr.left {
                                obstacles.push((cr.left, cr.right));
                            }
                        }
                    }
                }
            }
            if !refreshed_obstacles.is_empty() {
                *self.known_obstacles.borrow_mut() = refreshed_obstacles;
            }
            // If enumeration was suppressed AND we found no obstacles yet, freeze ONLY our
            // right edge (`prev.0 + prev.2`) so we never jump right into an unseen sibling,
            // while still allowing `phys_w` to grow leftward for wider text (zero truncation).
            let prev = self.last_rect.get();
            if obstacles.is_empty() && prev.2 > 0 && prev.3 > 0 {
                let prev_right = prev.0 + prev.2;
                if prev_right > left_limit && prev_right < right {
                    right = prev_right;
                }
            }
        }
        obstacles.sort_by(|a, b| b.1.cmp(&a.1));

        // Deterministic left-shift avoidance:
        // Every right-priority obstacle (`AgentSpeed.TaskbarWidget` or lexicographically
        // greater `WinShun.TaskbarWidget.*`) strictly owns the space to our right, so we
        // always stay to the left of its left edge (preventing slot inversion after restarts).
        for &(ol, or) in &obstacles {
            if or > left_limit && ol < tray_client.right {
                if right > ol - gap {
                    right = ol - gap;
                }
            }
        }

        let avail = right - left_limit;
        let min_w = (36.0 * scale).round() as i32;
        if avail < min_w {
            // Insufficient horizontal space; hide temporarily without changing desired `visible`
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            return;
        }
        if phys_w > avail {
            phys_w = avail;
        }
        let x = right - phys_w;
        let y = 0;

        let new_rect = (x, y, phys_w, tray_h);
        let moved_or_resized = self.last_rect.get() != new_rect;
        if moved_or_resized {
            self.last_rect.set(new_rect);
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_TOP),
                    x,
                    y,
                    phys_w,
                    tray_h,
                    SWP_NOACTIVATE,
                );
            }
        } else if saw_self && xaml_bridge_above(hwnd) {
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_TOP),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
        }
        if !unsafe { IsWindowVisible(hwnd).as_bool() } {
            unsafe {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
        }

        if moved_or_resized {
            self.notify_left_siblings(tray);
        }

        if force_paint || moved_or_resized || dpi_changed {
            self.paint_capsule(phys_w, tray_h, dpi as f32);
        }
    }

    /// Asynchronously notify strictly left-side siblings (`cls < self.class_name`) so they
    /// reposition within `<1ms` when our width/position/visibility changes (acyclic DAG order).
    fn notify_left_siblings(&self, tray: HWND) {
        if self.relayout_msg == 0 {
            return;
        }
        let siblings = self.known_siblings.borrow().clone();
        for (cached_hwnd, cls) in siblings {
            if cls.as_str() >= self.class_name.as_str() {
                continue;
            }
            let target = if !cached_hwnd.is_invalid()
                && unsafe { IsWindow(Some(cached_hwnd)).as_bool() }
            {
                Some(cached_hwnd)
            } else {
                let cls_w = HSTRING::from(&cls);
                unsafe { FindWindowExW(Some(tray), None, PCWSTR(cls_w.as_ptr()), None) }
                    .ok()
                    .filter(|h| !h.is_invalid())
            };
            if let Some(sib_hwnd) = target {
                unsafe {
                    let _ = PostMessageW(Some(sib_hwnd), self.relayout_msg, WPARAM(0), LPARAM(0));
                }
            }
        }
    }

    fn paint_capsule(&self, phys_w: i32, phys_h: i32, dpi: f32) {
        let hwnd = self.capsule_hwnd.get();
        if hwnd.is_invalid() || phys_w <= 0 || phys_h <= 0 {
            return;
        }
        let theme = self.theme.get();
        let hover = self.hover.get();
        let state = self.state.borrow().clone();

        let mut dc = self.dc_canvas.borrow_mut();
        let res = dc.render(&self.ctx, phys_w, phys_h, dpi, |c| {
            let w = c.width();
            let h = c.height();
            let pill_h = (h - 8.0).clamp(24.0, h - 4.0);
            let pill_y = (h - pill_h) * 0.5;
            let pill = Rect::new(1.0, pill_y, (w - 2.0).max(1.0), pill_h);
            let rad = 7.5_f32.min(pill_h * 0.5);

            // Background pill (subtle tint when highlighted or hovered)
            if let Some(bg_hex) = state.highlight_bg_rgb {
                let a = if hover { 0.28 } else { 0.19 };
                c.fill_round_rect(pill, rad, rgba(bg_hex, a));
                c.stroke_round_rect(pill.inset(0.5), (rad - 0.5).max(0.0), rgba(bg_hex, 0.45), 1.0);
            } else if hover {
                c.fill_round_rect(pill, rad, theme.pill_hover);
                c.stroke_round_rect(pill.inset(0.5), (rad - 0.5).max(0.0), theme.pill_border, 1.0);
            } else if theme.pill_bg.a > 0.0 {
                c.fill_round_rect(pill, rad, theme.pill_bg);
            }

            let accent = state.accent_rgb.map(rgb).unwrap_or(theme.accent);
            let primary_fg = if state.highlight_bg_rgb.is_some() {
                accent
            } else {
                theme.text_primary
            };

            let main_measured = if !state.text.is_empty() {
                c.measure_text_width(&state.text, 12.0, true).ceil()
            } else {
                0.0
            };
            let sub_measured = state
                .sub_text
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|s| c.measure_text_width(s, 10.5, false).ceil())
                .unwrap_or(0.0);

            // Compute natural content width to horizontally center inside min_width_dip capsules.
            let mut content_w = 0.0_f32;
            let mut count_prev = false;
            if state.dot_rgb.is_some() {
                content_w += 7.0;
                count_prev = true;
            }
            if state.ring_ratio.is_some() {
                if count_prev {
                    content_w += 5.0;
                }
                content_w += 15.0;
                count_prev = true;
            } else if state.icon_glyph.is_some() {
                if count_prev {
                    content_w += 5.0;
                }
                content_w += 14.0;
                count_prev = true;
            }
            if main_measured > 0.0 {
                if count_prev {
                    content_w += 5.0;
                }
                content_w += main_measured;
                count_prev = true;
            }
            if sub_measured > 0.0 {
                if count_prev {
                    content_w += 5.0;
                }
                content_w += sub_measured;
            }

            let right_edge = pill.right() - 7.0;
            let inner_avail = (right_edge - (pill.x + 9.0)).max(0.0);
            let mut cur_x = pill.x + 9.0 + ((inner_avail - content_w) * 0.5).max(0.0);
            let cy = pill.y + pill.h * 0.5;
            let mut has_prev = false;

            if let Some(dot_hex) = state.dot_rgb {
                c.fill_circle(cur_x + 3.5, cy, 3.2, rgb(dot_hex));
                cur_x += 7.0;
                has_prev = true;
            }

            if let Some(ratio) = state.ring_ratio {
                if has_prev {
                    cur_x += 5.0;
                }
                let ring_col = state.ring_rgb.map(rgb).unwrap_or(accent);
                c.mini_ring(
                    cur_x + 7.5,
                    cy,
                    6.0,
                    2.0,
                    ratio,
                    ring_col,
                    with_alpha(theme.text_primary, 0.16),
                );
                cur_x += 15.0;
                has_prev = true;
            } else if let Some(glyph) = state.icon_glyph {
                if has_prev {
                    cur_x += 5.0;
                }
                c.glyph(
                    glyph,
                    Rect::new(cur_x, pill.y, 14.0, pill.h),
                    13.0,
                    accent,
                );
                cur_x += 14.0;
                has_prev = true;
            }

            if !state.text.is_empty() && cur_x < right_edge {
                if has_prev {
                    cur_x += 5.0;
                }
                let sub_reserve = if sub_measured > 0.0 {
                    sub_measured + 5.0
                } else {
                    0.0
                };
                let avail_main = (right_edge - cur_x - sub_reserve).max(16.0);
                let text_w = main_measured.min(avail_main);
                let draw_w = (main_measured + 4.0).min(avail_main + 4.0);
                c.text(
                    &state.text,
                    Rect::new(cur_x, pill.y, draw_w, pill.h),
                    12.0,
                    true,
                    Align::Left,
                    primary_fg,
                );
                cur_x += text_w;
            }

            if let Some(ref sub) = state.sub_text {
                if !sub.is_empty() && cur_x + 6.0 < right_edge {
                    cur_x += 5.0;
                    let sub_avail = (right_edge - cur_x + 3.0).max(0.0);
                    c.text(
                        sub,
                        Rect::new(cur_x, pill.y + 0.5, sub_avail, pill.h),
                        10.5,
                        false,
                        Align::Left,
                        theme.text_secondary,
                    );
                }
            }
        });
        if res.is_ok() {
            // Guarantee every pixel across the full taskbar-height capsule (including top/bottom
            // Fitts's-law margins and transparent idle pills) has alpha >= 1 so Win32
            // `UpdateLayeredWindow(..., ULW_ALPHA)` never treats the capsule as click-through.
            dc.ensure_min_alpha(1);
            let _ = dc.commit_layered_in_place(hwnd, 255);
        }
    }

    fn drain_dispatcher(&self) {
        let tasks: Vec<Box<dyn FnOnce() + Send>> = {
            let Ok(mut q) = self.queue.lock() else {
                return;
            };
            q.drain(..).collect()
        };
        for task in tasks {
            task();
        }
    }

    fn handle_theme_change(self: &Rc<Self>) {
        let new_theme = Theme::current_system();
        if self.theme.get().dark != new_theme.dark {
            self.theme.set(new_theme);
            if let Ok(mut cbs) = self.callbacks.try_borrow_mut() {
                if let Some(ref mut cb) = cbs.on_theme_change {
                    cb(new_theme);
                }
            }
            if self.visible.get() {
                self.ensure_attached_and_layout(true);
            }
        }
    }
}

fn is_obstacle_class(cls: &str, self_class: &str) -> bool {
    if cls == "AgentSpeed.TaskbarWidget" {
        return true;
    }
    if cls.starts_with("WinShun.TaskbarWidget.") {
        return cls > self_class;
    }
    false
}

/// Returns `true` if `DesktopWindowContentBridge` slipped above `hwnd` in Z-order.
fn xaml_bridge_above(hwnd: HWND) -> bool {
    let mut prev = unsafe { GetWindow(hwnd, GW_HWNDPREV) }.ok();
    let mut name_buf = [0u16; 96];
    let mut steps = 0;
    while let Some(p) = prev {
        steps += 1;
        if steps > 16 {
            break;
        }
        let len = unsafe { GetClassNameW(p, &mut name_buf) } as usize;
        if len > 0 {
            let cls = String::from_utf16_lossy(&name_buf[..len]);
            if cls == "Windows.UI.Composition.DesktopWindowContentBridge" {
                return true;
            }
        }
        prev = unsafe { GetWindow(p, GW_HWNDPREV) }.ok();
    }
    false
}

fn child_rect_in_tray(tray: HWND, child: HWND) -> Option<RECT> {
    let mut r = RECT::default();
    if unsafe { GetWindowRect(child, &mut r) }.is_err() {
        return None;
    }
    let mut pts = [
        POINT {
            x: r.left,
            y: r.top,
        },
        POINT {
            x: r.right,
            y: r.bottom,
        },
    ];
    unsafe {
        let _ = MapWindowPoints(None, Some(tray), &mut pts);
    }
    Some(RECT {
        left: pts[0].x,
        top: pts[0].y,
        right: pts[1].x,
        bottom: pts[1].y,
    })
}

/// Run the Win32 message loop on the UI thread until [`UiDispatcher::quit`] is called.
pub fn run_message_loop() {
    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

unsafe fn inner_from_hwnd(hwnd: HWND) -> Option<Rc<CapsuleInner>> {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const CapsuleInner;
    if ptr.is_null() {
        return None;
    }
    Rc::increment_strong_count(ptr);
    Some(Rc::from_raw(ptr))
}

unsafe extern "system" fn host_wnd_proc(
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

    if msg == WM_APP_WAKE {
        inner.drain_dispatcher();
        return LRESULT(0);
    }
    if msg == WM_APP_QUIT {
        PostQuitMessage(0);
        return LRESULT(0);
    }
    if inner.taskbar_created_msg != 0 && msg == inner.taskbar_created_msg {
        inner.tray_hwnd.set(HWND::default());
        inner.capsule_hwnd.set(HWND::default());
        inner.last_rect.set((-1, -1, 0, 0));
        inner.known_obstacles.borrow_mut().clear();
        inner.known_siblings.borrow_mut().clear();
        inner.ensure_attached_and_layout(true);
        return LRESULT(0);
    }

    match msg {
        WM_TIMER if wparam.0 == TIMER_LAYOUT_ID => {
            if inner.visible.get() {
                inner.ensure_attached_and_layout(false);
            }
            LRESULT(0)
        }
        WM_SETTINGCHANGE => {
            let should_check = if lparam.0 == 0 {
                true
            } else {
                let s = PCWSTR(lparam.0 as *const u16).to_string().unwrap_or_default();
                s.is_empty() || s.eq_ignore_ascii_case("ImmersiveColorSet")
            };
            if should_check {
                inner.handle_theme_change();
            }
            LRESULT(0)
        }
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            if inner.visible.get() {
                inner.ensure_attached_and_layout(true);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            let _ = KillTimer(Some(hwnd), TIMER_LAYOUT_ID);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe extern "system" fn capsule_wnd_proc(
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

    if inner.relayout_msg != 0 && msg == inner.relayout_msg {
        if inner.visible.get() {
            inner.ensure_attached_and_layout(false);
        }
        return LRESULT(0);
    }

    match msg {
        WM_SETCURSOR => {
            if let Ok(cur) = LoadCursorW(None, IDC_HAND) {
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
            if !inner.hover.replace(true) {
                let (_, _, w, h) = inner.last_rect.get();
                inner.paint_capsule(w, h, inner.dpi.get() as f32);
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            inner.tracking_mouse.set(false);
            if inner.hover.replace(false) {
                let (_, _, w, h) = inner.last_rect.get();
                inner.paint_capsule(w, h, inner.dpi.get() as f32);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let mut r = RECT::default();
            if GetWindowRect(hwnd, &mut r).is_ok() {
                if let Ok(mut cbs) = inner.callbacks.try_borrow_mut() {
                    if let Some(ref mut cb) = cbs.on_click {
                        cb(r);
                    }
                }
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            let mut pt = POINT {
                x: (lparam.0 & 0xFFFF) as i16 as i32,
                y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
            };
            let _ = ClientToScreen(hwnd, &mut pt);
            if let Ok(mut cbs) = inner.callbacks.try_borrow_mut() {
                if let Some(ref mut cb) = cbs.on_right_click {
                    cb(pt);
                }
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
