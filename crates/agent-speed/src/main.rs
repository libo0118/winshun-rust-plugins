//! `libo0118.agent-speed` WinShun 常驻原生插件入口。
//!
//! 架构职责：
//! - Windows Release 启用 `windows_subsystem = "windows"`（零控制台黑框）；
//! - 主线程：Win32 UI 消息循环，托管 `TaskbarCapsule("20_agy")` 与 Win11 Acrylic `PopupWindow`；
//! - 独立采集线程：每 1 秒增量轮询本机 Antigravity `.db`（按 `(size, mtime)` 零多余 IO）并吸收
//!   `linux-dev` 等远程主机异步增量推送；仅当胶囊/面板可见内容变化时通过 `UiDispatcher` 唤醒重绘；
//! - 独立 JSON-RPC 线程：完整响应 WinShun `initialize`/`query`/`action`/`settingsChanged`/
//!   `appearance`/`trayMenu`/`menu`/`shutdown`，退出耗时 <300ms；
//! - 支持 `--standalone`（可附加 `--open` / `--no-remote`）便于脱离宿主快速冒烟验证。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod ui;

use std::path::PathBuf;
#[cfg(windows)]
use std::sync::atomic::AtomicU32;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use agent_speed::metrics::{
    build_query_items, format_copy_summary, CapsuleSummary, DashboardSnapshot, MetricsConfig,
    MetricsEngine,
};
use agent_speed::pricing::{self, SharedPriceTable};
use agent_speed::quota::{
    discover_lan_bridge_url, find_agy_binary, run_agy_usage_once, QuotaCoordinator,
    AGY_POLL_INTERVAL_SECS, BRIDGE_POLL_INTERVAL_SECS,
};
use agent_speed::source::now_epoch_ms;
use agent_speed::sources::antigravity::{
    parse_remote_hosts_setting, AntigravityConfig, AntigravitySource,
};
use serde_json::Value;
use ws_plugin_kit::rpc::{
    log_stderr, run_stdio_loop, ActionParams, ActionResult, AppearanceParams, Effect,
    InitializeParams, InitializeResult, PluginHandler, QueryItem, QueryItemAction, QueryParams,
    QueryResult, RpcSender, TrayMenuItem, TrayMenuResult,
};
use ws_plugin_kit::win32::{copy_to_clipboard, HttpCancel};

const PLUGIN_NAME: &str = "Agent 速率监控";
const PLUGIN_VERSION: &str = "0.1.0";

/// 运行期热更新配置。
#[derive(Debug, Clone)]
struct RuntimeConfig {
    metrics: MetricsConfig,
    remote_hosts: Vec<String>,
    quota_bridge_url: String,
    quota_bridge_key: String,
    auto_taskbar_combine: bool,
    version: u64,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            metrics: MetricsConfig::default(),
            remote_hosts: Vec::new(),
            quota_bridge_url: String::new(),
            quota_bridge_key: String::new(),
            auto_taskbar_combine: false,
            version: 0,
        }
    }
}

impl RuntimeConfig {
    fn apply_settings(&mut self, settings: &Value, disable_remote: bool) {
        self.metrics.apply_settings_json(settings);
        if !disable_remote {
            if let Some(raw) = settings.get("remoteHosts").and_then(|v| v.as_str()) {
                self.remote_hosts = parse_remote_hosts_setting(raw);
            }
        }
        if let Some(raw) = settings.get("quotaBridgeUrl").and_then(|v| v.as_str()) {
            self.quota_bridge_url = raw.trim().to_string();
        }
        if let Some(raw) = settings.get("quotaBridgeKey").and_then(|v| v.as_str()) {
            self.quota_bridge_key = raw.trim().to_string();
        }
        if let Some(v) = settings.get("autoTaskbarCombine").and_then(|v| v.as_bool()) {
            self.auto_taskbar_combine = v;
        }
        self.version = self.version.wrapping_add(1);
    }

    #[cfg(windows)]
    fn set_chart_seconds(&mut self, secs: usize) {
        let clamped = match secs {
            60 => 60,
            300 => 300,
            _ => 120,
        };
        if self.metrics.chart_seconds != clamped {
            self.metrics.chart_seconds = clamped;
            self.version = self.version.wrapping_add(1);
        }
    }
}

/// 跨线程共享应用上下文。
struct SharedApp {
    config: Mutex<RuntimeConfig>,
    snapshot: Mutex<DashboardSnapshot>,
    latest_summary: Mutex<CapsuleSummary>,
    price_table: SharedPriceTable,
    price_sync_cancel: HttpCancel,
    quota_coord: Mutex<QuotaCoordinator>,
    quota_gate: (Mutex<bool>, Condvar),
    force_quota_refresh: AtomicBool,
    disable_remote: bool,
    collector_started: AtomicBool,
    force_poll: AtomicBool,
    /// 按需全量快照截止时间戳（UTC ms）：开窗或 RPC `query` 活跃期内为 `> now_ms`，静息闭窗期间不跑全量构树
    full_snap_demand_until_ms: AtomicI64,
    /// `agy-fswatch` 捕获的变更 `.db`/`.db-wal` 精确路径队列（供 `source.mark_dirty` 0ms 靶向重读）
    dirty_paths: Mutex<Vec<PathBuf>>,
    panel_open: AtomicBool,
    anim_settling: AtomicBool,
    #[cfg(windows)]
    capsule_animating: AtomicBool,
    /// 自适应显示器刷新率的弹窗 Hero 动画帧率（`60..=120`，每次开窗自动查询刷新）
    #[cfg(windows)]
    anim_fps: AtomicU32,
    shutdown: Arc<AtomicBool>,
    /// 采集器事件唤醒条件变量（文件变更 / 强制刷新 / 设置热更新 / 退出时零延迟唤醒）
    collector_gate: (Mutex<bool>, Condvar),
    /// 零后台耗电动画条件变量：仅在弹窗活跃/过渡（60 FPS）或任务栏弧线滑行（20 FPS）时唤醒
    anim_gate: (Mutex<bool>, Condvar),
    /// Windows `ReadDirectoryChangesW` 退出信号句柄（持锁保护，杜绝 close-before-set 竞态）
    #[cfg(windows)]
    fs_stop_event: Mutex<Option<usize>>,
    #[cfg(windows)]
    ui_bridge: Mutex<Option<win_app::UiBridge>>,
}

impl SharedApp {
    fn new(disable_remote: bool) -> Arc<Self> {
        let mut cfg = RuntimeConfig::default();
        if disable_remote {
            cfg.remote_hosts.clear();
        }
        let price_table = pricing::load_shared_with_cache(&pricing::default_cache_path());
        let mut engine = MetricsEngine::with_price_table(cfg.metrics.clone(), price_table.clone());
        let now_ms = now_epoch_ms();
        let initial_snap = engine.snapshot(now_ms);
        let initial_summary = engine.capsule_summary(now_ms);
        Arc::new(Self {
            config: Mutex::new(cfg),
            snapshot: Mutex::new(initial_snap),
            latest_summary: Mutex::new(initial_summary),
            price_table,
            price_sync_cancel: HttpCancel::new(),
            quota_coord: Mutex::new(QuotaCoordinator::default()),
            quota_gate: (Mutex::new(false), Condvar::new()),
            force_quota_refresh: AtomicBool::new(false),
            disable_remote,
            collector_started: AtomicBool::new(false),
            force_poll: AtomicBool::new(false),
            full_snap_demand_until_ms: AtomicI64::new(0),
            dirty_paths: Mutex::new(Vec::new()),
            panel_open: AtomicBool::new(false),
            anim_settling: AtomicBool::new(false),
            #[cfg(windows)]
            capsule_animating: AtomicBool::new(false),
            #[cfg(windows)]
            anim_fps: AtomicU32::new(60),
            shutdown: Arc::new(AtomicBool::new(false)),
            collector_gate: (Mutex::new(false), Condvar::new()),
            anim_gate: (Mutex::new(false), Condvar::new()),
            #[cfg(windows)]
            fs_stop_event: Mutex::new(None),
            #[cfg(windows)]
            ui_bridge: Mutex::new(None),
        })
    }

    #[cfg(windows)]
    fn push_dirty_paths(&self, mut paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        if let Ok(mut g) = self.dirty_paths.lock() {
            g.append(&mut paths);
        }
    }

    fn take_dirty_paths(&self) -> Vec<PathBuf> {
        if let Ok(mut g) = self.dirty_paths.lock() {
            std::mem::take(&mut *g)
        } else {
            Vec::new()
        }
    }

    /// 标记需要全量快照（弹窗打开或 RPC `query` 活跃时调用），并立即唤醒采集线程。
    fn request_full_snapshot(&self, ttl_ms: i64) {
        let deadline = now_epoch_ms().saturating_add(ttl_ms);
        self.full_snap_demand_until_ms
            .fetch_max(deadline, Ordering::SeqCst);
        self.request_immediate_poll();
    }

    /// 返回带有最新极速实时速率叠加的快照（确保 RPC `query` 即使刚结束闭窗静息也能 0ms 拿到最新速率）。
    fn current_snapshot_with_live_overlay(&self) -> DashboardSnapshot {
        let mut snap = self.current_snapshot();
        if let Ok(sum) = self.latest_summary.lock() {
            if sum.now_ms >= snap.now_ms {
                snap.now_ms = sum.now_ms;
                snap.live_tok_s = sum.live_tok_s;
                snap.estimated_live_tok_s = sum.estimated_live_tok_s;
                snap.redline_output = sum.redline_output;
                snap.tier = sum.tier.clone();
                snap.generating_count = sum.generating_count;
                snap.active_tools = sum.active_tools;
                snap.show_vehicle_tier = sum.show_vehicle_tier;
            }
        }
        snap
    }

    fn notify_collector(&self) {
        let (lock, cv) = &self.collector_gate;
        if let Ok(mut g) = lock.lock() {
            *g = true;
            cv.notify_all();
        }
    }

    fn notify_anim(&self) {
        let (lock, cv) = &self.anim_gate;
        if let Ok(mut g) = lock.lock() {
            *g = true;
            cv.notify_all();
        }
    }

    fn current_snapshot(&self) -> DashboardSnapshot {
        self.snapshot
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    fn request_immediate_poll(&self) {
        self.force_poll.store(true, Ordering::SeqCst);
        self.notify_collector();
    }

    fn notify_quota(&self) {
        let (lk, cv) = &self.quota_gate;
        if let Ok(mut w) = lk.lock() {
            *w = true;
            cv.notify_all();
        }
    }

    fn request_quota_refresh(&self) {
        self.force_quota_refresh.store(true, Ordering::SeqCst);
        self.notify_quota();
        self.request_immediate_poll();
    }

    fn request_shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        self.price_sync_cancel.abort();
        self.notify_collector();
        self.notify_quota();
        self.notify_anim();
        #[cfg(windows)]
        {
            fs_watch::signal_stop(&self.fs_stop_event);
            if let Ok(guard) = self.ui_bridge.lock() {
                if let Some(ref b) = *guard {
                    b.quit();
                }
            }
        }
    }

    fn show_panel(&self) {
        #[cfg(windows)]
        {
            if let Ok(guard) = self.ui_bridge.lock() {
                if let Some(ref b) = *guard {
                    b.show_panel();
                }
            }
        }
    }

    fn apply_theme_override(&self, dark: bool) {
        #[cfg(windows)]
        {
            if let Ok(guard) = self.ui_bridge.lock() {
                if let Some(ref b) = *guard {
                    b.set_theme(dark);
                }
            }
        }
        #[cfg(not(windows))]
        let _ = dark;
    }

    fn apply_auto_taskbar_combine(&self, enabled: bool) {
        #[cfg(windows)]
        {
            if let Ok(guard) = self.ui_bridge.lock() {
                if let Some(ref b) = *guard {
                    b.set_auto_combine(enabled);
                }
            }
        }
        #[cfg(not(windows))]
        let _ = enabled;
    }

    fn start_collector_once(self: &Arc<Self>) {
        if self.collector_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = pricing::spawn_background_sync(
            self.price_table.clone(),
            None,
            Arc::clone(&self.shutdown),
            self.price_sync_cancel.clone(),
        );
        let shared_q = Arc::clone(self);
        let _ = thread::Builder::new()
            .name("agy-quota-fallback".to_string())
            .spawn(move || quota_fallback_loop(shared_q));
        let shared = Arc::clone(self);
        let _ = thread::Builder::new()
            .name("agy-collector".to_string())
            .spawn(move || collector_loop(shared));
    }
}

/// 独立高频增量采集线程（1:1 对齐 `LiveMonitor.cs` + `#136` 闭窗零构树极速路径）：
/// - 活跃态常规 `500ms`（2 Hz），`agy-fswatch` 靶向 `mark_dirty` 触发最小 `100ms` 间隔（最高 10 Hz）；
/// - 闭窗且完全静止（`live==0 && generating==0 && tools==0`）自动退避至 `1500ms` 巡检，有事件 0ms 瞬醒；
/// - 闭窗且无 RPC `query` 需求时仅走 `<0.05ms` 的 `poll_into_engine` + `capsule_summary`，零 Agent 树/曲线构造开销！

/// 双源额度兜底轮询线程：严格执行「有 `agy`（远端优先，其次本机）优先用 `agy`，无新鲜 `agy` 时回退本机 `lan-bridge`」。
fn quota_fallback_loop(shared: Arc<SharedApp>) {
    // 若配置了远程主机，启动后保留 15 秒宽限期让远端 `agent-speed-probe` 先推送官方 `agy` 额度
    let boot_grace_until = Instant::now() + Duration::from_secs(15);

    let mut last_local_agy: Option<Instant> = None;
    let mut last_bridge: Option<Instant> = None;
    #[cfg(windows)]
    let mut cached_bridge_sid: Option<String> = None;
    #[cfg(windows)]
    let mut last_bridge_key = String::new();

    while !shared.shutdown.load(Ordering::SeqCst) {
        let forced = shared.force_quota_refresh.swap(false, Ordering::SeqCst);
        let (show_quota, bridge_url_cfg, bridge_key_cfg) = shared
            .config
            .lock()
            .map(|g| {
                (
                    g.metrics.show_quota,
                    g.quota_bridge_url.clone(),
                    g.quota_bridge_key.clone(),
                )
            })
            .unwrap_or((true, String::new(), String::new()));

        if show_quota {
            let now_ms = now_epoch_ms();
            let remote_agy_fresh = shared
                .quota_coord
                .lock()
                .map(|c| c.has_fresh_remote_agy(now_ms))
                .unwrap_or(false);

            // 1. 远端 `agy` 已新鲜在线 -> 零开销跳过本地 agy 与 lan-bridge 探测
            if !remote_agy_fresh {
                // 2. 优先尝试本机官方 `agy` CLI
                let mut got_local_agy = false;
                if find_agy_binary().is_some() {
                    let due = forced
                        || last_local_agy
                            .map(|t| t.elapsed() >= Duration::from_secs(AGY_POLL_INTERVAL_SECS))
                            .unwrap_or(true);
                    if due {
                        last_local_agy = Some(Instant::now());
                        if let Some(q) = run_agy_usage_once("local") {
                            if let Ok(mut c) = shared.quota_coord.lock() {
                                c.update_local_agy(q);
                            }
                            got_local_agy = true;
                            shared.request_immediate_poll();
                        }
                    }
                }

                // 3. 既无新鲜远端 `agy` 也无新鲜本机 `agy` -> 自动回退本地 `antigravity-lan-bridge`
                //    若配置了远程主机且尚在启动 15s 宽限期内（非手动强刷），先等远端 `agy` 到达再决定是否回退
                let has_remote = shared
                    .config
                    .lock()
                    .map(|g| !g.remote_hosts.is_empty())
                    .unwrap_or(false);
                let in_remote_grace = !forced && has_remote && Instant::now() < boot_grace_until;
                let any_agy_fresh = got_local_agy
                    || shared
                        .quota_coord
                        .lock()
                        .map(|c| c.has_fresh_agy(now_epoch_ms()))
                        .unwrap_or(false);
                if !any_agy_fresh && !in_remote_grace {
                    let due = forced
                        || last_bridge
                            .map(|t| t.elapsed() >= Duration::from_secs(BRIDGE_POLL_INTERVAL_SECS))
                            .unwrap_or(true);
                    if due {
                        if let Some(url) = discover_lan_bridge_url(&bridge_url_cfg) {
                            last_bridge = Some(Instant::now());
                            #[cfg(windows)]
                            {
                                if last_bridge_key != bridge_key_cfg {
                                    cached_bridge_sid = None;
                                    last_bridge_key = bridge_key_cfg.clone();
                                }
                                if let Ok(q) = agent_speed::quota::fetch_lan_bridge_quota(
                                    &url,
                                    &bridge_key_cfg,
                                    &mut cached_bridge_sid,
                                    Some(&shared.price_sync_cancel),
                                ) {
                                    if let Ok(mut c) = shared.quota_coord.lock() {
                                        c.update_lan_bridge(q);
                                    }
                                    shared.request_immediate_poll();
                                }
                            }
                            #[cfg(not(windows))]
                            let _ = (url, bridge_key_cfg);
                        }
                    }
                }
            }
        }

        let (lk, cv) = &shared.quota_gate;
        if let Ok(mut w) = lk.lock() {
            if !*w && !shared.shutdown.load(Ordering::SeqCst) {
                let (g, _) = cv
                    .wait_timeout(w, Duration::from_secs(15))
                    .unwrap_or_else(|e| e.into_inner());
                w = g;
            }
            *w = false;
        }
    }
}

fn collector_loop(shared: Arc<SharedApp>) {
    const ACTIVE_PUBLISH_INTERVAL: Duration = Duration::from_millis(500);
    const IDLE_PUBLISH_INTERVAL: Duration = Duration::from_millis(1500);
    const MIN_CHANGE_INTERVAL: Duration = Duration::from_millis(100);

    let (init_metrics, init_hosts, mut last_cfg_ver) = {
        let g = shared
            .config
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        (g.metrics.clone(), g.remote_hosts.clone(), g.version)
    };

    let mut source = AntigravitySource::new(AntigravityConfig {
        remote_hosts: init_hosts.clone(),
        tz_offset_secs: init_metrics.tz_offset_secs,
        ..AntigravityConfig::default()
    });
    #[cfg(windows)]
    {
        let dirs = source.watch_dirs();
        if !dirs.is_empty() {
            fs_watch::spawn(Arc::clone(&shared), dirs);
        }
    }

    let mut active_hosts = init_hosts;
    let mut engine = MetricsEngine::with_price_table(init_metrics, shared.price_table.clone());

    let mut last_capsule: Option<ui::CapsuleView> = None;
    let mut last_panel_digest: Option<ui::PanelRenderDigest> = None;
    let mut did_initial_full_snap = false;

    while !shared.shutdown.load(Ordering::SeqCst) {
        let tick_start = Instant::now();

        // 热同步设置变更（红线/窗口/远程主机/费用/Helium 回退价）
        let cfg_snapshot = {
            let g = shared
                .config
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if g.version != last_cfg_ver {
                Some((g.metrics.clone(), g.remote_hosts.clone(), g.version))
            } else {
                None
            }
        };
        let cfg_updated = cfg_snapshot.is_some();
        if let Some((new_metrics, new_hosts, new_ver)) = cfg_snapshot {
            last_cfg_ver = new_ver;
            *engine.config_mut() = new_metrics;
            if new_hosts != active_hosts {
                source.update_remote_hosts(new_hosts.clone());
                active_hosts = new_hosts;
            }
        }

        // 将 `agy-fswatch` 捕获的变更 `.db`/`.db-wal` 靶向标脏，零冗余全量重开
        let dirty = shared.take_dirty_paths();
        if !dirty.is_empty() {
            source.mark_dirty(&dirty);
        }

        // 零堆分配高频增量轮询（无变更直接跳过 129+ 节点克隆）
        let now_ms = now_epoch_ms();
        if shared.force_quota_refresh.load(Ordering::Relaxed) {
            source.request_remote_quota_refresh();
        }
        let _ingested = source.poll_into_engine(&mut engine, now_ms);
        if let Some(rq) = source.take_remote_quota() {
            if let Ok(mut c) = shared.quota_coord.lock() {
                c.update_remote_agy(rq);
            }
        }
        let effective_quota = shared
            .quota_coord
            .lock()
            .ok()
            .and_then(|c| c.effective(now_ms));
        let quota_changed = engine.set_quota(effective_quota);

        // 始终先走 `<0.05ms` 极速胶囊摘要（维护峰值 + 驱动任务栏）
        let summary = engine.capsule_summary(now_ms);
        if let Ok(mut g) = shared.latest_summary.lock() {
            *g = summary.clone();
        }

        let panel_open = shared.panel_open.load(Ordering::Relaxed);
        let demand_full = panel_open
            || !did_initial_full_snap
            || cfg_updated
            || quota_changed
            || shared.full_snap_demand_until_ms.load(Ordering::Relaxed) >= now_ms;

        let mut _panel_changed = false;
        if demand_full {
            let snap = engine.snapshot_cached(now_ms);
            did_initial_full_snap = true;
            if let Ok(mut g) = shared.snapshot.lock() {
                *g = snap.clone();
            }
            if panel_open {
                let digest = ui::PanelRenderDigest::from_snapshot(&snap);
                _panel_changed = last_panel_digest.as_ref() != Some(&digest);
                if ui::should_animate(&snap) || _panel_changed {
                    if _panel_changed {
                        shared.anim_settling.store(true, Ordering::SeqCst);
                    }
                    shared.notify_anim();
                }
                last_panel_digest = Some(digest);
            }
        }

        // 仅当任务栏胶囊数值/弧线/颜色变化时通知 UI 线程重绘
        let capsule_view = ui::compute_capsule_view_from_summary(&summary);
        let capsule_changed = last_capsule.as_ref() != Some(&capsule_view);
        if capsule_changed {
            last_capsule = Some(capsule_view.clone());
        }

        #[cfg(windows)]
        if capsule_changed || _panel_changed {
            if let Ok(guard) = shared.ui_bridge.lock() {
                if let Some(ref bridge) = *guard {
                    bridge.notify_update(
                        if capsule_changed {
                            Some(ui::win_render::capsule_state_from_view(&capsule_view))
                        } else {
                            None
                        },
                        _panel_changed,
                    );
                }
            }
        }

        // 活跃态 500ms（2 Hz）；闭窗且完全静置（live==0 && generating==0 && tools==0）退避至 1500ms，事件 0ms 瞬醒
        let is_active = panel_open
            || summary.estimated_live_tok_s > 0.05
            || summary.live_tok_s > 0.05
            || summary.generating_count > 0
            || summary.active_tools > 0;
        let base_interval = if is_active {
            ACTIVE_PUBLISH_INTERVAL
        } else {
            IDLE_PUBLISH_INTERVAL
        };

        let (lock, cv) = &shared.collector_gate;
        loop {
            if shared.shutdown.load(Ordering::SeqCst) {
                break;
            }
            let elapsed = tick_start.elapsed();
            if elapsed >= base_interval {
                break;
            }
            let cfg_changed = shared
                .config
                .lock()
                .map(|g| g.version != last_cfg_ver)
                .unwrap_or(false);
            let early_req = shared.force_poll.load(Ordering::SeqCst) || cfg_changed;
            if early_req {
                if elapsed >= MIN_CHANGE_INTERVAL {
                    shared.force_poll.store(false, Ordering::SeqCst);
                    break;
                }
                let wait = MIN_CHANGE_INTERVAL.saturating_sub(elapsed);
                if let Ok(mut guard) = lock.lock() {
                    *guard = false;
                    let _ = cv.wait_timeout(guard, wait);
                }
                continue;
            }
            let remaining = base_interval.saturating_sub(elapsed);
            if let Ok(mut guard) = lock.lock() {
                *guard = false;
                let _ = cv.wait_timeout(guard, remaining);
            }
        }
    }
    // 退出时不阻塞等待慢 SSH `join()`，直接 drop 置位 stop 标志，确保 <300ms 退出
}

/// 将 `metrics::build_query_items` 生成的 JSON 条目安全转换为 `ws_plugin_kit::rpc::QueryItem`。
fn convert_query_items(values: Vec<Value>) -> Vec<QueryItem> {
    let mut out = Vec::with_capacity(values.len());
    for v in values {
        let Some(id) = v.get("id").and_then(|x| x.as_str()) else {
            continue;
        };
        let Some(title) = v.get("title").and_then(|x| x.as_str()) else {
            continue;
        };
        let mut item = QueryItem::new(id, title);
        if let Some(sub) = v.get("subtitle").and_then(|x| x.as_str()) {
            item = item.with_subtitle(sub);
        }
        if let Some(icon) = v.get("icon").and_then(|x| x.as_str()) {
            item = item.with_icon(icon);
        }
        if let Some(sc) = v.get("score").and_then(|x| x.as_i64()) {
            item = item.with_score(sc.clamp(0, u32::MAX as i64) as u32);
        }
        if let Some(copy) = v.get("copy").and_then(|x| x.as_str()) {
            item = item.with_copy(copy);
        }
        if let Some(data) = v.get("data") {
            item = item.with_data(data.clone());
        }
        if let Some(arr) = v.get("actions").and_then(|x| x.as_array()) {
            for a in arr {
                if let (Some(aid), Some(atitle)) = (
                    a.get("id").and_then(|x| x.as_str()),
                    a.get("title").and_then(|x| x.as_str()),
                ) {
                    let mut qa = QueryItemAction::new(aid, atitle);
                    if let Some(k) = a.get("key").and_then(|x| x.as_str()) {
                        qa = qa.with_key(k);
                    }
                    item = item.with_action(qa);
                }
            }
        }
        out.push(item);
    }
    out
}

/// WinShun JSON-RPC 2.0 协议处理器。
struct AgentSpeedRpcHandler {
    shared: Arc<SharedApp>,
}

impl AgentSpeedRpcHandler {
    fn new(shared: Arc<SharedApp>) -> Self {
        Self { shared }
    }
}

impl PluginHandler for AgentSpeedRpcHandler {
    fn on_initialize(&mut self, params: InitializeParams, _sender: &RpcSender) -> InitializeResult {
        let auto_combine = if let Ok(mut cfg) = self.shared.config.lock() {
            cfg.apply_settings(&params.settings, self.shared.disable_remote);
            cfg.auto_taskbar_combine
        } else {
            false
        };
        self.shared.apply_auto_taskbar_combine(auto_combine);
        if let Some(dark) = params.appearance.as_ref().and_then(|a| a.is_dark()) {
            self.shared.apply_theme_override(dark);
        }
        InitializeResult::new(PLUGIN_NAME).with_version(PLUGIN_VERSION)
    }

    fn on_initialized(&mut self, _sender: &RpcSender) {
        self.shared.start_collector_once();
        self.shared.request_immediate_poll();
    }

    fn on_query(&mut self, params: QueryParams, _sender: &RpcSender) -> QueryResult {
        self.shared.request_full_snapshot(2000);
        let snap = self.shared.current_snapshot_with_live_overlay();
        let raw_items = build_query_items(&snap, &params.text);
        let mut items = convert_query_items(raw_items);
        if let Some(limit) = params.limit {
            if limit > 0 && items.len() > limit {
                items.truncate(limit);
            }
        }
        QueryResult::new(items).with_rerun(2)
    }

    fn on_action(&mut self, params: ActionParams, _sender: &RpcSender) -> ActionResult {
        match params.effective_action() {
            "open-panel" => {
                self.shared.show_panel();
                ActionResult::single(Effect::hide())
            }
            "refresh" => {
                self.shared.request_quota_refresh();
                ActionResult::with_effects(vec![
                    Effect::keep(),
                    Effect::notify("正在刷新 Agent 速率..."),
                ])
            }
            _ => {
                let copy_text = params
                    .item
                    .as_ref()
                    .and_then(|v| v.get("copy"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| {
                        let snap = self.shared.current_snapshot();
                        format_copy_summary(&snap)
                    });
                ActionResult::with_effects(vec![
                    Effect::copy(copy_text),
                    Effect::notify("已复制 Agent 速率摘要"),
                ])
            }
        }
    }

    fn on_settings_changed(&mut self, settings: Value, _sender: &RpcSender) {
        let auto_combine = if let Ok(mut cfg) = self.shared.config.lock() {
            cfg.apply_settings(&settings, self.shared.disable_remote);
            cfg.auto_taskbar_combine
        } else {
            false
        };
        self.shared.apply_auto_taskbar_combine(auto_combine);
        self.shared.notify_quota();
        self.shared.request_immediate_poll();
    }

    fn on_appearance(&mut self, appearance: AppearanceParams, _sender: &RpcSender) {
        if let Some(dark) = appearance.is_dark() {
            self.shared.apply_theme_override(dark);
        }
    }

    fn on_tray_menu(&mut self, _sender: &RpcSender) -> TrayMenuResult {
        TrayMenuResult::new(vec![
            TrayMenuItem::item("open-panel", "打开速率面板"),
            TrayMenuItem::item("copy-summary", "复制当前摘要"),
            TrayMenuItem::separator(),
            TrayMenuItem::item("refresh", "立即刷新"),
        ])
    }

    fn on_menu(&mut self, id: &str, sender: &RpcSender) {
        match id {
            "open-panel" => self.shared.show_panel(),
            "copy-summary" => {
                let snap = self.shared.current_snapshot();
                let summary = format_copy_summary(&snap);
                if copy_to_clipboard(&summary).is_ok() {
                    let _ = sender.notify_footer("已复制 Agent 速率摘要");
                }
            }
            "refresh" => {
                self.shared.request_quota_refresh();
                let _ = sender.notify_footer("正在刷新 Agent 速率与额度...");
            }
            _ => {}
        }
    }

    fn on_shutdown(&mut self, _sender: &RpcSender) {
        self.shared.request_shutdown();
    }
}

/// 命令行启动选项（支持 `--standalone` / `--open` / `--no-remote`）。
#[derive(Debug, Default, Clone, Copy)]
struct CliOptions {
    standalone: bool,
    open_immediately: bool,
    disable_remote: bool,
}

impl CliOptions {
    fn from_args<I: IntoIterator<Item = String>>(args: I) -> Self {
        let mut opts = Self::default();
        for a in args {
            match a.as_str() {
                "--standalone" => opts.standalone = true,
                "--open" => opts.open_immediately = true,
                "--no-remote" => opts.disable_remote = true,
                _ => {}
            }
        }
        opts
    }
}

fn main() {
    let opts = CliOptions::from_args(std::env::args().skip(1));
    let shared = SharedApp::new(opts.disable_remote);

    #[cfg(windows)]
    {
        if let Err(e) = win_app::run(shared, opts) {
            log_stderr(&format!("[agent-speed] fatal UI error: {e}"));
            std::process::exit(1);
        }
    }

    #[cfg(not(windows))]
    {
        if opts.standalone {
            shared.start_collector_once();
            thread::sleep(Duration::from_millis(200));
            let snap = shared.current_snapshot();
            log_stderr(&format!(
                "[agent-speed] standalone snapshot: {}",
                format_copy_summary(&snap)
            ));
            shared.request_shutdown();
            return;
        }
        let mut handler = AgentSpeedRpcHandler::new(Arc::clone(&shared));
        if let Err(e) = run_stdio_loop(&mut handler) {
            log_stderr(&format!("[agent-speed] rpc loop error: {e}"));
        }
        shared.request_shutdown();
    }
}

// ============================================================================
// Windows 轻量级目录监听（ReadDirectoryChangesW + OVERLAPPED + 80ms 防抖）
// ============================================================================

#[cfg(windows)]
mod fs_watch {
    use super::*;
    use std::ffi::{c_void, OsStr};
    use std::os::windows::ffi::OsStrExt;
    use std::path::PathBuf;

    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, ReadDirectoryChangesW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED,
        FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
        FILE_NOTIFY_CHANGE_SIZE, FILE_NOTIFY_INFORMATION, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
    use windows::Win32::System::Threading::{
        CreateEventW, ResetEvent, SetEvent, WaitForMultipleObjects, WaitForSingleObject, INFINITE,
    };

    pub fn signal_stop(slot: &Mutex<Option<usize>>) {
        if let Ok(g) = slot.lock() {
            if let Some(raw) = *g {
                unsafe {
                    let _ = SetEvent(HANDLE(raw as *mut c_void));
                }
            }
        }
    }

    pub fn spawn(shared: Arc<SharedApp>, dirs: Vec<PathBuf>) {
        let existing: Vec<PathBuf> = dirs
            .into_iter()
            .filter(|d| d.is_dir())
            .take(16)
            .collect();
        if existing.is_empty() {
            return;
        }
        let _ = thread::Builder::new()
            .name("agy-fswatch".to_string())
            .spawn(move || watch_loop(shared, existing));
    }

    struct DirSlot {
        dir: PathBuf,
        dir_handle: HANDLE,
        event: HANDLE,
        overlapped: Box<OVERLAPPED>,
        buf: Box<[u8; 8192]>,
        armed: bool,
    }

    impl DirSlot {
        fn arm(&mut self) -> bool {
            unsafe {
                let _ = ResetEvent(self.event);
                *self.overlapped = OVERLAPPED::default();
                self.overlapped.hEvent = self.event;
                let ok = ReadDirectoryChangesW(
                    self.dir_handle,
                    self.buf.as_mut_ptr() as *mut c_void,
                    self.buf.len() as u32,
                    false,
                    FILE_NOTIFY_CHANGE_LAST_WRITE
                        | FILE_NOTIFY_CHANGE_SIZE
                        | FILE_NOTIFY_CHANGE_FILE_NAME,
                    None,
                    Some(self.overlapped.as_mut()),
                    None,
                )
                .is_ok();
                self.armed = ok;
                ok
            }
        }

        fn collect_db_changes(&self, bytes: u32, out: &mut Vec<PathBuf>) -> bool {
            if bytes == 0 {
                // 缓冲区溢出意味着大量变更，保守视为命中
                return true;
            }
            let mut matched = false;
            let max_len = (bytes as usize).min(self.buf.len());
            let mut offset = 0usize;
            while offset + std::mem::size_of::<FILE_NOTIFY_INFORMATION>() <= max_len {
                let info = unsafe {
                    &*(self.buf.as_ptr().add(offset) as *const FILE_NOTIFY_INFORMATION)
                };
                let name_bytes = info.FileNameLength as usize;
                let name_units = name_bytes / 2;
                let name_start = offset + std::mem::offset_of!(FILE_NOTIFY_INFORMATION, FileName);
                if name_start + name_units * 2 <= max_len {
                    let slice = unsafe {
                        std::slice::from_raw_parts(
                            self.buf.as_ptr().add(name_start) as *const u16,
                            name_units,
                        )
                    };
                    let name = String::from_utf16_lossy(slice);
                    let lower = name.to_ascii_lowercase();
                    if lower.ends_with(".db")
                        || lower.ends_with(".db-wal")
                        || lower.ends_with(".db-journal")
                    {
                        out.push(self.dir.join(&name));
                        matched = true;
                    }
                }
                if info.NextEntryOffset == 0 {
                    break;
                }
                let next = offset.saturating_add(info.NextEntryOffset as usize);
                if next <= offset {
                    break;
                }
                offset = next;
            }
            matched
        }
    }

    fn to_wide_nul(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    fn watch_loop(shared: Arc<SharedApp>, dirs: Vec<PathBuf>) {
        let stop_event = match unsafe { CreateEventW(None, true, false, None) } {
            Ok(h) => h,
            Err(_) => return,
        };
        if let Ok(mut g) = shared.fs_stop_event.lock() {
            *g = Some(stop_event.0 as usize);
        }
        if shared.shutdown.load(Ordering::SeqCst) {
            cleanup_stop(&shared.fs_stop_event, stop_event);
            return;
        }

        let mut slots: Vec<DirSlot> = Vec::new();
        for dir in dirs {
            let wide = to_wide_nul(dir.as_os_str());
            let dir_handle = unsafe {
                CreateFileW(
                    PCWSTR(wide.as_ptr()),
                    FILE_LIST_DIRECTORY.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                    None,
                )
            };
            let Ok(dir_handle) = dir_handle else {
                continue;
            };
            let Ok(event) = (unsafe { CreateEventW(None, true, false, None) }) else {
                unsafe {
                    let _ = CloseHandle(dir_handle);
                }
                continue;
            };
            let mut slot = DirSlot {
                dir,
                dir_handle,
                event,
                overlapped: Box::new(OVERLAPPED::default()),
                buf: Box::new([0u8; 8192]),
                armed: false,
            };
            if slot.arm() {
                slots.push(slot);
            } else {
                unsafe {
                    let _ = CloseHandle(slot.event);
                    let _ = CloseHandle(slot.dir_handle);
                }
            }
        }

        if slots.is_empty() {
            cleanup_stop(&shared.fs_stop_event, stop_event);
            return;
        }

        let mut handles: Vec<HANDLE> = Vec::with_capacity(slots.len() + 1);
        handles.push(stop_event);
        for s in &slots {
            handles.push(s.event);
        }

        while !shared.shutdown.load(Ordering::SeqCst) {
            let wait = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
            if wait == WAIT_OBJECT_0 {
                break;
            }
            let idx = wait.0.wrapping_sub(WAIT_OBJECT_0.0) as usize;
            if idx == 0 || idx > slots.len() {
                break;
            }
            let slot = &mut slots[idx - 1];
            let mut bytes: u32 = 0;
            let got = unsafe {
                GetOverlappedResult(slot.dir_handle, slot.overlapped.as_ref(), &mut bytes, false)
            };
            let mut dirty = Vec::new();
            let relevant = got.is_ok() && slot.collect_db_changes(bytes, &mut dirty);
            if !slot.arm() {
                break;
            }
            if relevant {
                // 80ms 防抖合并同一波 WAL 写入（同时监听 stop_event 保证秒退）
                let w = unsafe { WaitForSingleObject(stop_event, 80) };
                if w == WAIT_OBJECT_0 || shared.shutdown.load(Ordering::SeqCst) {
                    break;
                }
                shared.push_dirty_paths(dirty);
                shared.request_immediate_poll();
            }
        }

        for slot in &mut slots {
            unsafe {
                if slot.armed {
                    let _ = CancelIoEx(slot.dir_handle, Some(slot.overlapped.as_ref()));
                }
                let _ = CloseHandle(slot.event);
                let _ = CloseHandle(slot.dir_handle);
            }
        }
        cleanup_stop(&shared.fs_stop_event, stop_event);
    }

    fn cleanup_stop(slot: &Mutex<Option<usize>>, stop_event: HANDLE) {
        if let Ok(mut g) = slot.lock() {
            *g = None;
            unsafe {
                let _ = CloseHandle(stop_event);
            }
        }
    }
}

// ============================================================================
// Windows UI 主线程集成（TaskbarCapsule("20_agy") + Win11 Acrylic PopupWindow）
// ============================================================================

#[cfg(windows)]
mod win_app {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    use crate::ui::{
        find_agent_by_id, win_render, PanelUiState, ACTION_AGENT_ROW_BASE, ACTION_COPY_SUMMARY,
        ACTION_REFRESH, ACTION_TOGGLE_AGENTS, ACTION_WINDOW_120, ACTION_WINDOW_300,
        ACTION_WINDOW_60, HOVER_CARD_WIDTH, PANEL_INITIAL_HEIGHT, PANEL_WIDTH,
    };
    use ws_plugin_kit::d2d::{D2dContext, Theme};
    use ws_plugin_kit::popup::{PopupCallbacks, PopupWindow};
    use ws_plugin_kit::taskbar::{
        run_message_loop, CapsuleState, TaskbarCallbacks, TaskbarCapsule, UiDispatcher,
    };

    /// 由 UI 线程创建、供采集线程与 RPC 线程安全驱动 UI 的句柄。
    pub struct UiBridge {
        dispatcher: UiDispatcher,
        tx: std::sync::mpsc::Sender<UiCmd>,
    }

    pub enum UiCmd {
        Update {
            capsule: Option<CapsuleState>,
            invalidate_panel: bool,
        },
        AnimTick,
        ShowPanel,
        SetTheme(bool),
        SetAutoCombine(bool),
    }

    impl UiBridge {
        pub fn notify_update(&self, capsule: Option<CapsuleState>, invalidate_panel: bool) {
            let _ = self.tx.send(UiCmd::Update {
                capsule,
                invalidate_panel,
            });
            self.dispatcher.post(invoke_ui_drain);
        }

        pub fn anim_tick(&self) {
            let _ = self.tx.send(UiCmd::AnimTick);
            self.dispatcher.post(invoke_ui_drain);
        }

        pub fn show_panel(&self) {
            let _ = self.tx.send(UiCmd::ShowPanel);
            self.dispatcher.post(invoke_ui_drain);
        }

        pub fn set_theme(&self, dark: bool) {
            let _ = self.tx.send(UiCmd::SetTheme(dark));
            self.dispatcher.post(invoke_ui_drain);
        }

        pub fn set_auto_combine(&self, enabled: bool) {
            let _ = self.tx.send(UiCmd::SetAutoCombine(enabled));
            self.dispatcher.post(invoke_ui_drain);
        }

        pub fn quit(&self) {
            self.dispatcher.quit();
        }
    }

    pub fn run(shared: Arc<SharedApp>, opts: CliOptions) -> Result<(), String> {
        let ctx = Rc::new(D2dContext::new().map_err(|e| format!("D2dContext::new: {e}"))?);
        let ui_state = Rc::new(RefCell::new(PanelUiState::default()));

        // 创建任务栏胶囊（槽位 `20_agy`，排在 `10_cpe` 右侧，自动避让旧 `AgentSpeed.TaskbarWidget`）
        let capsule = TaskbarCapsule::new("20_agy", Rc::clone(&ctx), true, TaskbarCallbacks::default())
            .map_err(|e| format!("TaskbarCapsule::new: {e}"))?;
        let init_snap = shared.current_snapshot();
        capsule.set_state(win_render::build_capsule_state(&init_snap));

        // 创建非抢焦点 Win11 Acrylic Agent 性能详情悬浮侧卡（绝不抢主面板焦点）
        let shared_hover_paint = Arc::clone(&shared);
        let ui_hover_paint = Rc::clone(&ui_state);
        let hover_card = PopupWindow::new_hover_card(
            "agent_speed_perf_card",
            Rc::clone(&ctx),
            PopupCallbacks {
                on_paint: Box::new(move |frame| {
                    let target_id = ui_hover_paint.borrow().hovered_agent_id.clone();
                    if let Some(cid) = target_id {
                        let snap = shared_hover_paint.current_snapshot();
                        if let Some(node) = find_agent_by_id(&snap.agent_tree, &cid) {
                            if let Some(ref detail) = node.perf_detail {
                                return win_render::paint_perf_hover_card(frame, node, detail);
                            }
                        }
                    }
                    120.0
                }),
                on_action: None,
                on_close: None,
            },
        )
        .map_err(|e| format!("PopupWindow::new_hover_card: {e}"))?;

        // 创建 Win11 Acrylic 主弹出面板
        let shared_paint = Arc::clone(&shared);
        let ui_paint = Rc::clone(&ui_state);

        let shared_close = Arc::clone(&shared);
        let ui_close = Rc::clone(&ui_state);
        let hover_close = hover_card.clone();

        // 先创建占位回调，再绑定 `popup` 自引用动作
        let popup_holder: Rc<RefCell<Option<PopupWindow>>> = Rc::new(RefCell::new(None));
        let popup_for_action = Rc::clone(&popup_holder);
        let shared_action = Arc::clone(&shared);
        let ui_action = Rc::clone(&ui_state);
        let dispatcher_action = capsule.dispatcher();

        let popup = PopupWindow::new(
            "agent_speed",
            Rc::clone(&ctx),
            PopupCallbacks {
                on_paint: Box::new(move |frame| {
                    let snap = shared_paint.current_snapshot();
                    let mut st = ui_paint.borrow_mut();
                    win_render::paint_dashboard(frame, &snap, &mut st)
                }),
                on_action: Some(Box::new(move |action_id| {
                    match action_id {
                        ACTION_WINDOW_60 | ACTION_WINDOW_120 | ACTION_WINDOW_300 => {
                            let secs = match action_id {
                                ACTION_WINDOW_60 => 60,
                                ACTION_WINDOW_300 => 300,
                                _ => 120,
                            };
                            if let Ok(mut cfg) = shared_action.config.lock() {
                                cfg.set_chart_seconds(secs);
                            }
                            shared_action.request_immediate_poll();
                            if let Some(ref p) = *popup_for_action.borrow() {
                                p.invalidate();
                            }
                        }
                        ACTION_TOGGLE_AGENTS => {
                            {
                                let mut st = ui_action.borrow_mut();
                                st.agents_expanded = !st.agents_expanded;
                            }
                            if let Some(ref p) = *popup_for_action.borrow() {
                                p.invalidate();
                            }
                        }
                        ACTION_COPY_SUMMARY => {
                            let snap = shared_action.current_snapshot();
                            let txt = format_copy_summary(&snap);
                            let _ = copy_to_clipboard(&txt);
                            ui_action.borrow_mut().mark_copied();
                            if let Some(ref p) = *popup_for_action.borrow() {
                                p.invalidate();
                            }
                            // 1.6s 后自动清除绿色复制反馈图标
                            let disp = dispatcher_action.clone();
                            let _ = thread::spawn(move || {
                                thread::sleep(Duration::from_millis(1600));
                                disp.post(invoke_ui_drain);
                            });
                        }
                        ACTION_REFRESH => {
                            ui_action.borrow_mut().mark_refreshing();
                            shared_action.request_quota_refresh();
                            if let Some(ref p) = *popup_for_action.borrow() {
                                p.invalidate();
                            }
                            let disp = dispatcher_action.clone();
                            let _ = thread::spawn(move || {
                                thread::sleep(Duration::from_millis(950));
                                disp.post(invoke_ui_drain);
                            });
                        }
                        _ => {}
                    }
                })),
                on_close: Some(Box::new(move || {
                    shared_close.panel_open.store(false, Ordering::SeqCst);
                    shared_close.anim_settling.store(false, Ordering::SeqCst);
                    shared_close.notify_anim();
                    hover_close.hide();
                    let mut st = ui_close.borrow_mut();
                    st.reset_anim_clock();
                    st.hovered_agent_id = None;
                })),
            },
        )
        .map_err(|e| format!("PopupWindow::new: {e}"))?;
        *popup_holder.borrow_mut() = Some(popup.clone());

        // 注册 Hero 局部脏区重绘回调（纯软件零额外位图，下半截静态区零重绘）
        {
            let shared_hero = Arc::clone(&shared);
            let ui_hero = Rc::clone(&ui_state);
            popup.set_on_paint_region(Some(Box::new(move |frame, clip| {
                let snap = shared_hero.current_snapshot();
                let mut st = ui_hero.borrow_mut();
                win_render::paint_hero_region(frame, &snap, &mut st, clip);
            })));
        }

        // 绑定主面板 Agent 行悬停监听 -> 左侧非抢焦点弹出「性能详情悬浮卡」
        {
            let popup_hover_owner = popup.clone();
            let hover_card_cb = hover_card.clone();
            let shared_hover = Arc::clone(&shared);
            let ui_hover = Rc::clone(&ui_state);
            popup.set_on_hover_change(Some(Box::new(move |hovered_action, center_screen_y| {
                let Some(act_id) = hovered_action else {
                    ui_hover.borrow_mut().hovered_agent_id = None;
                    hover_card_cb.hide();
                    return;
                };
                if act_id < ACTION_AGENT_ROW_BASE {
                    ui_hover.borrow_mut().hovered_agent_id = None;
                    hover_card_cb.hide();
                    return;
                }
                let row_idx = (act_id - ACTION_AGENT_ROW_BASE) as usize;
                let maybe_cid = ui_hover.borrow().visible_agent_ids.get(row_idx).cloned();
                let Some(cid) = maybe_cid else {
                    ui_hover.borrow_mut().hovered_agent_id = None;
                    hover_card_cb.hide();
                    return;
                };
                let snap = shared_hover.current_snapshot();
                let has_detail = find_agent_by_id(&snap.agent_tree, &cid)
                    .and_then(|n| n.perf_detail.as_ref())
                    .is_some();
                if !has_detail {
                    ui_hover.borrow_mut().hovered_agent_id = None;
                    hover_card_cb.hide();
                    return;
                }
                ui_hover.borrow_mut().hovered_agent_id = Some(cid);
                if let Some(owner_rect) = popup_hover_owner.screen_rect() {
                    hover_card_cb.show_beside(owner_rect, center_screen_y, HOVER_CARD_WIDTH, true);
                    hover_card_cb.invalidate();
                }
            })));
        }

        // 绑定任务栏胶囊点击与主题切换回调
        let popup_click = popup.clone();
        let shared_click = Arc::clone(&shared);
        let popup_rclick = popup.clone();
        let shared_rclick = Arc::clone(&shared);
        let capsule_rclick = capsule.clone();
        let popup_theme = popup.clone();
        let hover_theme = hover_card.clone();

        capsule.set_callbacks(TaskbarCallbacks {
            on_click: Some(Box::new(move |anchor_rect| {
                let was_visible = popup_click.is_visible();
                popup_click.toggle_anchored(anchor_rect, PANEL_WIDTH, PANEL_INITIAL_HEIGHT);
                let now_visible = popup_click.is_visible();
                if now_visible {
                    let fps = popup_click.adaptive_anim_fps().clamp(60, 120);
                    shared_click.anim_fps.store(fps, Ordering::SeqCst);
                }
                shared_click.panel_open.store(now_visible, Ordering::SeqCst);
                shared_click.notify_anim();
                if !was_visible && now_visible {
                    shared_click.request_immediate_poll();
                }
            })),
            on_right_click: Some(Box::new(move |_pt| {
                shared_rclick.request_immediate_poll();
                if !popup_rclick.is_visible() {
                    if let Some(rect) = capsule_rclick.screen_rect() {
                        popup_rclick.show_anchored(rect, PANEL_WIDTH, PANEL_INITIAL_HEIGHT);
                    } else {
                        popup_rclick.show_near_cursor(PANEL_WIDTH, PANEL_INITIAL_HEIGHT);
                    }
                    let fps = popup_rclick.adaptive_anim_fps().clamp(60, 120);
                    shared_rclick.anim_fps.store(fps, Ordering::SeqCst);
                    shared_rclick.panel_open.store(true, Ordering::SeqCst);
                    shared_rclick.notify_anim();
                } else {
                    popup_rclick.invalidate();
                }
            })),
            on_theme_change: Some(Box::new(move |new_theme| {
                popup_theme.set_theme(new_theme);
                hover_theme.set_theme(new_theme);
            })),
        });

        // 建立线程安全 UI 调度桥（借助 `UiDispatcher::post` 在 UI 线程顺序消费命令）
        let (tx, rx) = std::sync::mpsc::channel::<UiCmd>();
        let dispatcher = capsule.dispatcher();
        let capsule_drain = capsule.clone();
        let popup_drain = popup.clone();
        let hover_drain = hover_card.clone();
        let shared_drain = Arc::clone(&shared);
        let ui_drain = Rc::clone(&ui_state);
        let capsule_anim = Rc::new(RefCell::new(CapsuleAnimState::default()));

        let rx_rc = Rc::new(RefCell::new(rx));
        let drain_fn = {
            let rx_rc = Rc::clone(&rx_rc);
            let capsule_d = capsule_drain.clone();
            let popup_d = popup_drain.clone();
            let hover_d = hover_drain.clone();
            let shared_d = Arc::clone(&shared_drain);
            let ui_d = Rc::clone(&ui_drain);
            let cap_anim_d = Rc::clone(&capsule_anim);
            move || {
                let mut need_invalidate = false;
                let mut data_updated = false;
                let mut got_anim_tick = false;
                if let Ok(r) = rx_rc.try_borrow() {
                    while let Ok(cmd) = r.try_recv() {
                        match cmd {
                            UiCmd::Update {
                                capsule: cap_opt,
                                invalidate_panel,
                            } => {
                                if let Some(st) = cap_opt {
                                    let (render_st, needs_anim) =
                                        cap_anim_d.borrow_mut().set_target(st);
                                    capsule_d.set_state(render_st);
                                    shared_d
                                        .capsule_animating
                                        .store(needs_anim, Ordering::SeqCst);
                                    if needs_anim {
                                        shared_d.notify_anim();
                                    }
                                }
                                if invalidate_panel {
                                    need_invalidate = true;
                                    data_updated = true;
                                }
                            }
                            UiCmd::AnimTick => {
                                got_anim_tick = true;
                            }
                            UiCmd::ShowPanel => {
                                if let Some(rect) = capsule_d.screen_rect() {
                                    popup_d.show_anchored(
                                        rect,
                                        PANEL_WIDTH,
                                        PANEL_INITIAL_HEIGHT,
                                    );
                                } else {
                                    popup_d.show_near_cursor(PANEL_WIDTH, PANEL_INITIAL_HEIGHT);
                                }
                                let fps = popup_d.adaptive_anim_fps().clamp(60, 120);
                                shared_d.anim_fps.store(fps, Ordering::SeqCst);
                                shared_d.panel_open.store(true, Ordering::SeqCst);
                                shared_d.notify_anim();
                                shared_d.request_immediate_poll();
                                need_invalidate = true;
                            }
                            UiCmd::SetTheme(dark) => {
                                let t = Theme::for_mode(dark);
                                popup_d.set_theme(t);
                                hover_d.set_theme(t);
                            }
                            UiCmd::SetAutoCombine(enabled) => {
                                capsule_d.set_auto_taskbar_combine(enabled);
                            }
                        }
                    }
                }
                if got_anim_tick {
                    if let Some((cap_st, still_anim)) = cap_anim_d.borrow_mut().tick_if_due() {
                        capsule_d.set_state(cap_st);
                        shared_d
                            .capsule_animating
                            .store(still_anim, Ordering::SeqCst);
                    }
                }
                let mut hero_clip: Option<ws_plugin_kit::d2d::Rect> = None;
                if got_anim_tick && popup_d.is_visible() {
                    let (vw, _) = popup_d.viewport_size();
                    let visible_hero = win_render::hero_dirty_rect(vw, popup_d.scroll_y());
                    if visible_hero.is_some() || need_invalidate {
                        let snap = shared_d.current_snapshot();
                        let target_speed = snap.estimated_live_tok_s.max(snap.live_tok_s);
                        let mut st = ui_d.borrow_mut();
                        let active = crate::ui::should_animate(&snap);
                        let settling = st.is_settling(target_speed);
                        if active || settling {
                            st.tick_now(target_speed, snap.redline_output);
                            let still_settling = st.is_settling(target_speed);
                            shared_d
                                .anim_settling
                                .store(still_settling, Ordering::SeqCst);
                            hero_clip = visible_hero;
                        } else {
                            shared_d.anim_settling.store(false, Ordering::SeqCst);
                            st.reset_anim_clock();
                        }
                    }
                }
                if popup_d.is_visible() {
                    if need_invalidate {
                        popup_d.invalidate();
                    } else if let Some(clip) = hero_clip {
                        let _ = popup_d.repaint_region(clip);
                    }
                }
                if data_updated && hover_d.is_visible() {
                    hover_d.invalidate();
                }
            }
        };

        UI_DRAIN_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                drain_fn();
                // 复制/刷新短暂状态结束后也触发一次轻重绘以恢复图标
                if popup_drain.is_visible() {
                    let mut st = ui_drain.borrow_mut();
                    let mut cleared = false;
                    if let Some(t) = st.copied_until {
                        if Instant::now() >= t {
                            st.copied_until = None;
                            cleared = true;
                        }
                    }
                    if let Some(t) = st.refreshing_until {
                        if Instant::now() >= t {
                            st.refreshing_until = None;
                            cleared = true;
                        }
                    }
                    drop(st);
                    if cleared {
                        popup_drain.invalidate();
                    }
                }
            }));
        });

        if let Ok(cfg) = shared.config.lock() {
            if cfg.auto_taskbar_combine {
                capsule.set_auto_taskbar_combine(true);
            }
        }
        let bridge = UiBridge {
            dispatcher: dispatcher.clone(),
            tx,
        };
        if let Ok(mut g) = shared.ui_bridge.lock() {
            *g = Some(bridge);
        }

        // 启动零后台耗电 30 FPS 动画调度线程（面板隐藏或静止时彻底阻塞在 Condvar，0% CPU）
        let shared_anim = Arc::clone(&shared);
        let _ = thread::Builder::new()
            .name("agy-anim".to_string())
            .spawn(move || anim_loop(shared_anim));

        // 启动模式分流
        if opts.standalone {
            shared.start_collector_once();
            if opts.open_immediately {
                shared.show_panel();
            }
        } else {
            let shared_rpc = Arc::clone(&shared);
            let _ = thread::Builder::new()
                .name("agy-rpc".to_string())
                .spawn(move || {
                    let mut handler = AgentSpeedRpcHandler::new(Arc::clone(&shared_rpc));
                    if let Err(e) = run_stdio_loop(&mut handler) {
                        log_stderr(&format!("[agent-speed] rpc loop ended with error: {e}"));
                    }
                    shared_rpc.request_shutdown();
                });
        }

        // 运行主线程 Win32 消息循环直至 `shutdown` 触发 `dispatcher.quit()`
        run_message_loop();

        // 清理原生窗口句柄与 thread-local 钩子
        UI_DRAIN_HOOK.with(|slot| {
            *slot.borrow_mut() = None;
        });
        hover_card.destroy();
        popup.destroy();
        capsule.destroy();
        Ok(())
    }

    /// 任务栏弧线与热力色轻量平滑插值态（1:1 `BarScene.cs`：约 300ms 内 30 FPS 收敛，收敛后零重绘零 CPU）。
    #[derive(Default)]
    struct CapsuleAnimState {
        target_state: Option<CapsuleState>,
        display_ratio: f32,
        target_ratio: f32,
        display_rgb: (f32, f32, f32),
        target_rgb: (f32, f32, f32),
        animating: bool,
        last_tick: Option<Instant>,
    }

    impl CapsuleAnimState {
        fn unpack_rgb(c: u32) -> (f32, f32, f32) {
            (
                ((c >> 16) & 0xFF) as f32,
                ((c >> 8) & 0xFF) as f32,
                (c & 0xFF) as f32,
            )
        }

        fn pack_rgb(rgb: (f32, f32, f32)) -> u32 {
            let r = rgb.0.round().clamp(0.0, 255.0) as u32;
            let g = rgb.1.round().clamp(0.0, 255.0) as u32;
            let b = rgb.2.round().clamp(0.0, 255.0) as u32;
            (r << 16) | (g << 8) | b
        }

        fn color_diff(a: (f32, f32, f32), b: (f32, f32, f32)) -> f32 {
            (a.0 - b.0)
                .abs()
                .max((a.1 - b.1).abs())
                .max((a.2 - b.2).abs())
        }

        fn set_target(&mut self, next: CapsuleState) -> (CapsuleState, bool) {
            let next_ratio = next.ring_ratio.unwrap_or(0.0);
            let next_rgb = Self::unpack_rgb(next.ring_rgb.unwrap_or(0x6B7280));
            if self.target_state.is_none() {
                self.display_ratio = next_ratio;
                self.target_ratio = next_ratio;
                self.display_rgb = next_rgb;
                self.target_rgb = next_rgb;
                self.animating = false;
                self.last_tick = None;
                self.target_state = Some(next.clone());
                return (next, false);
            }
            self.target_ratio = next_ratio;
            self.target_rgb = next_rgb;
            let needs = (self.display_ratio - self.target_ratio).abs() > 0.004
                || Self::color_diff(self.display_rgb, self.target_rgb) > 2.0;
            self.animating = needs;
            if needs {
                self.last_tick = Some(Instant::now());
            } else {
                self.display_ratio = self.target_ratio;
                self.display_rgb = self.target_rgb;
                self.last_tick = None;
            }
            let mut render = next.clone();
            if needs {
                render.ring_ratio = Some(self.display_ratio);
                render.ring_rgb = Some(Self::pack_rgb(self.display_rgb));
            }
            self.target_state = Some(next);
            (render, needs)
        }

        fn tick_if_due(&mut self) -> Option<(CapsuleState, bool)> {
            if !self.animating {
                return None;
            }
            let now = Instant::now();
            if let Some(prev) = self.last_tick {
                // 任务栏弧线滑行限频 20 FPS（50ms），消除多余分层窗口提交与主线程 CPU
                if now.saturating_duration_since(prev) < Duration::from_millis(48) {
                    return None;
                }
            }
            let dt = self
                .last_tick
                .map(|p| now.saturating_duration_since(p).as_secs_f32())
                .unwrap_or(1.0 / 20.0)
                .clamp(0.008, 0.12);
            self.last_tick = Some(now);

            let alpha = 1.0 - (-dt * 12.0).exp();
            self.display_ratio += (self.target_ratio - self.display_ratio) * alpha;
            self.display_rgb.0 += (self.target_rgb.0 - self.display_rgb.0) * alpha;
            self.display_rgb.1 += (self.target_rgb.1 - self.display_rgb.1) * alpha;
            self.display_rgb.2 += (self.target_rgb.2 - self.display_rgb.2) * alpha;

            let converged = (self.display_ratio - self.target_ratio).abs() <= 0.004
                && Self::color_diff(self.display_rgb, self.target_rgb) <= 2.0;
            let base = self.target_state.as_ref()?;
            let mut out = base.clone();
            if converged {
                self.display_ratio = self.target_ratio;
                self.display_rgb = self.target_rgb;
                self.animating = false;
                self.last_tick = None;
                Some((out, false))
            } else {
                out.ring_ratio = Some(self.display_ratio);
                out.ring_rgb = Some(Self::pack_rgb(self.display_rgb));
                Some((out, true))
            }
        }
    }

    /// 零后台耗电自适应动画调度器：
    /// - 弹窗打开且活跃/过渡：按显示器刷新率自适应 `60–120 FPS` 仅重绘顶部 Hero 局部脏区；
    /// - 仅任务栏弧线滑行过渡：`20 FPS`（`50ms`）收敛后立刻停表；
    /// - 面板关闭且任务栏已收敛：阻塞在 `Condvar::wait`，彻底零唤醒、零 CPU 占用。
    fn anim_loop(shared: Arc<SharedApp>) {
        let (lock, cv) = &shared.anim_gate;
        let panel_running = |s: &SharedApp| -> bool {
            s.panel_open.load(Ordering::Relaxed)
                && (s.anim_settling.load(Ordering::Relaxed)
                    || crate::ui::should_animate(&s.current_snapshot()))
        };
        let any_running = |s: &SharedApp| -> bool {
            panel_running(s) || s.capsule_animating.load(Ordering::Relaxed)
        };
        while !shared.shutdown.load(Ordering::SeqCst) {
            if !any_running(&shared) {
                let Ok(mut guard) = lock.lock() else {
                    break;
                };
                while !shared.shutdown.load(Ordering::SeqCst) && !any_running(&shared) {
                    *guard = false;
                    let Ok(next) = cv.wait(guard) else {
                        return;
                    };
                    guard = next;
                }
                continue;
            }

            let step = if panel_running(&shared) {
                let fps = shared.anim_fps.load(Ordering::Relaxed).clamp(60, 120) as u64;
                Duration::from_micros((1_000_000 / fps).max(8_000))
            } else {
                Duration::from_millis(50)
            };
            if let Ok(mut guard) = lock.lock() {
                *guard = false;
                let _ = cv.wait_timeout(guard, step);
            }
            if shared.shutdown.load(Ordering::SeqCst) {
                continue;
            }
            if any_running(&shared) {
                if let Ok(g) = shared.ui_bridge.lock() {
                    if let Some(ref b) = *g {
                        b.anim_tick();
                    }
                }
            }
        }
    }

    thread_local! {
        static UI_DRAIN_HOOK: RefCell<Option<Box<dyn FnMut()>>> = RefCell::new(None);
    }

    pub fn invoke_ui_drain() {
        UI_DRAIN_HOOK.with(|slot| {
            if let Ok(mut g) = slot.try_borrow_mut() {
                if let Some(ref mut f) = *g {
                    f();
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Cursor;
    use ws_plugin_kit::rpc::run_loop_with_io;

    #[test]
    fn cli_options_parse_standalone_flags() {
        let opts = CliOptions::from_args(vec![
            "--standalone".to_string(),
            "--open".to_string(),
            "--no-remote".to_string(),
        ]);
        assert!(opts.standalone);
        assert!(opts.open_immediately);
        assert!(opts.disable_remote);
    }

    #[test]
    fn rpc_lifecycle_initialize_query_action_settings_tray_shutdown() {
        let shared = SharedApp::new(true);
        // 预先标记已启动采集器，避免测试拉起真实本机扫描线程
        shared.collector_started.store(true, Ordering::SeqCst);

        let input = [
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "1",
                    "settings": {
                        "redlineOutput": 1500,
                        "chartSeconds": "300",
                        "showCost": false,
                        "heliumFallbackPrice": "hydrogen"
                    }
                }
            })
            .to_string(),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "query",
                "params": { "command": "speed", "text": "" }
            })
            .to_string(),
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "action",
                "params": { "command": "speed", "action": "default" }
            })
            .to_string(),
            json!({
                "jsonrpc": "2.0",
                "method": "settingsChanged",
                "params": { "settings": { "chartSeconds": "60", "showCost": true } }
            })
            .to_string(),
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "trayMenu",
                "params": {}
            })
            .to_string(),
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "shutdown",
                "params": {}
            })
            .to_string(),
        ]
        .join("\n")
            + "\n";

        let out_buf: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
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

        let mut handler = AgentSpeedRpcHandler::new(Arc::clone(&shared));
        run_loop_with_io(
            Cursor::new(input.into_bytes()),
            SharedWriter(Arc::clone(&out_buf)),
            &mut handler,
        )
        .unwrap();

        let text = String::from_utf8(out_buf.lock().unwrap().clone()).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 5);
        assert_eq!(lines[0]["id"], 1);
        assert_eq!(lines[0]["result"]["name"], PLUGIN_NAME);
        assert_eq!(lines[1]["id"], 2);
        assert!(lines[1]["result"]["items"].as_array().unwrap().len() >= 1);
        assert_eq!(lines[2]["id"], 3);
        assert_eq!(lines[2]["result"]["effects"][0]["type"], "copy");
        assert_eq!(lines[3]["id"], 4);
        assert!(lines[3]["result"]["items"].as_array().unwrap().len() >= 3);
        assert_eq!(lines[4]["id"], 5);
        assert!(shared.shutdown.load(Ordering::SeqCst));

        let cfg = shared.config.lock().unwrap();
        assert_eq!(cfg.metrics.redline_output, 1500.0);
        assert_eq!(cfg.metrics.chart_seconds, 60);
        assert!(cfg.metrics.show_cost);
    }
}
