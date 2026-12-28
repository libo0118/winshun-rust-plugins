#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod data;
mod maofan;
mod state;
#[cfg(windows)]
mod ui;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use ws_plugin_kit::rpc::{
    log_stderr, run_stdio_loop, ActionParams, ActionResult, AppearanceParams, Effect,
    InitializeParams, InitializeResult, PluginHandler, QueryItem, QueryItemAction, QueryItemOpen,
    QueryParams, QueryResult, RpcSender, TrayMenuItem, TrayMenuResult,
};
use ws_plugin_kit::win32::{
    copy_to_clipboard, is_on_subnet, resolve_data_dir, HttpCancel, SubnetWatcher, WinHttpClient,
};

use crate::data::{
    clean_copy_value, sanitize_url, sms_list_url, trim_chars, widget_summary_url, widget_wait_url,
    SmsPageResponse, WaitResult, WidgetSummary, DEFAULT_CPE_URL,
};
use crate::maofan::fetch_maofan;
#[cfg(windows)]
use crate::maofan::HostRange;
use crate::state::{
    ActiveTab, AppState, OtpAlert, PluginSettings, QueryItem as StateQueryItem, SharedAppState,
    SmsFilter,
};

#[cfg(windows)]
use std::cell::RefCell;
#[cfg(windows)]
use std::rc::Rc;
#[cfg(windows)]
use ws_plugin_kit::d2d::{D2dContext, Theme};
#[cfg(windows)]
use ws_plugin_kit::popup::{ActionId, PopupCallbacks, PopupWindow};
#[cfg(windows)]
use ws_plugin_kit::taskbar::{
    run_message_loop, CapsuleState, TaskbarCallbacks, TaskbarCapsule, UiDispatcher,
};

const PLUGIN_ID: &str = "libo0118.cpe-traffic";
const PLUGIN_NAME: &str = "CPE 与路由器流量监控";
const PLUGIN_VERSION: &str = "0.1.0";

const SUMMARY_TIMEOUT_MS: u32 = 6_000;
const WAIT_SEC: u32 = 45;
const WAIT_TIMEOUT_MS: u32 = 55_000;
const SMS_TIMEOUT_MS: u32 = 6_000;
const SMS_PAGE_SIZE: u32 = 24;
const PANEL_REFRESH_INTERVAL: Duration = Duration::from_secs(15);
const ON_DEMAND_STALE_SEC: i64 = 12;

fn now_unix_sec() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn in_office_subnet(prefix: &str) -> bool {
    let p = prefix.trim();
    if p.is_empty() {
        true
    } else {
        is_on_subnet(p)
    }
}

fn convert_query_item(src: StateQueryItem) -> QueryItem {
    QueryItem {
        id: src.id,
        title: src.title,
        subtitle: if src.subtitle.is_empty() {
            None
        } else {
            Some(src.subtitle)
        },
        icon: if src.icon.is_empty() {
            None
        } else {
            Some(src.icon)
        },
        score: Some(src.score.max(0) as u32),
        copy: src.copy,
        open: src.open.map(|o| QueryItemOpen {
            path: o.path,
            url: o.url,
        }),
        actions: src
            .actions
            .into_iter()
            .map(|a| QueryItemAction {
                id: a.id,
                title: a.title,
                key: a.key,
            })
            .collect(),
        valid: Some(src.valid),
        data: src.data,
        ..Default::default()
    }
}

fn parse_wait_response(status: u16, body: &str) -> Result<WaitResult, String> {
    match status {
        204 => Ok(WaitResult::Unchanged),
        200 => Ok(WaitResult::Changed(WidgetSummary::from_json(body)?)),
        code => Err(format!("wait HTTP {code}")),
    }
}

#[derive(Default)]
struct PollWake {
    dirty: bool,
    force_summary: bool,
}

#[cfg(windows)]
enum UiCmd {
    SyncCapsule,
    InvalidatePopup,
    ShowPanel(ActiveTab),
    SetThemeDark(bool),
}

#[cfg(windows)]
struct UiHandles {
    core: Arc<AppCore>,
    capsule: TaskbarCapsule,
    popup: PopupWindow,
}

#[cfg(windows)]
thread_local! {
    static UI_HANDLES: RefCell<Option<UiHandles>> = const { RefCell::new(None) };
}

#[cfg(windows)]
fn dispatch_ui_cmd(cmd: UiCmd) {
    UI_HANDLES.with(|slot| {
        let borrow = slot.borrow();
        let Some(ref h) = *borrow else {
            return;
        };
        match cmd {
            UiCmd::SyncCapsule => sync_capsule_now(&h.capsule, &h.core.state),
            UiCmd::InvalidatePopup => h.popup.invalidate(),
            UiCmd::ShowPanel(tab) => open_popup_for_tab(&h.core, &h.popup, &h.capsule, tab),
            UiCmd::SetThemeDark(dark) => {
                h.popup.set_theme(Theme::for_mode(dark));
                h.capsule.refresh();
            }
        }
    });
}

struct AppCore {
    state: SharedAppState,
    http: Arc<WinHttpClient>,
    poll_cancel: HttpCancel,
    demand_cancel: HttpCancel,
    stop_flag: AtomicBool,
    workers_started: AtomicBool,
    poll_wake: (Mutex<PollWake>, Condvar),
    panel_wake: (Mutex<bool>, Condvar),
    stop_signal: (Mutex<bool>, Condvar),
    popup_open: AtomicBool,
    rpc_sender: Mutex<Option<RpcSender>>,
    watcher: Mutex<Option<SubnetWatcher>>,
    #[cfg(windows)]
    ui_tx: Mutex<Option<UiDispatcher>>,
}

impl AppCore {
    fn new(state: SharedAppState, http: Arc<WinHttpClient>) -> Arc<Self> {
        Arc::new(Self {
            state,
            http,
            poll_cancel: HttpCancel::new(),
            demand_cancel: HttpCancel::new(),
            stop_flag: AtomicBool::new(false),
            workers_started: AtomicBool::new(false),
            poll_wake: (Mutex::new(PollWake::default()), Condvar::new()),
            panel_wake: (Mutex::new(false), Condvar::new()),
            stop_signal: (Mutex::new(false), Condvar::new()),
            popup_open: AtomicBool::new(false),
            rpc_sender: Mutex::new(None),
            watcher: Mutex::new(None),
            #[cfg(windows)]
            ui_tx: Mutex::new(None),
        })
    }

    fn is_stopped(&self) -> bool {
        self.stop_flag.load(Ordering::SeqCst)
    }

    fn set_rpc_sender(&self, sender: RpcSender) {
        if let Ok(mut g) = self.rpc_sender.lock() {
            *g = Some(sender);
        }
    }

    #[cfg(windows)]
    fn attach_ui_dispatcher(&self, tx: UiDispatcher) {
        if let Ok(mut g) = self.ui_tx.lock() {
            *g = Some(tx);
        }
    }

    #[cfg(windows)]
    fn send_ui(&self, cmd: UiCmd) {
        if let Some(tx) = self.ui_tx.lock().ok().and_then(|g| g.clone()) {
            tx.post(move || dispatch_ui_cmd(cmd));
        }
    }

    fn sync_capsule(&self) {
        #[cfg(windows)]
        self.send_ui(UiCmd::SyncCapsule);
    }

    fn invalidate_popup(&self) {
        #[cfg(windows)]
        self.send_ui(UiCmd::InvalidatePopup);
    }

    fn show_panel(&self, tab: ActiveTab) {
        #[cfg(windows)]
        self.send_ui(UiCmd::ShowPanel(tab));
        #[cfg(not(windows))]
        {
            let _ = tab;
        }
    }

    fn apply_theme(&self, dark: bool) {
        #[cfg(windows)]
        self.send_ui(UiCmd::SetThemeDark(dark));
        #[cfg(not(windows))]
        {
            let _ = dark;
        }
    }

    fn wake_poll(&self, force_summary: bool) {
        if let Ok(mut g) = self.poll_wake.0.lock() {
            g.dirty = true;
            if force_summary {
                g.force_summary = true;
            }
            self.poll_wake.1.notify_all();
        }
        self.poll_cancel.abort();
    }

    #[cfg(windows)]
    fn wake_panel_refresh(&self) {
        if let Ok(mut g) = self.panel_wake.0.lock() {
            *g = true;
            self.panel_wake.1.notify_all();
        }
    }

    fn wait_interruptible(&self, dur: Duration) -> bool {
        if self.is_stopped() {
            return true;
        }
        let Ok(guard) = self.stop_signal.0.lock() else {
            return self.is_stopped();
        };
        if *guard {
            return true;
        }
        let (g, _) = self
            .stop_signal
            .1
            .wait_timeout_while(guard, dur, |stopped| !*stopped)
            .unwrap_or_else(|e| e.into_inner());
        *g || self.is_stopped()
    }

    fn schedule_ui_timer(
        self: &Arc<Self>,
        delay: Duration,
        f: impl FnOnce(&Arc<Self>) + Send + 'static,
    ) {
        let core = Arc::clone(self);
        thread::spawn(move || {
            if !core.wait_interruptible(delay) {
                f(&core);
            }
        });
    }

    fn shutdown(&self) {
        if self.stop_flag.swap(true, Ordering::SeqCst) {
            return;
        }
        self.popup_open.store(false, Ordering::SeqCst);
        self.poll_cancel.abort();
        self.demand_cancel.abort();

        if let Ok(mut g) = self.poll_wake.0.lock() {
            g.dirty = true;
            self.poll_wake.1.notify_all();
        }
        if let Ok(mut g) = self.panel_wake.0.lock() {
            *g = true;
            self.panel_wake.1.notify_all();
        }
        if let Ok(mut g) = self.stop_signal.0.lock() {
            *g = true;
            self.stop_signal.1.notify_all();
        }

        if let Ok(mut w) = self.watcher.lock() {
            *w = None;
        }

        #[cfg(windows)]
        {
            if let Some(tx) = self.ui_tx.lock().ok().and_then(|g| g.clone()) {
                tx.quit();
            }
        }
    }

    fn start_workers(self: &Arc<Self>) {
        if self.workers_started.swap(true, Ordering::SeqCst) || self.is_stopped() {
            return;
        }

        let core_w = Arc::clone(self);
        match SubnetWatcher::start(400, move || {
            core_w.wake_poll(true);
        }) {
            Ok(w) => {
                if let Ok(mut slot) = self.watcher.lock() {
                    *slot = Some(w);
                }
            }
            Err(e) => {
                log_stderr(&format!("[cpe-traffic] SubnetWatcher failed: {e}"));
            }
        }

        let core_p = Arc::clone(self);
        let _ = thread::Builder::new()
            .name("cpe-poll".to_string())
            .spawn(move || core_p.run_poll_loop());

        let core_r = Arc::clone(self);
        let _ = thread::Builder::new()
            .name("cpe-panel-refresh".to_string())
            .spawn(move || core_r.run_panel_refresh_loop());
    }

    fn run_poll_loop(self: Arc<Self>) {
        let mut backoff_sec: u64 = 3;
        let mut need_summary = true;

        loop {
            if self.is_stopped() {
                break;
            }

            let (subnet, cpe_url, prev_rev) = {
                let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                (
                    st.settings.office_subnet.clone(),
                    st.settings.cpe_base_url(),
                    st.last_rev,
                )
            };

            if !in_office_subnet(&subnet) {
                let changed = {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.enter_offline()
                };
                if changed {
                    self.sync_capsule();
                    self.invalidate_popup();
                    self.notify_rpc_refresh();
                }
                need_summary = true;
                backoff_sec = 3;
                // Sleep until subnet/settings/shutdown event (safety re-check every 30s is local-only).
                let forced = self.wait_poll_event(Duration::from_secs(30));
                if forced {
                    need_summary = true;
                }
                continue;
            }

            self.poll_cancel.reset();
            if self.is_stopped() {
                break;
            }

            if need_summary || prev_rev == 0 {
                let url = widget_summary_url(&cpe_url, false);
                match self
                    .http
                    .get_text(&url, SUMMARY_TIMEOUT_MS, Some(&self.poll_cancel))
                {
                    Ok((200, body)) => match WidgetSummary::from_json(&body) {
                        Ok(summary) => {
                            self.handle_summary(summary);
                            need_summary = false;
                            backoff_sec = 3;
                            continue;
                        }
                        Err(e) => {
                            log_stderr(&format!("[cpe-traffic] summary parse error: {e}"));
                        }
                    },
                    Ok((status, _)) => {
                        log_stderr(&format!("[cpe-traffic] summary HTTP {status}"));
                    }
                    Err(e) => {
                        if self.is_stopped() {
                            break;
                        }
                        if self.take_poll_dirty() {
                            need_summary = true;
                            continue;
                        }
                        log_stderr(&format!("[cpe-traffic] summary error: {e}"));
                    }
                }
                let forced = self.wait_poll_event(Duration::from_secs(backoff_sec));
                backoff_sec = (backoff_sec * 2).min(30);
                if forced {
                    backoff_sec = 3;
                    need_summary = true;
                }
                continue;
            }

            let wait_url = widget_wait_url(&cpe_url, prev_rev, WAIT_SEC, false);
            match self
                .http
                .get_text(&wait_url, WAIT_TIMEOUT_MS, Some(&self.poll_cancel))
            {
                Ok((status, body)) => match parse_wait_response(status, &body) {
                    Ok(WaitResult::Unchanged) => {
                        backoff_sec = 3;
                        continue;
                    }
                    Ok(WaitResult::Changed(summary)) => {
                        self.handle_summary(summary);
                        backoff_sec = 3;
                        continue;
                    }
                    Err(e) => {
                        log_stderr(&format!("[cpe-traffic] wait parse/status error: {e}"));
                    }
                },
                Err(e) => {
                    if self.is_stopped() {
                        break;
                    }
                    if self.take_poll_dirty() {
                        need_summary = true;
                        backoff_sec = 3;
                        continue;
                    }
                    log_stderr(&format!("[cpe-traffic] wait error: {e}"));
                }
            }

            let forced = self.wait_poll_event(Duration::from_secs(backoff_sec));
            backoff_sec = (backoff_sec * 2).min(30);
            if forced {
                need_summary = true;
                backoff_sec = 3;
            }
        }
    }

    fn take_poll_dirty(&self) -> bool {
        if let Ok(mut g) = self.poll_wake.0.lock() {
            let was = g.dirty || g.force_summary;
            g.dirty = false;
            g.force_summary = false;
            was
        } else {
            false
        }
    }

    fn wait_poll_event(&self, dur: Duration) -> bool {
        let Ok(mut guard) = self.poll_wake.0.lock() else {
            return false;
        };
        if guard.dirty || self.is_stopped() {
            let force = guard.force_summary;
            guard.dirty = false;
            guard.force_summary = false;
            return force;
        }
        let (mut g, _) = self
            .poll_wake
            .1
            .wait_timeout_while(guard, dur, |w| !w.dirty && !self.is_stopped())
            .unwrap_or_else(|e| e.into_inner());
        let force = g.force_summary;
        g.dirty = false;
        g.force_summary = false;
        force
    }

    fn handle_summary(self: &Arc<Self>, summary: WidgetSummary) {
        let now = now_unix_sec();
        let alert = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let _ = st.clear_expired_highlight(now);
            st.apply_summary(summary, now)
        };

        if let Some(alert) = alert {
            self.handle_otp_alert(&alert, now);
        }

        self.sync_capsule();
        self.invalidate_popup();
        self.notify_rpc_refresh();
    }

    fn handle_otp_alert(self: &Arc<Self>, alert: &OtpAlert, now: i64) {
        if alert.should_copy {
            if let Err(e) = copy_to_clipboard(&alert.code) {
                log_stderr(&format!("[cpe-traffic] auto-copy OTP failed: {e}"));
            }
        }
        if alert.should_notify {
            let sender = self.rpc_sender.lock().ok().and_then(|g| g.clone());
            if let Some(rpc) = sender {
                let title = format!("CPE 验证码 · {}", alert.code);
                let body = if alert.snippet.trim().is_empty() {
                    format!("来自 {}", alert.sender)
                } else {
                    format!("{}：{}", alert.sender, trim_chars(&alert.snippet, 48))
                };
                let _ = rpc.notify_toast(
                    title,
                    body,
                    vec![
                        Effect::copy(alert.code.clone()),
                        Effect::notify(format!("已复制验证码 {}", alert.code)),
                    ],
                );
            }
        }

        let wait_sec = (alert.highlight_until_sec - now).max(1) as u64 + 1;
        self.schedule_ui_timer(Duration::from_secs(wait_sec), |core| {
            let changed = {
                let mut st = core.state.lock().unwrap_or_else(|e| e.into_inner());
                st.clear_expired_highlight(now_unix_sec())
            };
            if changed {
                core.sync_capsule();
            }
            core.invalidate_popup();
        });
    }

    fn notify_rpc_refresh(&self) {
        let sender = self.rpc_sender.lock().ok().and_then(|g| g.clone());
        if let Some(rpc) = sender {
            let _ = rpc.refresh();
        }
    }

    fn run_panel_refresh_loop(self: Arc<Self>) {
        loop {
            if self.is_stopped() {
                break;
            }
            if !self.popup_open.load(Ordering::SeqCst) {
                let Ok(guard) = self.panel_wake.0.lock() else {
                    break;
                };
                let mut g = self
                    .panel_wake
                    .1
                    .wait_while(guard, |dirty| {
                        !*dirty && !self.popup_open.load(Ordering::SeqCst) && !self.is_stopped()
                    })
                    .unwrap_or_else(|e| e.into_inner());
                *g = false;
                continue;
            }

            let (in_office, tab) = {
                let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                (st.in_office, st.active_tab)
            };
            if in_office {
                match tab {
                    ActiveTab::Overview | ActiveTab::Hosts => self.trigger_maofan_fetch(false),
                    ActiveTab::Sms => self.trigger_sms_fetch(false),
                }
            }

            let Ok(guard) = self.panel_wake.0.lock() else {
                break;
            };
            let (mut g, _) = self
                .panel_wake
                .1
                .wait_timeout_while(guard, PANEL_REFRESH_INTERVAL, |dirty| {
                    !*dirty && self.popup_open.load(Ordering::SeqCst) && !self.is_stopped()
                })
                .unwrap_or_else(|e| e.into_inner());
            *g = false;
        }
    }

    fn trigger_maofan_fetch(self: &Arc<Self>, force: bool) {
        if self.is_stopped() {
            return;
        }
        let now = now_unix_sec();
        let (cpe_url, ssh_alias) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.in_office || st.maofan_busy {
                return;
            }
            if !force && st.maofan.is_some() && (now - st.maofan_at_sec) < ON_DEMAND_STALE_SEC {
                return;
            }
            st.maofan_busy = true;
            st.maofan_err.clear();
            (st.settings.cpe_base_url(), st.settings.ssh_alias())
        };
        self.invalidate_popup();

        let core = Arc::clone(self);
        thread::spawn(move || {
            let res = fetch_maofan(&core.http, &cpe_url, &ssh_alias, Some(&core.demand_cancel));
            {
                let mut st = core.state.lock().unwrap_or_else(|e| e.into_inner());
                st.maofan_busy = false;
                match res {
                    Ok(snap) => {
                        st.maofan = Some(snap);
                        st.maofan_at_sec = now_unix_sec();
                        st.maofan_err.clear();
                    }
                    Err(e) => {
                        if !core.is_stopped() {
                            st.maofan_err = e;
                        }
                    }
                }
            }
            if !core.is_stopped() {
                core.invalidate_popup();
                core.notify_rpc_refresh();
            }
        });
    }

    fn trigger_sms_fetch(self: &Arc<Self>, force: bool) {
        if self.is_stopped() {
            return;
        }
        let now = now_unix_sec();
        let (cpe_url, otp_only) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.in_office || st.sms_busy {
                return;
            }
            if !force && !st.sms_items.is_empty() && (now - st.sms_at_sec) < ON_DEMAND_STALE_SEC {
                return;
            }
            st.sms_busy = true;
            st.sms_err.clear();
            (st.settings.cpe_base_url(), st.sms_filter == SmsFilter::Otp)
        };
        self.invalidate_popup();

        let core = Arc::clone(self);
        thread::spawn(move || {
            let url = sms_list_url(&cpe_url, otp_only, SMS_PAGE_SIZE);
            let res = core
                .http
                .get_text(&url, SMS_TIMEOUT_MS, Some(&core.demand_cancel))
                .and_then(|(status, body)| {
                    if status == 200 {
                        SmsPageResponse::from_json(&body)
                    } else {
                        Err(format!("短信接口 HTTP {status}"))
                    }
                });
            {
                let mut st = core.state.lock().unwrap_or_else(|e| e.into_inner());
                st.sms_busy = false;
                match res {
                    Ok(page) => {
                        st.sms_items = page.items;
                        st.sms_at_sec = now_unix_sec();
                        st.sms_err.clear();
                    }
                    Err(e) => {
                        if !core.is_stopped() {
                            st.sms_err = e;
                        }
                    }
                }
            }
            if !core.is_stopped() {
                core.invalidate_popup();
                core.notify_rpc_refresh();
            }
        });
    }

    fn trigger_full_refresh(self: &Arc<Self>) {
        self.demand_cancel.reset();
        self.wake_poll(true);
        self.trigger_maofan_fetch(true);
        self.trigger_sms_fetch(true);
    }

    fn open_url_smart(&self, raw_url: &str) {
        let url = sanitize_url(raw_url, DEFAULT_CPE_URL);
        let sender = self.rpc_sender.lock().ok().and_then(|g| g.clone());
        if let Some(rpc) = sender {
            if rpc.open_url(&url).is_ok() {
                return;
            }
        }
        open_url_os(&url);
    }
}

#[cfg(windows)]
fn open_url_os(url: &str) {
    use windows::core::{w, HSTRING, PCWSTR};
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let url_w = HSTRING::from(url);
    unsafe {
        let _ = ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(url_w.as_ptr()),
            None,
            None,
            SW_SHOWNORMAL,
        );
    }
}

#[cfg(not(windows))]
fn open_url_os(_url: &str) {}

struct CpeHandler {
    core: Arc<AppCore>,
}

impl PluginHandler for CpeHandler {
    fn on_initialize(&mut self, params: InitializeParams, sender: &RpcSender) -> InitializeResult {
        self.core.set_rpc_sender(sender.clone());
        let resolved_dir = resolve_data_dir(PLUGIN_ID, params.data_dir.as_deref());
        {
            let mut st = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
            st.data_dir = Some(resolved_dir.clone());
            st.persisted = state::PersistedState::load(&resolved_dir);
            st.settings = PluginSettings::from_json_value(&params.settings);
        }
        if let Some(dark) = params.appearance.and_then(|a| a.is_dark()) {
            self.core.apply_theme(dark);
        }
        InitializeResult::new(PLUGIN_NAME).with_version(PLUGIN_VERSION)
    }

    fn on_initialized(&mut self, _sender: &RpcSender) {
        self.core.start_workers();
    }

    fn on_query(&mut self, params: QueryParams, _sender: &RpcSender) -> QueryResult {
        let now = now_unix_sec();
        let cmd = params.command.trim().to_ascii_lowercase();
        let (items, needs_rerun) = if cmd == "yzm" {
            let (in_office, need_fetch, busy) = {
                let st = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
                let stale = st.sms_items.is_empty() || (now - st.sms_at_sec) >= ON_DEMAND_STALE_SEC;
                (st.in_office, stale, st.sms_busy)
            };
            if in_office && need_fetch {
                self.core.trigger_sms_fetch(false);
            }
            let st = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
            let list = st
                .build_yzm_query(&params.text, now)
                .into_iter()
                .map(convert_query_item)
                .collect();
            (list, in_office && (busy || st.summary.is_none()))
        } else {
            let (in_office, need_maofan, need_summary, busy) = {
                let st = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
                let stale = st.maofan.is_none() || (now - st.maofan_at_sec) >= ON_DEMAND_STALE_SEC;
                (st.in_office, stale, st.summary.is_none(), st.maofan_busy)
            };
            if in_office && need_summary {
                self.core.wake_poll(true);
            }
            if in_office && need_maofan {
                self.core.trigger_maofan_fetch(false);
            }
            let st = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
            let list = st
                .build_cpe_query(&params.text, now)
                .into_iter()
                .map(convert_query_item)
                .collect();
            (list, in_office && (busy || need_summary))
        };

        let mut res = QueryResult::new(items);
        if needs_rerun {
            res = res.with_rerun(5);
        }
        res
    }

    fn on_action(&mut self, params: ActionParams, _sender: &RpcSender) -> ActionResult {
        let act = params.effective_action();
        let (cpe_url, router_url, phone) = {
            let st = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
            let phone = st
                .summary
                .as_ref()
                .map(|s| s.copy_phone().to_string())
                .unwrap_or_default();
            (
                st.settings.cpe_base_url(),
                st.settings.router_base_url(),
                phone,
            )
        };

        let item_data = params
            .item
            .as_ref()
            .and_then(|v| v.get("data"))
            .unwrap_or(&Value::Null);
        let item_kind = item_data.get("kind").and_then(Value::as_str).unwrap_or("");
        let item_copy = params
            .item
            .as_ref()
            .and_then(|v| v.get("copy"))
            .and_then(Value::as_str)
            .and_then(clean_copy_value);

        match act {
            "open-panel" => {
                let tab = if params.command.eq_ignore_ascii_case("yzm") {
                    ActiveTab::Sms
                } else {
                    ActiveTab::Overview
                };
                self.core.show_panel(tab);
                ActionResult::single(Effect::hide())
            }
            "open-cpe" => ActionResult::with_effects(vec![Effect::open_url(cpe_url), Effect::hide()]),
            "open-router" => {
                ActionResult::with_effects(vec![Effect::open_url(router_url), Effect::hide()])
            }
            "refresh" => {
                self.core.trigger_full_refresh();
                ActionResult::with_effects(vec![
                    Effect::notify("正在刷新 CPE 与路由器数据…"),
                    Effect::keep(),
                ])
            }
            "copy-phone" => {
                if phone.is_empty() {
                    ActionResult::with_effects(vec![
                        Effect::notify("暂无可复制的卡号"),
                        Effect::keep(),
                    ])
                } else {
                    ActionResult::with_effects(vec![
                        Effect::copy(phone),
                        Effect::notify("已复制当前卡号"),
                    ])
                }
            }
            "copy" => {
                if let Some(txt) = item_copy {
                    ActionResult::with_effects(vec![
                        Effect::copy(txt.clone()),
                        Effect::notify(format!("已复制 {txt}")),
                    ])
                } else {
                    ActionResult::empty()
                }
            }
            _ => match item_kind {
                "otp" => {
                    let otp_id = item_data.get("id").and_then(Value::as_i64).unwrap_or(0);
                    let code = item_data
                        .get("code")
                        .and_then(Value::as_str)
                        .or(item_copy.as_deref())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    if code.is_empty() {
                        self.core.show_panel(ActiveTab::Sms);
                        ActionResult::single(Effect::hide())
                    } else {
                        if otp_id > 0 {
                            let mut st = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
                            st.dismiss_otp(otp_id);
                        }
                        self.core.sync_capsule();
                        self.core.invalidate_popup();
                        ActionResult::with_effects(vec![
                            Effect::copy(code.clone()),
                            Effect::notify(format!("已复制验证码 {code}")),
                            Effect::hide(),
                        ])
                    }
                }
                "phone" => {
                    let val = if !phone.is_empty() {
                        phone
                    } else {
                        item_copy.unwrap_or_default()
                    };
                    if val.is_empty() {
                        ActionResult::single(Effect::notify("暂无可复制的卡号"))
                    } else {
                        ActionResult::with_effects(vec![
                            Effect::copy(val),
                            Effect::notify("已复制当前卡号"),
                            Effect::hide(),
                        ])
                    }
                }
                "host" => {
                    ActionResult::with_effects(vec![Effect::open_url(router_url), Effect::hide()])
                }
                "open-cpe" => {
                    ActionResult::with_effects(vec![Effect::open_url(cpe_url), Effect::hide()])
                }
                "refresh" => {
                    self.core.trigger_full_refresh();
                    ActionResult::with_effects(vec![
                        Effect::notify("正在刷新 CPE 与路由器数据…"),
                        Effect::keep(),
                    ])
                }
                "status" => {
                    self.core.trigger_full_refresh();
                    self.core.show_panel(ActiveTab::Overview);
                    ActionResult::single(Effect::hide())
                }
                _ => {
                    if let Some(txt) = item_copy {
                        ActionResult::with_effects(vec![
                            Effect::copy(txt.clone()),
                            Effect::notify(format!("已复制 {txt}")),
                            Effect::hide(),
                        ])
                    } else {
                        self.core.show_panel(ActiveTab::Overview);
                        ActionResult::single(Effect::hide())
                    }
                }
            },
        }
    }

    fn on_settings_changed(&mut self, settings: Value, _sender: &RpcSender) {
        let net_changed = {
            let mut st = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
            st.apply_settings(&settings)
        };
        self.core.sync_capsule();
        self.core.invalidate_popup();
        if net_changed {
            self.core.wake_poll(true);
        }
    }

    fn on_appearance(&mut self, appearance: AppearanceParams, _sender: &RpcSender) {
        if let Some(dark) = appearance.is_dark() {
            self.core.apply_theme(dark);
        }
    }

    fn on_tray_menu(&mut self, _sender: &RpcSender) -> TrayMenuResult {
        TrayMenuResult::new(vec![
            TrayMenuItem::item("open-panel", "打开流量面板"),
            TrayMenuItem::item("refresh", "立即刷新"),
            TrayMenuItem::separator(),
            TrayMenuItem::item("open-router", "打开路由器后台"),
            TrayMenuItem::item("open-cpe", "打开 CPE 面板"),
        ])
    }

    fn on_menu(&mut self, id: &str, _sender: &RpcSender) {
        match id {
            "open-panel" => self.core.show_panel(ActiveTab::Overview),
            "refresh" => self.core.trigger_full_refresh(),
            "open-router" => {
                let url = self
                    .core
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .settings
                    .router_base_url();
                self.core.open_url_smart(&url);
            }
            "open-cpe" => {
                let url = self
                    .core
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .settings
                    .cpe_base_url();
                self.core.open_url_smart(&url);
            }
            _ => {}
        }
    }

    fn on_shutdown(&mut self, _sender: &RpcSender) {
        self.core.shutdown();
    }
}

#[cfg(windows)]
fn sync_capsule_now(capsule: &TaskbarCapsule, state: &SharedAppState) {
    let view = {
        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
        let now = now_unix_sec();
        let _ = st.clear_expired_highlight(now);
        st.capsule_view(now)
    };
    if !view.visible {
        capsule.set_visible(false);
        return;
    }
    let cs = if view.is_otp {
        CapsuleState {
            icon_glyph: Some(0xE8D7),
            text: view.text,
            sub_text: None,
            accent_rgb: Some(0x34C759),
            dot_rgb: None,
            ring_ratio: None,
            ring_rgb: None,
            highlight_bg_rgb: Some(0x34C759),
            min_width_dip: 0.0,
        }
    } else if view.accent_rgb == Some(0xFF453A) {
        CapsuleState {
            icon_glyph: Some(view.glyph),
            text: view.text,
            sub_text: None,
            accent_rgb: Some(0xFF453A),
            dot_rgb: Some(0xFF453A),
            ring_ratio: None,
            ring_rgb: None,
            highlight_bg_rgb: Some(0xFF453A),
            min_width_dip: 0.0,
        }
    } else {
        CapsuleState {
            icon_glyph: Some(view.glyph),
            text: view.text,
            sub_text: None,
            accent_rgb: view.accent_rgb,
            dot_rgb: view.accent_rgb,
            ring_ratio: None,
            ring_rgb: None,
            highlight_bg_rgb: None,
            min_width_dip: 0.0,
        }
    };
    capsule.set_state(cs);
    capsule.set_visible(true);
}

#[cfg(windows)]
fn open_popup_for_tab(
    core: &Arc<AppCore>,
    popup: &PopupWindow,
    capsule: &TaskbarCapsule,
    tab: ActiveTab,
) {
    let est_h = {
        let mut st = core.state.lock().unwrap_or_else(|e| e.into_inner());
        st.active_tab = tab;
        ui::estimated_height(&st, now_unix_sec())
    };
    core.popup_open.store(true, Ordering::SeqCst);
    if let Some(rc) = capsule.screen_rect() {
        popup.show_anchored(rc, ui::PANEL_WIDTH, est_h);
    } else {
        popup.show_near_cursor(ui::PANEL_WIDTH, est_h);
    }
    core.wake_panel_refresh();
    match tab {
        ActiveTab::Overview | ActiveTab::Hosts => core.trigger_maofan_fetch(false),
        ActiveTab::Sms => core.trigger_sms_fetch(false),
    }
}

#[cfg(windows)]
fn handle_popup_action(
    core: &Arc<AppCore>,
    popup: &PopupWindow,
    capsule: &TaskbarCapsule,
    action: ActionId,
) {
    let now = now_unix_sec();
    match action {
        ui::ACT_COPY_PHONE => {
            let phone = {
                let st = core.state.lock().unwrap_or_else(|e| e.into_inner());
                st.summary
                    .as_ref()
                    .map(|s| s.copy_phone().to_string())
                    .unwrap_or_default()
            };
            if !phone.is_empty() && copy_to_clipboard(&phone).is_ok() {
                {
                    let mut st = core.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.set_copied("phone", now);
                }
                popup.invalidate();
                core.schedule_ui_timer(Duration::from_millis(3100), |c| {
                    c.invalidate_popup();
                });
            }
        }
        ui::ACT_TAB_OVERVIEW => {
            {
                let mut st = core.state.lock().unwrap_or_else(|e| e.into_inner());
                st.active_tab = ActiveTab::Overview;
            }
            popup.scroll_to_top();
            core.trigger_maofan_fetch(false);
        }
        ui::ACT_TAB_HOSTS => {
            {
                let mut st = core.state.lock().unwrap_or_else(|e| e.into_inner());
                st.active_tab = ActiveTab::Hosts;
            }
            popup.scroll_to_top();
            core.trigger_maofan_fetch(false);
        }
        ui::ACT_TAB_SMS => {
            {
                let mut st = core.state.lock().unwrap_or_else(|e| e.into_inner());
                st.active_tab = ActiveTab::Sms;
            }
            popup.scroll_to_top();
            core.trigger_sms_fetch(false);
        }
        ui::ACT_COPY_ACTIVE_OTP => {
            let otp_opt = {
                let st = core.state.lock().unwrap_or_else(|e| e.into_inner());
                st.active_otp(now)
                    .map(|o| (o.id, o.code.trim().to_string()))
            };
            if let Some((otp_id, code)) = otp_opt {
                if !code.is_empty() && copy_to_clipboard(&code).is_ok() {
                    {
                        let mut st = core.state.lock().unwrap_or_else(|e| e.into_inner());
                        st.set_copied("active-otp", now);
                    }
                    popup.invalidate();
                    core.schedule_ui_timer(Duration::from_secs(1), move |c| {
                        {
                            let mut st = c.state.lock().unwrap_or_else(|e| e.into_inner());
                            st.dismiss_otp(otp_id);
                        }
                        c.sync_capsule();
                        c.invalidate_popup();
                    });
                }
            }
        }
        ui::ACT_REFRESH => {
            let tab = core
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .active_tab;
            match tab {
                ActiveTab::Overview => core.trigger_full_refresh(),
                ActiveTab::Hosts => {
                    core.demand_cancel.reset();
                    core.trigger_maofan_fetch(true);
                }
                ActiveTab::Sms => {
                    core.demand_cancel.reset();
                    core.trigger_sms_fetch(true);
                }
            }
        }
        ui::ACT_OPEN_CPE => {
            let url = core
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .settings
                .cpe_base_url();
            popup.hide();
            core.open_url_smart(&url);
        }
        ui::ACT_OPEN_ROUTER => {
            let url = core
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .settings
                .router_base_url();
            popup.hide();
            core.open_url_smart(&url);
        }
        ui::ACT_HOST_RANGE_TODAY => {
            {
                let mut st = core.state.lock().unwrap_or_else(|e| e.into_inner());
                st.host_range = HostRange::Today;
            }
            popup.invalidate();
        }
        ui::ACT_HOST_RANGE_WEEK => {
            {
                let mut st = core.state.lock().unwrap_or_else(|e| e.into_inner());
                st.host_range = HostRange::Week;
            }
            popup.invalidate();
        }
        ui::ACT_SMS_FILTER_OTP => {
            let changed = {
                let mut st = core.state.lock().unwrap_or_else(|e| e.into_inner());
                let prev = st.sms_filter;
                st.sms_filter = SmsFilter::Otp;
                prev != SmsFilter::Otp
            };
            popup.scroll_to_top();
            if changed {
                core.trigger_sms_fetch(true);
            }
        }
        ui::ACT_SMS_FILTER_ALL => {
            let changed = {
                let mut st = core.state.lock().unwrap_or_else(|e| e.into_inner());
                let prev = st.sms_filter;
                st.sms_filter = SmsFilter::All;
                prev != SmsFilter::All
            };
            popup.scroll_to_top();
            if changed {
                core.trigger_sms_fetch(true);
            }
        }
        id if (ui::ACT_HOST_ROW_BASE..ui::ACT_HOST_ROW_BASE + ui::MAX_HOST_ROWS as ActionId)
            .contains(&id) =>
        {
            let url = core
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .settings
                .router_base_url();
            popup.hide();
            core.open_url_smart(&url);
        }
        id if (ui::ACT_SMS_ROW_BASE..ui::ACT_SMS_ROW_BASE + ui::MAX_SMS_ROWS as ActionId)
            .contains(&id) =>
        {
            let idx = (id - ui::ACT_SMS_ROW_BASE) as usize;
            let sms_opt = {
                let st = core.state.lock().unwrap_or_else(|e| e.into_inner());
                ui::filtered_sms_records(&st)
                    .get(idx)
                    .map(|m| (m.id, m.otp_code.trim().to_string()))
            };
            if let Some((sms_id, code)) = sms_opt {
                if !code.is_empty() && copy_to_clipboard(&code).is_ok() {
                    {
                        let mut st = core.state.lock().unwrap_or_else(|e| e.into_inner());
                        st.set_copied(format!("sms-{sms_id}"), now);
                        st.dismiss_otp(sms_id);
                    }
                    sync_capsule_now(capsule, &core.state);
                    popup.invalidate();
                    core.schedule_ui_timer(Duration::from_millis(3100), |c| {
                        c.invalidate_popup();
                    });
                }
            }
        }
        _ => {}
    }
}

#[cfg(windows)]
fn show_context_menu(
    core: &Arc<AppCore>,
    capsule: &TaskbarCapsule,
    popup: &PopupWindow,
    pt: windows::Win32::Foundation::POINT,
) {
    use windows::core::{w, HSTRING, PCWSTR};
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DestroyMenu, DestroyWindow, PostMessageW,
        SetForegroundWindow, TrackPopupMenu, HWND_MESSAGE, MF_SEPARATOR, MF_STRING,
        TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, WINDOW_EX_STYLE, WM_NULL,
        WS_OVERLAPPED,
    };

    const CMD_OPEN: usize = 1;
    const CMD_REFRESH: usize = 2;
    const CMD_ROUTER: usize = 3;
    const CMD_CPE: usize = 4;

    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return;
        };
        let s_open = HSTRING::from("打开流量面板");
        let s_refresh = HSTRING::from("立即刷新");
        let s_router = HSTRING::from("打开路由器后台");
        let s_cpe = HSTRING::from("打开 CPE 面板");

        let _ = AppendMenuW(menu, MF_STRING, CMD_OPEN, PCWSTR(s_open.as_ptr()));
        let _ = AppendMenuW(menu, MF_STRING, CMD_REFRESH, PCWSTR(s_refresh.as_ptr()));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, CMD_ROUTER, PCWSTR(s_router.as_ptr()));
        let _ = AppendMenuW(menu, MF_STRING, CMD_CPE, PCWSTR(s_cpe.as_ptr()));

        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let owner = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            w!(""),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hinst.into()),
            None,
        )
        .unwrap_or_default();

        if !owner.is_invalid() {
            let _ = SetForegroundWindow(owner);
        }
        let chosen = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_LEFTALIGN | TPM_BOTTOMALIGN,
            pt.x,
            pt.y,
            Some(0),
            owner,
            None,
        )
        .0 as usize;
        if !owner.is_invalid() {
            let _ = PostMessageW(Some(owner), WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyWindow(owner);
        }
        let _ = DestroyMenu(menu);

        match chosen {
            CMD_OPEN => open_popup_for_tab(core, popup, capsule, ActiveTab::Overview),
            CMD_REFRESH => core.trigger_full_refresh(),
            CMD_ROUTER => {
                let url = core
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .settings
                    .router_base_url();
                core.open_url_smart(&url);
            }
            CMD_CPE => {
                let url = core
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .settings
                    .cpe_base_url();
                core.open_url_smart(&url);
            }
            _ => {}
        }
    }
}

#[cfg(windows)]
fn run_windows_main(standalone: bool) {
    let data_dir = resolve_data_dir(PLUGIN_ID, None);
    let state = AppState::new(PluginSettings::default(), Some(data_dir)).into_shared();
    let http = match WinHttpClient::new() {
        Ok(c) => Arc::new(c),
        Err(e) => {
            log_stderr(&format!("[cpe-traffic] WinHttpClient init failed: {e}"));
            return;
        }
    };
    let core = AppCore::new(Arc::clone(&state), http);

    let ctx = match D2dContext::new() {
        Ok(c) => Rc::new(c),
        Err(e) => {
            log_stderr(&format!("[cpe-traffic] D2dContext init failed: {e}"));
            return;
        }
    };

    let capsule =
        match TaskbarCapsule::new("10_cpe", Rc::clone(&ctx), false, TaskbarCallbacks::default()) {
            Ok(c) => c,
            Err(e) => {
                log_stderr(&format!("[cpe-traffic] TaskbarCapsule init failed: {e}"));
                return;
            }
        };

    let state_paint = Arc::clone(&state);
    let core_close = Arc::clone(&core);
    let popup_holder: Rc<RefCell<Option<PopupWindow>>> = Rc::new(RefCell::new(None));
    let capsule_for_action = capsule.clone();
    let core_for_action = Arc::clone(&core);
    let popup_holder_act = Rc::clone(&popup_holder);

    let popup = match PopupWindow::new(
        "cpe-traffic",
        Rc::clone(&ctx),
        PopupCallbacks {
            on_paint: Box::new(move |frame| {
                let st = state_paint.lock().unwrap_or_else(|e| e.into_inner());
                ui::paint_panel(frame, &st, now_unix_sec())
            }),
            on_action: Some(Box::new(move |action| {
                if let Some(ref p) = *popup_holder_act.borrow() {
                    handle_popup_action(&core_for_action, p, &capsule_for_action, action);
                }
            })),
            on_close: Some(Box::new(move || {
                core_close.popup_open.store(false, Ordering::SeqCst);
                core_close.wake_panel_refresh();
            })),
        },
    ) {
        Ok(p) => p,
        Err(e) => {
            log_stderr(&format!("[cpe-traffic] PopupWindow init failed: {e}"));
            capsule.destroy();
            return;
        }
    };
    *popup_holder.borrow_mut() = Some(popup.clone());

    let core_click = Arc::clone(&core);
    let popup_click = popup.clone();
    let core_rclick = Arc::clone(&core);
    let popup_rclick = popup.clone();
    let capsule_rclick = capsule.clone();
    let popup_theme = popup.clone();
    capsule.set_callbacks(TaskbarCallbacks {
        on_click: Some(Box::new(move |anchor_rect| {
            let est_h = {
                let st = core_click.state.lock().unwrap_or_else(|e| e.into_inner());
                ui::estimated_height(&st, now_unix_sec())
            };
            let was_visible = popup_click.is_visible();
            popup_click.toggle_anchored(anchor_rect, ui::PANEL_WIDTH, est_h);
            let now_visible = popup_click.is_visible();
            if now_visible != was_visible {
                core_click.popup_open.store(now_visible, Ordering::SeqCst);
                core_click.wake_panel_refresh();
                if now_visible {
                    let tab = core_click
                        .state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .active_tab;
                    match tab {
                        ActiveTab::Overview | ActiveTab::Hosts => {
                            core_click.trigger_maofan_fetch(false);
                        }
                        ActiveTab::Sms => core_click.trigger_sms_fetch(false),
                    }
                }
            }
        })),
        on_right_click: Some(Box::new(move |pt| {
            show_context_menu(&core_rclick, &capsule_rclick, &popup_rclick, pt);
        })),
        on_theme_change: Some(Box::new(move |theme| {
            popup_theme.set_theme(theme);
        })),
    });

    core.attach_ui_dispatcher(capsule.dispatcher());
    UI_HANDLES.with(|slot| {
        *slot.borrow_mut() = Some(UiHandles {
            core: Arc::clone(&core),
            capsule: capsule.clone(),
            popup: popup.clone(),
        });
    });

    if standalone {
        core.start_workers();
    } else {
        let core_rpc = Arc::clone(&core);
        let _ = thread::Builder::new()
            .name("cpe-rpc".to_string())
            .spawn(move || {
                let mut handler = CpeHandler {
                    core: Arc::clone(&core_rpc),
                };
                if let Err(e) = run_stdio_loop(&mut handler) {
                    log_stderr(&format!("[cpe-traffic] RPC loop ended: {e}"));
                }
                core_rpc.shutdown();
            });
    }

    run_message_loop();

    core.shutdown();
    UI_HANDLES.with(|slot| {
        *slot.borrow_mut() = None;
    });
    popup.destroy();
    capsule.destroy();
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let standalone = args.iter().any(|a| a == "--standalone");

    #[cfg(windows)]
    {
        run_windows_main(standalone);
    }
    #[cfg(not(windows))]
    {
        let _ = standalone;
        let data_dir = resolve_data_dir(PLUGIN_ID, None);
        let state = AppState::new(PluginSettings::default(), Some(data_dir)).into_shared();
        let http = WinHttpClient::new()
            .map(Arc::new)
            .expect("WinHttpClient stub");
        let core = AppCore::new(state, http);
        let mut handler = CpeHandler {
            core: Arc::clone(&core),
        };
        let _ = run_stdio_loop(&mut handler);
        core.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Cursor;
    use ws_plugin_kit::rpc::run_loop_with_io;

    #[test]
    fn test_in_office_subnet_empty_always_true() {
        assert!(in_office_subnet(""));
        assert!(in_office_subnet("   "));
    }

    #[test]
    fn test_parse_wait_response_204_and_200() {
        assert_eq!(parse_wait_response(204, "").unwrap(), WaitResult::Unchanged);
        let res = parse_wait_response(200, r#"{"rev":5,"state":"watching"}"#).unwrap();
        match res {
            WaitResult::Changed(s) => assert_eq!(s.rev, 5),
            _ => panic!("expected Changed"),
        }
        assert!(parse_wait_response(500, "").is_err());
    }

    #[test]
    fn test_rpc_lifecycle_initialize_tray_query_settings_shutdown() {
        let state = AppState::new(PluginSettings::default(), None).into_shared();
        let http = Arc::new(WinHttpClient::new().unwrap());
        let core = AppCore::new(state, http);
        // Mark workers started so unit test doesn't spawn OS network threads.
        core.workers_started.store(true, Ordering::SeqCst);

        let input = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"1","settings":{"officeSubnet":"","barStyle":"remain_speed"}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"trayMenu","params":{}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":3,"method":"query","params":{"command":"cpe","text":""}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"settingsChanged","params":{"settings":{"maskPhone":false}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":4,"method":"action","params":{"command":"cpe","action":"refresh"}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":5,"method":"shutdown","params":{}}"#,
            "\n",
        );

        struct SharedWriter(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for SharedWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let out_buf = Arc::new(Mutex::new(Vec::new()));
        let mut handler = CpeHandler {
            core: Arc::clone(&core),
        };
        run_loop_with_io(
            Cursor::new(input.as_bytes()),
            SharedWriter(Arc::clone(&out_buf)),
            &mut handler,
        )
        .unwrap();

        let text = String::from_utf8(out_buf.lock().unwrap().clone()).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();

        assert!(lines
            .iter()
            .any(|v| v.get("id") == Some(&json!(1)) && v["result"]["name"] == PLUGIN_NAME));
        let tray = lines
            .iter()
            .find(|v| v.get("id") == Some(&json!(2)))
            .unwrap();
        assert_eq!(tray["result"]["items"].as_array().unwrap().len(), 5);
        assert!(lines
            .iter()
            .any(|v| v.get("id") == Some(&json!(3)) && v["result"]["items"].is_array()));
        let act_res = lines
            .iter()
            .find(|v| v.get("id") == Some(&json!(4)))
            .unwrap();
        assert!(act_res["result"]["effects"].is_array());
        assert!(lines
            .iter()
            .any(|v| v.get("id") == Some(&json!(5)) && v.get("result").is_some()));
        assert!(core.is_stopped());
        assert!(!core.state.lock().unwrap().settings.mask_phone);
    }
}
