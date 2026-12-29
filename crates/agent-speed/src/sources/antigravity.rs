//! Antigravity 本机 + 远程 SSH（如 `linux-dev`）增量只读采集源。
//!
//! 1:1 源码直译对齐上游 `zoefix/agent-speed`（`AntigravityDatabase.cs`、`AntigravityParser.cs`、
//! `AntigravityRecords.cs`、`AntigravityPaths.cs`、`RemoteClock.cs`）：
//! 1. 多目录自动发现 `~/.gemini/{antigravity-cli, antigravity, antigravity-ide}/conversations/*.db`（跳过 `*-backup`）。
//! 2. 单库只读增量读取 `trajectory_metadata_blob`、`gen_metadata`、`executor_metadata`、`steps`（全 `step_type`，
//!    带 `1 MiB` 体积保护，绝不读取 `step_payload` 或任何对话正文）。
//! 3. 严格执行 `AntigravityParser.UpdatePhase()` 状态机（基于最新步 `_latest` 与 `executor_metadata` 的
//!    `TerminationReason != 0 && LastStepIdx >= latest.Idx`），精确区分 `Generating` / `Tools` / `Idle` 与 `InFlightStartMs`。
//! 4. 远程主机通过 `ssh -o BatchMode=yes` 运行同源只读 Python 探针（500ms 周期 + 时钟偏移校正 + 5/10/20/40s 断线退避）。

use crate::proto::{
    extract_effort, fnv1a_64, parse_executor_metadata, parse_planner_step_metadata,
    parse_step_times, parse_tool_step_metadata, parse_trajectory_metadata_blob, ModelCatalog,
    TrajectoryMetaBlob,
};
use crate::source::{
    format_local_date, host_display_name, local_day_start_epoch_secs, now_epoch_ms,
    system_tz_offset_secs, AgentPhase, AgentSource, HostConnectionState, HostConnectionStatus,
    LiveAgentNode, ToolCallSample, TurnSample, TurnStatus,
};
use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Antigravity 数据源配置。
#[derive(Debug, Clone)]
pub struct AntigravityConfig {
    /// 本机 `.gemini/antigravity` 根目录；为空时自动探测。
    pub local_root: Option<PathBuf>,
    /// 远程 SSH 主机列表（如 `["linux-dev"]`）。
    pub remote_hosts: Vec<String>,
    /// 本地时区偏移秒数（如 `+28800` 对应 `Asia/Shanghai`）。
    pub tz_offset_secs: i32,
    /// 回溯窗口（相对本地当日零点额外回溯的秒数，默认 1 天 = 86400s）。
    pub lookback_before_today_secs: i64,
}

impl Default for AntigravityConfig {
    fn default() -> Self {
        Self {
            local_root: default_local_antigravity_root(),
            remote_hosts: Vec::new(),
            tz_offset_secs: system_tz_offset_secs(),
            lookback_before_today_secs: 86_400,
        }
    }
}

/// 探测本机默认 Antigravity 数据目录。
pub fn default_local_antigravity_root() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .map(|p| p.join(".gemini").join("antigravity"))
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .map(|p| p.join(".gemini").join("antigravity"))
    }
}

/// 1:1 对齐上游 `AntigravityPaths.StoreNames`：若配置为默认 `.gemini/antigravity`，
/// 自动同时发现同级 `antigravity-cli`、`antigravity`、`antigravity-ide`（跳过 `*-backup`）。
fn resolve_store_roots(local_root: Option<&Path>) -> Vec<PathBuf> {
    let Some(root) = local_root else {
        return Vec::new();
    };
    let name_is_default = root
        .file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.eq_ignore_ascii_case("antigravity"))
        .unwrap_or(false);
    let parent_is_gemini = root
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .map(|s| s.eq_ignore_ascii_case(".gemini"))
        .unwrap_or(false);

    if name_is_default && parent_is_gemini {
        if let Some(gemini_dir) = root.parent() {
            let mut out = Vec::new();
            for store in ["antigravity-cli", "antigravity", "antigravity-ide"] {
                let candidate = gemini_dir.join(store);
                if candidate.is_dir() && !is_backup_store(&candidate) {
                    out.push(candidate);
                }
            }
            if !out.is_empty() {
                return out;
            }
        }
    }
    if !is_backup_store(root) {
        vec![root.to_path_buf()]
    } else {
        Vec::new()
    }
}

fn is_backup_store(path: &Path) -> bool {
    path.file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase().ends_with("-backup"))
        .unwrap_or(false)
}

/// 解析逗号/分号/空白分隔的 `remoteHosts` 设置字符串。
pub fn parse_remote_hosts_setting(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in raw.split(|c: char| c == ',' || c == ';' || c.is_whitespace()) {
        let host = part.trim();
        if !host.is_empty() && !out.iter().any(|h| h == host) {
            out.push(host.to_string());
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct FileFingerprint {
    db_size: u64,
    db_mtime_ns: u128,
    wal_size: u64,
    wal_mtime_ns: u128,
}

impl FileFingerprint {
    fn latest_mtime_ms(&self) -> i64 {
        // 绝不把 `-shm` mtime 算作写入时间（只读打开 WAL 库也会触碰 `-shm`）
        ((self.db_mtime_ns.max(self.wal_mtime_ns)) / 1_000_000) as i64
    }
}

fn read_file_fingerprint(db_path: &Path) -> Option<FileFingerprint> {
    let db_meta = fs::metadata(db_path).ok()?;
    let db_size = db_meta.len();
    let db_mtime_ns = system_time_to_ns(db_meta.modified().ok());

    let mut wal_os = db_path.as_os_str().to_os_string();
    wal_os.push("-wal");
    let wal_path = PathBuf::from(wal_os);
    let (wal_size, wal_mtime_ns) = match fs::metadata(&wal_path) {
        Ok(m) => (m.len(), system_time_to_ns(m.modified().ok())),
        Err(_) => (0, 0),
    };

    Some(FileFingerprint {
        db_size,
        db_mtime_ns,
        wal_size,
        wal_mtime_ns,
    })
}

fn system_time_to_ns(t: Option<SystemTime>) -> u128 {
    t.and_then(|st| st.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

#[derive(Debug, Clone, Default)]
struct SummaryCacheEntry {
    title: String,
    agent_name: Option<String>,
    parent_conversation_id: Option<String>,
}

/// 上游 `AntigravityDatabase.MaxBlobBytes`（1 MiB 元数据体积保护上限）。
const MAX_META_BLOB_BYTES: usize = 1024 * 1024;
/// 上游 `AntigravityCursors.MaxOpenSteps`（单库在途开放步骤追踪上限，超出淘汰最旧 idx）。
const MAX_OPEN_STEPS: usize = 256;
/// 上游 `AntigravityParser.CopiedHistoryMs`（早于会话创建时间 2s 的步骤视为 Fork 复制历史步跳过）。
const COPIED_HISTORY_MS: i64 = 2_000;
/// 上游 `StepCodes.MaxTokens`（超过此值视为异常 metadata 跳过）。
const MAX_PLAUSIBLE_TOKENS: u64 = 10_000_000;
/// 上游 `StepCodes` 常量。
const STEP_USER_INPUT: u32 = 14;
const STEP_PLANNER_RESPONSE: u32 = 15;
const STEP_TOOL_CALL: u32 = 132;
const STATUS_DONE: u32 = 3;

/// 单会话最新步骤快照（用于 1:1 复刻 `AntigravityParser.UpdatePhase()`）。
#[derive(Debug, Clone)]
struct LatestStepInfo {
    idx: i64,
    step_type: u32,
    status: u32,
    created_ms: Option<i64>,
    completed_ms: Option<i64>,
    tool_name: Option<String>,
}

/// 1:1 逐行直译上游 `AntigravityParser.cs:321-357` `UpdatePhase()`。
fn compute_agent_phase(
    latest: Option<&LatestStepInfo>,
    max_terminated_step_idx: Option<i64>,
) -> (AgentPhase, Option<i64>) {
    let Some(latest) = latest else {
        return (AgentPhase::Idle, None);
    };
    if let Some(term_idx) = max_terminated_step_idx {
        if term_idx >= latest.idx {
            return (AgentPhase::Idle, None);
        }
    }

    let open = TurnStatus::is_agy_open(latest.status);
    match latest.step_type {
        STEP_PLANNER_RESPONSE => {
            if open {
                (AgentPhase::Generating, latest.created_ms)
            } else {
                (AgentPhase::Idle, None)
            }
        }
        STEP_USER_INPUT => {
            if TurnStatus::is_agy_failed(latest.status) {
                (AgentPhase::Idle, None)
            } else {
                (AgentPhase::Generating, latest.created_ms)
            }
        }
        _ => {
            if open {
                (AgentPhase::Tools, None)
            } else if latest.status == STATUS_DONE {
                (
                    AgentPhase::Generating,
                    latest.completed_ms.or(latest.created_ms),
                )
            } else {
                (AgentPhase::Idle, None)
            }
        }
    }
}

#[derive(Debug, Clone)]
struct LocalDbState {
    fingerprint: FileFingerprint,
    #[allow(dead_code)]
    last_scan_ms: i64,
    last_step_idx: i64,
    last_gen_idx: i64,
    last_exec_idx: i64,
    /// 全部 `IsOpen(status)` 的 step `idx`（不限于 step_type 15/132），最多保留最新 256 条。
    open_steps: BTreeSet<i64>,
    /// 所有 `termination_reason != 0` 的 `executor_metadata` 行中最大的 `last_step_idx`。
    max_terminated_step_idx: Option<i64>,
    /// 最高 `idx` 的最新有效步骤（`UpdatePhase` 唯一依据）。
    latest_step: Option<LatestStepInfo>,
    /// 严格对齐上游 `TranscriptParser.LastLineMs`（所有非复制历史步时间戳 + 会话创建时间的最大值）。
    last_line_ms: Option<i64>,
    /// 当前由 `compute_agent_phase` 计算出的阶段与在途起点。
    phase: AgentPhase,
    in_flight_start_ms: Option<i64>,
    traj_meta: TrajectoryMetaBlob,
    has_traj_meta: bool,
    local_catalog: ModelCatalog,
    last_model: String,
    last_effort: Option<String>,
}

impl LocalDbState {
    fn new(fingerprint: FileFingerprint, now_ms: i64) -> Self {
        Self {
            fingerprint,
            last_scan_ms: now_ms,
            last_step_idx: -1,
            last_gen_idx: -1,
            last_exec_idx: -1,
            open_steps: BTreeSet::new(),
            max_terminated_step_idx: None,
            latest_step: None,
            last_line_ms: None,
            phase: AgentPhase::Idle,
            in_flight_start_ms: None,
            traj_meta: TrajectoryMetaBlob::default(),
            has_traj_meta: false,
            local_catalog: ModelCatalog::new(),
            last_model: String::new(),
            last_effort: None,
        }
    }

    fn touch(&mut self, ts_ms: i64) {
        self.last_line_ms = Some(match self.last_line_ms {
            Some(prev) => prev.max(ts_ms),
            None => ts_ms,
        });
    }

    fn trim_open_steps(&mut self) {
        while self.open_steps.len() > MAX_OPEN_STEPS {
            if let Some(&min_idx) = self.open_steps.iter().next() {
                self.open_steps.remove(&min_idx);
            } else {
                break;
            }
        }
    }

    fn refresh_phase(&mut self) {
        let (phase, start) =
            compute_agent_phase(self.latest_step.as_ref(), self.max_terminated_step_idx);
        self.phase = phase;
        self.in_flight_start_ms = start;
    }
}

#[derive(Debug, Default)]
struct RemoteSharedInbox {
    turns: VecDeque<TurnSample>,
    tools: VecDeque<ToolCallSample>,
    /// `host -> (conversation_id -> LiveAgentNode)`
    live_by_host: HashMap<String, HashMap<String, LiveAgentNode>>,
    /// `host -> HostConnectionStatus`
    statuses: HashMap<String, HostConnectionStatus>,
    /// `host -> 最近 8 次 tick 的 (remote_ts - local_recv_ms) 采样`，取最大值估算最小延迟时钟偏移 `δ = remote - local`
    clock_samples: HashMap<String, VecDeque<i64>>,
    /// 远程探针最近一次推送的官方 `agy usage --json` 账号额度快照
    latest_quota: Option<crate::quota::QuotaSnapshot>,
    /// 远程数据自上次 `poll_into_engine` 后是否有非心跳变更
    dirty: bool,
}

struct RemoteWorkerHandle {
    host: String,
    stop: Arc<AtomicBool>,
    /// 持有子进程 `stdin` 句柄，停机时主动关闭可让远端 `agent-speed-probe` `<1ms` 秒退
    active_stdin: Arc<Mutex<Option<ChildStdin>>>,
    join: Option<JoinHandle<()>>,
}

impl RemoteWorkerHandle {
    fn stop_and_join(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Ok(mut guard) = self.active_stdin.lock() {
            let _ = guard.take();
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for RemoteWorkerHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Ok(mut guard) = self.active_stdin.lock() {
            let _ = guard.take();
        }
    }
}

/// Antigravity 跨主机增量采集源（本机直读 SQLite + 远程 SSH 轻量只读探针）。
pub struct AntigravitySource {
    config: AntigravityConfig,
    /// 本机按 `conversation_id` 追踪的增量游标
    local_dbs: HashMap<String, LocalDbState>,
    /// 本机已知 `conversation_id -> .db 路径` 缓存（由 5s 全量目录发现维护，避免 100ms–500ms 频繁 `read_dir`）
    tracked_paths: HashMap<String, PathBuf>,
    /// 由 `mark_dirty()`（Windows `ReadDirectoryChangesW`）标记的脏会话 ID，0ms 强制重读
    dirty_cids: HashSet<String>,
    /// 上次全量目录枚举（`read_dir` + `summaries`）时间戳
    last_discovery_ms: i64,
    /// 本机各 store 的 `conversation_summaries.db` 标题缓存指纹
    summaries_fps: HashMap<PathBuf, FileFingerprint>,
    summaries_cache: HashMap<String, SummaryCacheEntry>,
    /// 跨所有会话共享的模型枚举目录
    global_catalog: ModelCatalog,
    /// 跨 Fork 会话去重集合（存储 `fnv1a_64(key)`）
    seen_response_ids: HashSet<u64>,
    /// 本机增量工具调用待取队列
    pending_tools: VecDeque<ToolCallSample>,
    /// 本机最近同步时间
    local_last_sync_ms: Option<i64>,
    /// 自上次 `poll_into_engine` 后本地是否有扫描变更
    local_changed_since_poll: bool,
    /// 远程主机异步线程共享队列
    remote_inbox: Arc<Mutex<RemoteSharedInbox>>,
    remote_workers: Vec<RemoteWorkerHandle>,
}

impl AntigravitySource {
    pub fn new(config: AntigravityConfig) -> Self {
        let remote_inbox = Arc::new(Mutex::new(RemoteSharedInbox::default()));
        let mut src = Self {
            config: config.clone(),
            local_dbs: HashMap::new(),
            tracked_paths: HashMap::new(),
            dirty_cids: HashSet::new(),
            last_discovery_ms: 0,
            summaries_fps: HashMap::new(),
            summaries_cache: HashMap::new(),
            global_catalog: ModelCatalog::new(),
            seen_response_ids: HashSet::new(),
            pending_tools: VecDeque::new(),
            local_last_sync_ms: None,
            local_changed_since_poll: true,
            remote_inbox,
            remote_workers: Vec::new(),
        };
        src.sync_remote_workers(&config.remote_hosts);
        src
    }

    /// 动态更新远程 SSH 主机列表（响应 WinShun `settingsChanged`）。
    /// 取走远程探针推送的最新官方 `agy` 额度快照（若无新增返回 `None`）。
    pub fn take_remote_quota(&self) -> Option<crate::quota::QuotaSnapshot> {
        self.remote_inbox
            .lock()
            .ok()
            .and_then(|mut g| g.latest_quota.take())
    }

    /// 通过现有 SSH 长连接 stdin 通知远端 `agent-speed-probe` 立刻重拉一次 `agy usage --json`。
    pub fn request_remote_quota_refresh(&self) {
        for w in &self.remote_workers {
            if let Ok(mut slot) = w.active_stdin.lock() {
                if let Some(ref mut stdin) = *slot {
                    let _ = stdin.write_all(b"refresh_quota\n");
                    let _ = stdin.flush();
                }
            }
        }
    }

    pub fn update_remote_hosts(&mut self, hosts: Vec<String>) {
        self.config.remote_hosts = hosts.clone();
        self.sync_remote_workers(&hosts);
    }

    /// 返回本机所有需要监听 `.db` / `.db-wal` 变更的 `conversations` 目录路径，
    /// 供 `main.rs` 挂载 Windows `ReadDirectoryChangesW`（`80ms` 防抖触发立即刷新）。
    pub fn watch_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        for root in resolve_store_roots(self.config.local_root.as_deref()) {
            let conv_dir = root.join("conversations");
            if conv_dir.is_dir() && !dirs.iter().any(|d| d == &conv_dir) {
                dirs.push(conv_dir);
            }
        }
        dirs
    }

    /// 供 Windows `ReadDirectoryChangesW` 回调标记发生写入的 `.db` / `.db-wal` 路径：
    /// 自动剥离 `-wal` 后缀并把对应 `cid` 标脏，下一次轮询 0ms 立即强制重读该库（即使 NTFS mtime 未变）。
    pub fn mark_dirty(&mut self, paths: &[PathBuf]) {
        for p in paths {
            self.mark_dirty_path(p);
        }
    }

    /// 标记单个变更的 `.db` / `.db-wal` 路径为脏。
    pub fn mark_dirty_path(&mut self, path: &Path) {
        let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
            return;
        };
        let db_path = if let Some(stripped) = fname.strip_suffix("-wal") {
            if !stripped.ends_with(".db") {
                return;
            }
            path.with_file_name(stripped)
        } else if fname.ends_with(".db") {
            path.to_path_buf()
        } else {
            return;
        };
        let Some(cid) = db_path
            .file_stem()
            .and_then(|s| s.to_str())
            .map(|s| s.to_string())
        else {
            return;
        };
        self.tracked_paths.insert(cid.clone(), db_path);
        self.dirty_cids.insert(cid);
    }

    /// 极速增量采集并按需喂入 [`crate::metrics::MetricsEngine`]：
    /// 若本机无变更且远端无非心跳新数据，**完全跳过 `active_agents()` 129+ 节点克隆与 `ingest_batch` 锁开销**（`<0.05ms`），
    /// 返回 `true` 表示引擎状态有新变化。
    pub fn poll_into_engine(
        &mut self,
        engine: &mut crate::metrics::MetricsEngine,
        now_ms: i64,
    ) -> bool {
        engine.register_source_meta(self.id(), self.display_name(), self.color_rgb());
        self.local_changed_since_poll = false;
        let mut turns = Vec::new();
        self.poll_local(&mut turns);
        let remote_dirty = self.drain_remote(&mut turns);
        let tools: Vec<ToolCallSample> = self.pending_tools.drain(..).collect();

        if !self.local_changed_since_poll && !remote_dirty && turns.is_empty() && tools.is_empty() {
            return false;
        }
        let active = self.active_agents();
        let statuses = self.host_statuses();
        engine.ingest_batch(self.id(), turns, tools, active, statuses, now_ms);
        true
    }

    /// 显式停止所有远程后台线程（用于 `shutdown` 快速退出）。
    pub fn shutdown(&mut self) {
        for w in &mut self.remote_workers {
            w.stop_and_join();
        }
        self.remote_workers.clear();
    }

    fn sync_remote_workers(&mut self, desired_hosts: &[String]) {
        // 停止已移除的远程主机线程
        let mut i = 0;
        while i < self.remote_workers.len() {
            if !desired_hosts.iter().any(|h| h == &self.remote_workers[i].host) {
                let mut w = self.remote_workers.remove(i);
                w.stop_and_join();
                if let Ok(mut inbox) = self.remote_inbox.lock() {
                    inbox.live_by_host.remove(&w.host);
                    inbox.statuses.remove(&w.host);
                    inbox.clock_samples.remove(&w.host);
                }
            } else {
                i += 1;
            }
        }
        // 启动新增的远程主机线程
        for host in desired_hosts {
            if self.remote_workers.iter().any(|w| &w.host == host) {
                continue;
            }
            let stop = Arc::new(AtomicBool::new(false));
            let stop_clone = Arc::clone(&stop);
            let active_stdin = Arc::new(Mutex::new(None));
            let stdin_clone = Arc::clone(&active_stdin);
            let inbox_clone = Arc::clone(&self.remote_inbox);
            let host_clone = host.clone();
            let tz_offset = self.config.tz_offset_secs;
            let lookback = self.config.lookback_before_today_secs;

            if let Ok(mut inbox) = self.remote_inbox.lock() {
                inbox.statuses.insert(
                    host.clone(),
                    HostConnectionStatus {
                        host: host.clone(),
                        display_name: host_display_name(host),
                        state: HostConnectionState::Reconnecting {
                            backoff_secs: 0,
                            last_error: "正在连接...".to_string(),
                        },
                        last_sync_ms: None,
                    },
                );
            }

            let join = thread::Builder::new()
                .name(format!("agy-remote-{host}"))
                .spawn(move || {
                    remote_probe_thread_loop(
                        host_clone,
                        tz_offset,
                        lookback,
                        stop_clone,
                        stdin_clone,
                        inbox_clone,
                    );
                })
                .ok();

            self.remote_workers.push(RemoteWorkerHandle {
                host: host.clone(),
                stop,
                active_stdin,
                join,
            });
        }
    }

    /// 刷新指定 store 下 `conversation_summaries.db` 标题缓存（只读且严禁读取正文列）。
    fn refresh_local_summaries(&mut self, root: &Path) {
        let path = root.join("conversation_summaries.db");
        let Some(fp) = read_file_fingerprint(&path) else {
            return;
        };
        if self.summaries_fps.get(&path) == Some(&fp) {
            return;
        }
        let Ok(conn) = open_sqlite_readonly(&path) else {
            return;
        };
        let Ok(mut stmt) = conn.prepare(
            "SELECT conversation_id, title, agent_name, parent_conversation_id \
             FROM conversation_summaries WHERE title != '' OR agent_name != ''",
        ) else {
            return;
        };
        let Ok(rows) = stmt.query_map([], |row| {
            let cid: String = row.get(0)?;
            let title: String = row.get::<_, Option<String>>(1)?.unwrap_or_default();
            let agent_name: String = row.get::<_, Option<String>>(2)?.unwrap_or_default();
            let parent_cid: String = row.get::<_, Option<String>>(3)?.unwrap_or_default();
            Ok((cid, title, agent_name, parent_cid))
        }) else {
            return;
        };

        for row in rows.flatten() {
            let (cid, title, agent_name, parent_cid) = row;
            self.summaries_cache.insert(
                cid,
                SummaryCacheEntry {
                    title,
                    agent_name: if agent_name.is_empty() {
                        None
                    } else {
                        Some(agent_name)
                    },
                    parent_conversation_id: if parent_cid.is_empty() {
                        None
                    } else {
                        Some(parent_cid)
                    },
                },
            );
        }
        self.summaries_fps.insert(path, fp);
    }

    /// 增量扫描本机全部 store 下的 `conversations/*.db`。
    /// - 全量目录枚举（发现新 `.db` + 刷新 `conversation_summaries.db`）每 `5s` 执行一次；
    /// - 100ms–500ms 高频轮询仅对脏路径（`mark_dirty`）与近 10 分钟热库做极轻 `stat`；
    /// - 指纹未变的空闲库 0 次 SQLite 打开，指纹未变的活跃库每 `3000ms` 兜底复查一次（防 NTFS WAL 原地复用帧）。
    fn poll_local(&mut self, out_turns: &mut Vec<TurnSample>) {
        let now_ms = now_epoch_ms();
        let cutoff_secs = local_day_start_epoch_secs(now_ms, self.config.tz_offset_secs)
            - self.config.lookback_before_today_secs;
        let cutoff_ms = cutoff_secs.saturating_mul(1000);

        let do_discovery = self.last_discovery_ms == 0
            || now_ms.saturating_sub(self.last_discovery_ms) >= 5_000;

        let mut candidates: Vec<(String, PathBuf, bool)> = Vec::new();
        let mut seen_cand: HashSet<String> = HashSet::new();

        // 1. 优先消费目录监听标脏的具体 DB（0ms 强制重读）
        let dirty_batch: Vec<String> = self.dirty_cids.drain().collect();
        for cid in dirty_batch {
            if let Some(path) = self.tracked_paths.get(&cid).cloned() {
                if seen_cand.insert(cid.clone()) {
                    candidates.push((cid, path, true));
                }
            }
        }

        if do_discovery {
            self.last_discovery_ms = now_ms;
            let roots = resolve_store_roots(self.config.local_root.as_deref());
            for root in roots {
                let conv_dir = root.join("conversations");
                if !conv_dir.is_dir() {
                    continue;
                }
                self.refresh_local_summaries(&root);

                let Ok(entries) = fs::read_dir(&conv_dir) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.extension().and_then(|e| e.to_str()) != Some("db") {
                        continue;
                    }
                    let Some(cid) = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .map(|s| s.to_string())
                    else {
                        continue;
                    };
                    self.tracked_paths.insert(cid.clone(), path.clone());
                    if seen_cand.insert(cid.clone()) {
                        candidates.push((cid, path, false));
                    }
                }
            }
        } else {
            // 非全量发现周期：仅 stat 近期 10 分钟内活跃过或仍处非 Idle 态的已知热库
            for (cid, st) in &self.local_dbs {
                let last_t = st.last_line_ms.unwrap_or(st.fingerprint.latest_mtime_ms());
                let is_recent_or_active = st.phase != AgentPhase::Idle
                    || !st.open_steps.is_empty()
                    || now_ms.saturating_sub(last_t) <= 600_000;
                if !is_recent_or_active {
                    continue;
                }
                if let Some(path) = self.tracked_paths.get(cid).cloned() {
                    if seen_cand.insert(cid.clone()) {
                        candidates.push((cid.clone(), path, false));
                    }
                }
            }
        }

        for (cid, path, is_dirty) in candidates {
            let Some(fp) = read_file_fingerprint(&path) else {
                continue;
            };
            let already_tracked = self.local_dbs.contains_key(&cid);
            if !already_tracked && !is_dirty && fp.latest_mtime_ms() < cutoff_ms {
                continue;
            }
            if !is_dirty {
                if let Some(st) = self.local_dbs.get(&cid) {
                    if st.fingerprint == fp {
                        // Windows NTFS 下 WAL 原地复用帧可能不改 mtime，活跃库每 3000ms 兜底复查一次；
                        // Linux ext4/overlayfs 下 WAL 写入必改 mtime_ns/size，指纹未变直接跳过！
                        #[cfg(windows)]
                        {
                            let active = st.phase != AgentPhase::Idle || !st.open_steps.is_empty();
                            if !active || now_ms.saturating_sub(st.last_scan_ms) < 3_000 {
                                continue;
                            }
                        }
                        #[cfg(not(windows))]
                        {
                            continue;
                        }
                    }
                }
            } else {
                // 即便被 inotify 标脏：Linux 下若 (db/wal size & mtime_ns) 与刚扫完完全一致且非空 wal 未变，跳过以防空事件重扫
                #[cfg(not(windows))]
                if let Some(st) = self.local_dbs.get(&cid) {
                    if st.fingerprint == fp && fp.wal_size == 0 {
                        // 允许单测/真实写入刚提交到主 .db 时被重扫，仅跳过 wal_size==0 且同指纹的空通知？
                        // 若真写入主 .db，至少 db_size 或 db_mtime_ns 会变；但为兼容 0ms 连续写入单测，
                        // 仅当距离上次扫描 >= 100ms 且指纹完全未变时判定为伪事件跳过！
                        if now_ms.saturating_sub(st.last_scan_ms) >= 100 {
                            continue;
                        }
                    }
                }
            }

            self.scan_local_db(&cid, &path, fp, now_ms, out_turns);
            self.local_changed_since_poll = true;
        }

        self.local_last_sync_ms = Some(now_ms);
    }

    fn scan_local_db(
        &mut self,
        cid: &str,
        path: &Path,
        fp: FileFingerprint,
        now_ms: i64,
        out_turns: &mut Vec<TurnSample>,
    ) {
        let Ok(conn) = open_sqlite_readonly(path) else {
            return;
        };

        let mut state = self
            .local_dbs
            .remove(cid)
            .unwrap_or_else(|| LocalDbState::new(fp, now_ms));
        state.fingerprint = fp;
        state.last_scan_ms = now_ms;

        // 1. trajectory_metadata_blob (<= 1 MiB 体积保护)
        if !state.has_traj_meta {
            if let Ok(blob) = conn.query_row(
                "SELECT CASE WHEN length(data) <= 1048576 THEN data END FROM trajectory_metadata_blob ORDER BY rowid LIMIT 1",
                [],
                |row| row.get::<_, Option<Vec<u8>>>(0),
            ) {
                if let Some(b) = blob {
                    state.traj_meta = parse_trajectory_metadata_blob(&b);
                    if let Some(c) = state.traj_meta.created_ms {
                        state.touch(c);
                    }
                    state.has_traj_meta = true;
                }
            }
        }

        // 2. gen_metadata (增量吸收动态模型枚举与 effort 变体串，<= 1 MiB 保护)
        if let Ok(mut stmt) = conn.prepare(
            "SELECT idx, CASE WHEN length(data) <= 1048576 THEN data END FROM gen_metadata WHERE idx > ?1 ORDER BY idx, rowid",
        ) {
            if let Ok(rows) = stmt.query_map([state.last_gen_idx], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, Option<Vec<u8>>>(1)?))
            }) {
                for row in rows.flatten() {
                    let (gidx, data_opt) = row;
                    if let Some(data) = data_opt {
                        state.local_catalog.ingest_gen_metadata(&data);
                    }
                    if gidx > state.last_gen_idx {
                        state.last_gen_idx = gidx;
                    }
                }
            }
        }
        self.global_catalog.merge_from(&state.local_catalog);

        // 3. executor_metadata (1:1 对齐 `AntigravityDatabase.ReadExecutors`，<= 1 MiB 保护)
        if let Ok(mut stmt) = conn.prepare(
            "SELECT idx, CASE WHEN length(data) <= 1048576 THEN data END FROM executor_metadata WHERE idx > ?1 ORDER BY idx, rowid",
        ) {
            if let Ok(rows) = stmt.query_map([state.last_exec_idx], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, Option<Vec<u8>>>(1)?))
            }) {
                for row in rows.flatten() {
                    let (eidx, data_opt) = row;
                    if eidx > state.last_exec_idx {
                        state.last_exec_idx = eidx;
                    }
                    if let Some(data) = data_opt {
                        let ex = parse_executor_metadata(&data);
                        if ex.termination_reason != 0 {
                            state.max_terminated_step_idx = Some(match state.max_terminated_step_idx {
                                Some(prev) => prev.max(ex.last_step_idx),
                                None => ex.last_step_idx,
                            });
                        }
                        if state.last_model.is_empty() {
                            if let Some(ref m) = ex.model {
                                state.last_model = m.clone();
                                state.last_effort = extract_effort("", m).or(ex.thinking_level);
                            }
                        }
                    }
                }
            }
        }

        // 4. 1:1 对齐上游 `AntigravityDatabase.ReadSteps`：读取全部 `step_type`（含 14/15/23/101/132），
        // 绝不读 `step_payload`！用 `UNION ALL` 双主键 `PK seek`（替代退化为全表 `SCAN steps` 的 `OR idx IN (...)`）！
        let rescan_idxs: Vec<i64> = state.open_steps.iter().copied().collect();
        let build_steps_sql = |with_err: bool| -> String {
            let err_col = if with_err {
                ", (error_details IS NOT NULL)"
            } else {
                ", 0"
            };
            if rescan_idxs.is_empty() {
                format!(
                    "SELECT idx, step_type, status, CASE WHEN length(metadata) <= {MAX_META_BLOB_BYTES} THEN metadata END{err_col} \
                     FROM steps WHERE idx > ?1 ORDER BY idx"
                )
            } else {
                let in_list = rescan_idxs
                    .iter()
                    .map(|i| i.to_string())
                    .collect::<Vec<_>>()
                    .join(",");
                format!(
                    "SELECT idx, step_type, status, CASE WHEN length(metadata) <= {MAX_META_BLOB_BYTES} THEN metadata END{err_col} \
                     FROM steps WHERE idx > ?1 \
                     UNION ALL \
                     SELECT idx, step_type, status, CASE WHEN length(metadata) <= {MAX_META_BLOB_BYTES} THEN metadata END{err_col} \
                     FROM steps WHERE idx IN ({in_list}) AND idx <= ?1 \
                     ORDER BY idx"
                )
            }
        };

        let summary = self.summaries_cache.get(cid).cloned();
        let parent_cid = state
            .traj_meta
            .parent_conversation_id
            .clone()
            .or_else(|| summary.as_ref().and_then(|s| s.parent_conversation_id.clone()));
        let root_cid = state.traj_meta.root_conversation_id.clone();
        let agent_name = state
            .traj_meta
            .agent_name
            .clone()
            .or_else(|| summary.as_ref().and_then(|s| s.agent_name.clone()));
        let agent_role = state.traj_meta.swarm_role.clone();
        let title = summary
            .as_ref()
            .map(|s| s.title.clone())
            .filter(|t| !t.is_empty());

        let stmt_res = conn
            .prepare(&build_steps_sql(true))
            .or_else(|_| conn.prepare(&build_steps_sql(false)));
        if let Ok(mut stmt) = stmt_res {
            if let Ok(rows) = stmt.query_map([state.last_step_idx], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, u32>(1)?,
                    row.get::<_, u32>(2)?,
                    row.get::<_, Option<Vec<u8>>>(3)?,
                    row.get::<_, i64>(4)? != 0,
                ))
            }) {
                for row in rows.flatten() {
                    let (idx, step_type, status_code, meta_opt, has_err) = row;
                    if idx > state.last_step_idx {
                        state.last_step_idx = idx;
                    }
                    let is_open = TurnStatus::is_agy_open(status_code);
                    if is_open {
                        state.open_steps.insert(idx);
                    } else {
                        state.open_steps.remove(&idx);
                    }

                    // 1:1 `AntigravityParser.cs:156`: 无有效 metadata 的行不更新 `_latest` 也不触碰时间
                    let Some(meta_bytes) = meta_opt else {
                        continue;
                    };

                    if step_type == STEP_PLANNER_RESPONSE {
                        let p = parse_planner_step_metadata(&meta_bytes);

                        // 上游 `StepCodes.MaxTokens` 异常防护（等同 `ProtoFormatException` 丢弃该行）
                        if p.usage.uncached_input > MAX_PLAUSIBLE_TOKENS
                            || p.usage.output > MAX_PLAUSIBLE_TOKENS
                            || p.usage.cache_read > MAX_PLAUSIBLE_TOKENS
                            || p.usage.thinking_output > MAX_PLAUSIBLE_TOKENS
                            || p.usage.answer_output > MAX_PLAUSIBLE_TOKENS
                        {
                            continue;
                        }

                        // 上游 `CopiedHistoryMs`：跳过早于会话创建时间 2s 的 Fork 复制历史步
                        if let (Some(traj_c), Some(step_c)) =
                            (state.traj_meta.created_ms, p.t1_created_ms)
                        {
                            if step_c < traj_c - COPIED_HISTORY_MS {
                                continue;
                            }
                        }

                        let latest_step_time = [
                            p.t1_created_ms,
                            p.t6_stream_start_ms,
                            p.t7_completed_ms,
                            p.t8_ended_ms,
                            p.t22_last_chunk_ms,
                            p.t32_ms,
                        ]
                        .into_iter()
                        .flatten()
                        .max();
                        if let Some(t) = latest_step_time {
                            state.touch(t);
                        }

                        if state.latest_step.as_ref().map(|l| idx >= l.idx).unwrap_or(true) {
                            state.latest_step = Some(LatestStepInfo {
                                idx,
                                step_type,
                                status: status_code,
                                created_ms: p.t1_created_ms,
                                completed_ms: p.t8_ended_ms,
                                tool_name: None,
                            });
                        }

                        let model_enum = p.effective_model_enum();
                        let model_info = if model_enum != 0 {
                            let local_info = state.local_catalog.resolve(model_enum);
                            if local_info.base_model.starts_with("model-") {
                                self.global_catalog.resolve(model_enum)
                            } else {
                                local_info
                            }
                        } else {
                            self.global_catalog.resolve(0)
                        };
                        if !model_info.full_variant.is_empty() && model_info.full_variant != "unknown" {
                            state.last_model = model_info.full_variant.clone();
                            state.last_effort = model_info.effort.clone();
                        }

                        // 上游 `AntigravityParser.cs:175`: 开放态不发 TurnSample，由 `UpdatePhase()` 负责在途估速
                        if is_open {
                            continue;
                        }

                        let eff_output = if p.usage.output > 0 {
                            p.usage.output
                        } else {
                            p.usage.thinking_output.saturating_add(p.usage.answer_output)
                        };
                        let has_tokens = p.usage.uncached_input > 0
                            || eff_output > 0
                            || p.usage.cache_read > 0
                            || p.usage.thinking_output > 0
                            || p.usage.answer_output > 0;
                        if !has_tokens {
                            continue;
                        }

                        // 上游 `AntigravityParser.cs:187-205`：
                        // `end = FinishedGeneratingMs ?? LastChunkMs ?? CompletedMs ?? LatestTime`
                        let is_failed = TurnStatus::is_agy_failed(status_code);
                        let raw_end = p
                            .t7_completed_ms
                            .or(p.t22_last_chunk_ms)
                            .or(p.t8_ended_ms);
                        let (end_ms, measured_ms) = if let Some(e) = raw_end {
                            let m = if !is_failed {
                                match p.t1_created_ms {
                                    Some(s) if e >= s => ((e - s) as u64).max(1),
                                    _ => 0,
                                }
                            } else {
                                0
                            };
                            (e, m)
                        } else if let Some(lt) = latest_step_time {
                            (lt, 0)
                        } else {
                            continue;
                        };

                        // Fork 去重键（1:1 `AntigravityRecords.cs:109`）：`message_id (f9.f11) ?? response_id (f9.f7) ?? antigravity:{cid}:{idx}`
                        let dedup_id = if !p.usage.message_id.is_empty() {
                            p.usage.message_id.clone()
                        } else if !p.usage.response_id.is_empty() {
                            p.usage.response_id.clone()
                        } else {
                            format!("antigravity:{cid}:{idx}")
                        };
                        let dedup_key = Some(fnv1a_64(&dedup_id));
                        if let Some(dk) = dedup_key {
                            if !self.seen_response_ids.insert(dk) {
                                continue;
                            }
                        }

                        let created_ms = p.t1_created_ms.unwrap_or(end_ms);
                        let sample = TurnSample {
                            source_id: self.id().to_string(),
                            host: "local".to_string(),
                            conversation_id: cid.to_string(),
                            parent_conversation_id: parent_cid.clone(),
                            root_conversation_id: root_cid.clone(),
                            agent_name: agent_name.clone(),
                            agent_role: agent_role.clone(),
                            title: title.clone(),
                            step_idx: idx,
                            response_id: dedup_id,
                            dedup_key,
                            status: TurnStatus::from_agy_status(status_code),
                            model_enum,
                            base_model: model_info.base_model,
                            full_model: model_info.full_variant,
                            effort: model_info.effort,
                            uncached_input_tokens: p.usage.uncached_input,
                            cache_read_tokens: p.usage.cache_read,
                            cache_write_tokens: 0,
                            output_tokens: eff_output,
                            thinking_tokens: p.usage.thinking_output,
                            answer_tokens: p.usage.answer_output,
                            created_ms,
                            stream_start_ms: p.t6_stream_start_ms,
                            completed_ms: Some(end_ms),
                            ttft_ms: p.ttft_ms(),
                            measured_ms,
                            decode_ms: p.decode_ms(),
                            payload_bytes: 0,
                            local_date: format_local_date(end_ms, self.config.tz_offset_secs),
                        };
                        out_turns.push(sample);
                    } else if step_type == STEP_TOOL_CALL {
                        let times = parse_step_times(&meta_bytes);
                        if let (Some(traj_c), Some(step_c)) =
                            (state.traj_meta.created_ms, times.t1_created_ms)
                        {
                            if step_c < traj_c - COPIED_HISTORY_MS {
                                continue;
                            }
                        }
                        if let Some(t) = times.latest_time() {
                            state.touch(t);
                        }
                        let t = parse_tool_step_metadata(&meta_bytes);
                        if state.latest_step.as_ref().map(|l| idx >= l.idx).unwrap_or(true) {
                            state.latest_step = Some(LatestStepInfo {
                                idx,
                                step_type,
                                status: status_code,
                                created_ms: times.t1_created_ms,
                                completed_ms: times.t8_completed_ms,
                                tool_name: if t.tool_name.is_empty() {
                                    None
                                } else {
                                    Some(t.tool_name.clone())
                                },
                            });
                        }

                        let enqueued_ms = t
                            .t1_enqueued_ms
                            .or(t.t6_started_ms)
                            .or(t.t8_ended_ms)
                            .unwrap_or_else(|| fp.latest_mtime_ms());
                        let duration_ms = t.duration_ms();
                        self.pending_tools.push_back(ToolCallSample {
                            source_id: self.id().to_string(),
                            host: "local".to_string(),
                            conversation_id: cid.to_string(),
                            step_idx: idx,
                            call_id: t.call_id,
                            tool_name: t.tool_name,
                            status: status_code,
                            failed: has_err
                                || TurnStatus::is_agy_failed(status_code)
                                || status_code == 4,
                            enqueued_ms,
                            started_ms: t.t6_started_ms,
                            ended_ms: t.t8_ended_ms,
                            duration_ms,
                            local_date: format_local_date(enqueued_ms, self.config.tz_offset_secs),
                        });
                    } else {
                        // 1:1 `AntigravityParser.cs`: 处理 UserInput (14)、Checkpoint (23)、SystemMessage (101) 等所有其他步骤！
                        let times = parse_step_times(&meta_bytes);
                        if let (Some(traj_c), Some(step_c)) =
                            (state.traj_meta.created_ms, times.t1_created_ms)
                        {
                            if step_c < traj_c - COPIED_HISTORY_MS {
                                continue;
                            }
                        }
                        if let Some(t) = times.latest_time() {
                            state.touch(t);
                        }
                        if state.latest_step.as_ref().map(|l| idx >= l.idx).unwrap_or(true) {
                            state.latest_step = Some(LatestStepInfo {
                                idx,
                                step_type,
                                status: status_code,
                                created_ms: times.t1_created_ms,
                                completed_ms: times.t8_completed_ms,
                                tool_name: None,
                            });
                        }
                    }
                }
            }
        }

        state.trim_open_steps();
        state.refresh_phase();
        self.local_dbs.insert(cid.to_string(), state);
    }

    /// 吸收远程后台线程推送的增量样本（同样应用跨 Fork 去重），返回是否包含非心跳更新。
    fn drain_remote(&mut self, out_turns: &mut Vec<TurnSample>) -> bool {
        let Ok(mut inbox) = self.remote_inbox.lock() else {
            return false;
        };
        let mut had_data = inbox.dirty;
        inbox.dirty = false;
        while let Some(turn) = inbox.turns.pop_front() {
            had_data = true;
            if turn.status != TurnStatus::InFlight {
                if let Some(dk) = turn.dedup_key {
                    if !self.seen_response_ids.insert(dk) {
                        continue;
                    }
                }
            }
            out_turns.push(turn);
        }
        while let Some(tool) = inbox.tools.pop_front() {
            had_data = true;
            self.pending_tools.push_back(tool);
        }
        had_data
    }
}

impl AgentSource for AntigravitySource {
    fn id(&self) -> &'static str {
        "antigravity"
    }

    fn display_name(&self) -> &'static str {
        "Antigravity"
    }

    fn color_rgb(&self) -> u32 {
        0x38BDF8
    }

    fn poll_incremental(&mut self) -> Vec<TurnSample> {
        let mut out = Vec::new();
        self.poll_local(&mut out);
        let _ = self.drain_remote(&mut out);
        out
    }

    fn poll_tool_events(&mut self) -> Vec<ToolCallSample> {
        self.pending_tools.drain(..).collect()
    }

    fn active_agents(&self) -> Vec<LiveAgentNode> {
        let mut nodes = Vec::new();
        for (cid, st) in &self.local_dbs {
            let summary = self.summaries_cache.get(cid);
            let display_name = st
                .traj_meta
                .agent_name
                .clone()
                .or_else(|| summary.and_then(|s| s.agent_name.clone()))
                .or_else(|| summary.map(|s| s.title.clone()).filter(|t| !t.is_empty()))
                .unwrap_or_else(|| short_cid(cid));
            let parent_id = st
                .traj_meta
                .parent_conversation_id
                .clone()
                .or_else(|| summary.and_then(|s| s.parent_conversation_id.clone()));

            let generating_count = u32::from(st.phase == AgentPhase::Generating);
            let active_tools = u32::from(st.phase == AgentPhase::Tools);
            let active_tool_names = if st.phase == AgentPhase::Tools {
                st.latest_step
                    .as_ref()
                    .and_then(|l| l.tool_name.clone())
                    .into_iter()
                    .collect()
            } else {
                Vec::new()
            };
            let last_active_ms = st
                .last_line_ms
                .unwrap_or_else(|| st.fingerprint.latest_mtime_ms());

            nodes.push(LiveAgentNode {
                id: cid.clone(),
                parent_id,
                root_id: st.traj_meta.root_conversation_id.clone(),
                source_id: self.id().to_string(),
                host: "local".to_string(),
                display_name,
                role: st.traj_meta.swarm_role.clone(),
                model: st.last_model.clone(),
                effort: st.last_effort.clone(),
                phase: st.phase,
                in_flight_start_ms: st.in_flight_start_ms,
                last_line_ms: st.last_line_ms,
                is_generating: st.phase == AgentPhase::Generating,
                generating_count,
                active_tools,
                active_tool_names,
                live_tok_s: 0.0,
                avg_tok_s: 0.0,
                today_output_tokens: 0,
                today_input_tokens: 0,
                today_cached_tokens: 0,
                today_requests: 0,
                today_tool_calls: 0,
                today_tool_failures: 0,
                score: 0,
                perf_detail: None,
                last_active_ms,
                children: Vec::new(),
            });
        }

        if let Ok(inbox) = self.remote_inbox.lock() {
            for host_map in inbox.live_by_host.values() {
                for node in host_map.values() {
                    nodes.push(node.clone());
                }
            }
        }

        nodes
    }

    fn host_statuses(&self) -> Vec<HostConnectionStatus> {
        let mut out = vec![HostConnectionStatus {
            host: "local".to_string(),
            display_name: "本机".to_string(),
            state: HostConnectionState::Connected,
            last_sync_ms: self.local_last_sync_ms,
        }];
        if let Ok(inbox) = self.remote_inbox.lock() {
            for host in &self.config.remote_hosts {
                if let Some(st) = inbox.statuses.get(host) {
                    out.push(st.clone());
                }
            }
        }
        out
    }
}

fn open_sqlite_readonly(path: &Path) -> rusqlite::Result<Connection> {
    // 1:1 对齐上游 `SqliteReadOnly.cs` / `AntigravityTailer.cs`：
    // 若不存在非空 `-wal` 文件，使用 `immutable=1` 打开，杜绝 SQLite 只读打开时创建/触碰 `-wal`/`-shm` 触发自激 inotify！
    let mut wal_os = path.as_os_str().to_os_string();
    wal_os.push("-wal");
    let has_nonempty_wal = fs::metadata(PathBuf::from(wal_os))
        .map(|m| m.len() > 0)
        .unwrap_or(false);

    let conn = if !has_nonempty_wal {
        let uri = sqlite_file_uri(path, true);
        Connection::open_with_flags(
            uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .or_else(|_| {
            Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
        })?
    } else {
        Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?
    };
    let _ = conn.busy_timeout(Duration::from_millis(1500));
    Ok(conn)
}

fn sqlite_file_uri(path: &Path, immutable: bool) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let mut encoded = String::with_capacity(raw.len() + 36);
    encoded.push_str("file:");
    // Windows 盘符路径 `C:/...` 在 SQLite URI 规范下需加前导 `/` (`file:/C:/...`)
    if raw.len() >= 2 && raw.as_bytes()[0].is_ascii_alphabetic() && raw.as_bytes()[1] == b':' {
        encoded.push('/');
    }
    for ch in raw.chars() {
        match ch {
            '?' => encoded.push_str("%3F"),
            '#' => encoded.push_str("%23"),
            '%' => encoded.push_str("%25"),
            _ => encoded.push(ch),
        }
    }
    if immutable {
        encoded.push_str("?mode=ro&immutable=1");
    } else {
        encoded.push_str("?mode=ro");
    }
    encoded
}

fn short_cid(cid: &str) -> String {
    if cid.len() > 8 {
        cid[..8].to_string()
    } else {
        cid.to_string()
    }
}

// ---------------------------------------------------------------------------
// 远程 SSH 轻量增量探针（1:1 对齐上游 AntigravityParser.UpdatePhase + 500ms 周期）
// ---------------------------------------------------------------------------

const BACKOFF_SCHEDULE_SECS: [u64; 4] = [5, 10, 20, 40];

/// 供远程 `linux-dev` 运行的只读增量 Python 探针（仅输出元数据与 token 数值 JSON 行，严禁读取正文）。
pub const REMOTE_PROBE_PYTHON: &str = r#"
import json, os, sqlite3, sys, time

TZ_OFFSET = int(sys.argv[1]) if len(sys.argv) > 1 else 28800
LOOKBACK = int(sys.argv[2]) if len(sys.argv) > 2 else 86400
GEMINI_ROOT = os.path.expanduser("~/.gemini")
STORE_NAMES = ("antigravity-cli", "antigravity", "antigravity-ide")
OPEN_SET = (1, 2, 8, 9, 11)
FAIL_SET = (6, 7, 12)

def decode_varint(buf, i):
    v, shift = 0, 0
    n = len(buf)
    while i < n and shift <= 63:
        b = buf[i]; i += 1
        v |= (b & 0x7F) << shift
        if not (b & 0x80):
            return v, i
        shift += 7
    return None, n

def iter_fields(buf):
    i, n = 0, len(buf)
    while i < n:
        tag, i = decode_varint(buf, i)
        if tag is None:
            break
        fn, wt = tag >> 3, tag & 7
        if fn == 0:
            break
        if wt == 0:
            v, i = decode_varint(buf, i)
            if v is None: break
            yield fn, 0, v
        elif wt == 1:
            if i + 8 > n: break
            yield fn, 1, buf[i:i+8]; i += 8
        elif wt == 2:
            ln, i = decode_varint(buf, i)
            if ln is None or i + ln > n: break
            yield fn, 2, buf[i:i+ln]; i += ln
        elif wt == 5:
            if i + 4 > n: break
            yield fn, 5, buf[i:i+4]; i += 4
        else:
            break

def parse_ts_ms(b):
    sec, nanos = None, 0
    for fn, wt, val in iter_fields(b):
        if fn == 1 and wt == 0: sec = val
        elif fn == 2 and wt == 0: nanos = min(val, 999999999)
    if sec is None: return None
    return sec * 1000 + nanos // 1000000

def parse_traj_blob(b):
    out = {}
    for fn, wt, val in iter_fields(b):
        if wt != 2: continue
        if fn == 2: out["created"] = parse_ts_ms(val)
        elif fn == 3: out["uuid"] = val.decode("utf-8", "ignore")
        elif fn == 5: out["parent"] = val.decode("utf-8", "ignore")
        elif fn == 6: out["root"] = val.decode("utf-8", "ignore")
        elif fn == 4:
            for sfn, swt, sval in iter_fields(val):
                if sfn == 1 and swt == 2:
                    out["agent"] = sval.decode("utf-8", "ignore")
        elif fn == 8:
            for sfn, swt, sval in iter_fields(val):
                if sfn == 1 and swt == 2:
                    out["role"] = sval.decode("utf-8", "ignore")
    return out

def extract_effort(base, full):
    if base and full.startswith(base + "-"):
        suf = full[len(base) + 1:].strip().lower()
        if suf: return suf
    low = full.lower()
    for k in ("xhigh", "high", "medium", "low", "minimal", "max"):
        if low.endswith("-" + k) and len(low) > len(k) + 1:
            return k
    return None

def parse_gen_meta(b, catalog):
    for fn, wt, val in iter_fields(b):
        if wt != 2: continue
        if fn == 1:
            code, base = None, None
            for sfn, swt, sval in iter_fields(val):
                if sfn == 3 and swt == 0: code = sval
                elif sfn == 19 and swt == 2: base = sval.decode("utf-8", "ignore")
            if code and base:
                e = catalog.setdefault(code, {"base": base, "full": base, "effort": None})
                e["base"] = base
                if not e["effort"]: e["effort"] = extract_effort(e["base"], e["full"])
        elif fn == 3:
            code, full = None, None
            for sfn, swt, sval in iter_fields(val):
                if sfn == 1 and swt == 0: code = sval
                elif sfn == 28 and swt == 2: full = sval.decode("utf-8", "ignore")
            if code and full:
                e = catalog.setdefault(code, {"base": full, "full": full, "effort": None})
                e["full"] = full
                e["effort"] = extract_effort(e["base"], full)

def parse_exec_meta(b):
    term, last_idx, model, think_lv = 0, 0, None, None
    for fn, wt, val in iter_fields(b):
        if fn == 1 and wt == 0: term = val
        elif fn == 3 and wt == 0: last_idx = val
        elif fn == 10 and wt == 2:
            for cfn, cwt, cval in iter_fields(val):
                if cfn == 1 and cwt == 2:
                    for pfn, pwt, pval in iter_fields(cval):
                        if pfn == 28 and pwt == 2:
                            s = pval.decode("utf-8", "ignore")
                            if s: model = s
                        elif pfn == 56 and pwt == 2:
                            for kfn, kwt, kval in iter_fields(pval):
                                if kfn == 19 and kwt == 0:
                                    think_lv = {1: "low", 2: "medium", 3: "high"}.get(kval)
    return term, last_idx, model, think_lv

def parse_step_times(b):
    t1 = t6 = t7 = t8 = t22 = t32 = None
    for fn, wt, val in iter_fields(b):
        if wt != 2: continue
        if fn == 1: t1 = parse_ts_ms(val)
        elif fn == 6: t6 = parse_ts_ms(val)
        elif fn == 7: t7 = parse_ts_ms(val)
        elif fn == 8: t8 = parse_ts_ms(val)
        elif fn == 22: t22 = parse_ts_ms(val)
        elif fn == 32: t32 = parse_ts_ms(val)
    times = [x for x in (t1, t6, t7, t8, t22, t32) if x is not None]
    return t1, t6, t7, t8, t22, t32, (max(times) if times else None)

def parse_planner(b):
    r = {"t1": None, "t6": None, "t7": None, "t8": None, "t22": None, "t32": None,
         "m": 0, "u_m": 0, "in": 0, "out": 0, "cache": 0, "rid": "", "mid": "", "think": 0, "ans": 0}
    for fn, wt, val in iter_fields(b):
        if fn == 1 and wt == 2: r["t1"] = parse_ts_ms(val)
        elif fn == 6 and wt == 2: r["t6"] = parse_ts_ms(val)
        elif fn == 7 and wt == 2: r["t7"] = parse_ts_ms(val)
        elif fn == 8 and wt == 2: r["t8"] = parse_ts_ms(val)
        elif fn == 22 and wt == 2: r["t22"] = parse_ts_ms(val)
        elif fn == 32 and wt == 2: r["t32"] = parse_ts_ms(val)
        elif fn == 11 and wt == 0: r["m"] = val
        elif fn == 9 and wt == 2:
            for sfn, swt, sval in iter_fields(val):
                if sfn == 1 and swt == 0: r["u_m"] = sval
                elif sfn == 2 and swt == 0: r["in"] = sval
                elif sfn == 3 and swt == 0: r["out"] = sval
                elif sfn == 5 and swt == 0: r["cache"] = sval
                elif sfn == 7 and swt == 2: r["rid"] = sval.decode("utf-8", "ignore")
                elif sfn == 9 and swt == 0: r["think"] = sval
                elif sfn == 10 and swt == 0: r["ans"] = sval
                elif sfn == 11 and swt == 2: r["mid"] = sval.decode("utf-8", "ignore")
    return r

def parse_tool(b):
    r = {"t1": None, "t6": None, "t8": None, "cid": "", "name": ""}
    for fn, wt, val in iter_fields(b):
        if fn == 1 and wt == 2: r["t1"] = parse_ts_ms(val)
        elif fn == 6 and wt == 2: r["t6"] = parse_ts_ms(val)
        elif fn == 8 and wt == 2: r["t8"] = parse_ts_ms(val)
        elif fn == 4 and wt == 2:
            for sfn, swt, sval in iter_fields(val):
                if sfn == 1 and swt == 2: r["cid"] = sval.decode("utf-8", "ignore")
                elif sfn == 2 and swt == 2: r["name"] = sval.decode("utf-8", "ignore")
    return r

def compute_phase(latest, max_term_idx):
    if latest is None:
        return "idle", None
    idx, stype, scode, c_ms, comp_ms, _tname = latest
    if max_term_idx is not None and max_term_idx >= idx:
        return "idle", None
    is_open = scode in OPEN_SET
    if stype == 15:
        return ("generating", c_ms) if is_open else ("idle", None)
    if stype == 14:
        return ("idle", None) if scode in FAIL_SET else ("generating", c_ms)
    if is_open:
        return "tools", None
    if scode == 3:
        return "generating", (comp_ms if comp_ms is not None else c_ms)
    return "idle", None

def fp_of(path):
    st = os.stat(path)
    ws, wm_ns = 0, 0
    try:
        wst = os.stat(path + "-wal")
        ws, wm_ns = wst.st_size, wst.st_mtime_ns
    except OSError:
        pass
    return (st.st_size, st.st_mtime_ns, ws, wm_ns)

def day_start_sec(now_s):
    local = int(now_s) + TZ_OFFSET
    return (local // 86400) * 86400 - TZ_OFFSET

def open_ro(path):
    con = sqlite3.connect(f"file:{path}?mode=ro", uri=True, timeout=1.5)
    con.execute("PRAGMA busy_timeout=1500")
    return con

states = {}
tracked_paths = {}
global_cat = {}
seen_rids = set()
seen_tools = set()
summ_fps = {}
summaries = {}
last_live_sig = None
last_emit_s = 0.0
last_disc_s = 0.0

def refresh_summaries(root):
    sdb = os.path.join(root, "conversation_summaries.db")
    try:
        fp = fp_of(sdb)
    except OSError:
        return
    if summ_fps.get(sdb) == fp:
        return
    try:
        con = open_ro(sdb)
        for cid, title, agent, parent in con.execute(
            "SELECT conversation_id, title, agent_name, parent_conversation_id "
            "FROM conversation_summaries WHERE title != '' OR agent_name != ''"
        ):
            summaries[cid] = (title or "", agent or "", parent or "")
        con.close()
        summ_fps[sdb] = fp
    except Exception:
        pass

while True:
    now_s = time.time()
    today_start_ms = day_start_sec(now_s) * 1000
    cutoff_ms = (day_start_sec(now_s) - LOOKBACK) * 1000
    emit_turn_cutoff_ms = today_start_ms - 300000
    now_ms_int = int(now_s * 1000)
    turns, tools = [], []
    any_scanned = False
    do_disc = (last_disc_s == 0.0 or (now_s - last_disc_s) >= 5.0)
    candidates = []
    if do_disc:
        last_disc_s = now_s
        for sname in STORE_NAMES:
            root = os.path.join(GEMINI_ROOT, sname)
            conv_dir = os.path.join(root, "conversations")
            if not os.path.isdir(conv_dir):
                continue
            refresh_summaries(root)
            try:
                it = os.scandir(conv_dir)
            except OSError:
                continue
            for entry in it:
                name = entry.name
                if not name.endswith(".db"):
                    continue
                cid = name[:-3]
                path = entry.path
                tracked_paths[cid] = path
                candidates.append((cid, path))
    else:
        for cid, st in states.items():
            last_t = st["last_line_ms"] if st["last_line_ms"] is not None else (max(st["fp"][1], st["fp"][3]) // 1000000)
            if st["phase"] != "idle" or st["open_steps"] or (now_ms_int - last_t) <= 600000:
                path = tracked_paths.get(cid)
                if path:
                    candidates.append((cid, path))
    for cid, path in candidates:
        try:
            fp = fp_of(path)
        except OSError:
            continue
        latest_ms = max(fp[1], fp[3]) // 1000000
        st = states.get(cid)
        if st is None and latest_ms < cutoff_ms:
            continue
        if st is not None:
            # Linux ext4/overlayfs 下 WAL 写入必更新 mtime_ns/size：指纹未变直接跳过，绝不无条件重开 SQLite！
            if st["fp"] == fp:
                continue
            st["fp"] = fp
        else:
            st = {
                "fp": fp, "last_idx": -1, "last_gidx": -1, "last_eidx": -1,
                "open_steps": set(), "max_term_idx": None, "latest": None,
                "last_line_ms": None, "phase": "idle", "inf_start": None,
                "traj": None, "cat": {}, "last_model": "", "last_effort": None,
            }
            states[cid] = st
        any_scanned = True
        try:
            con = open_ro(path)
            if st["traj"] is None:
                try:
                    row = con.execute("SELECT CASE WHEN length(data) <= 1048576 THEN data END FROM trajectory_metadata_blob ORDER BY rowid LIMIT 1").fetchone()
                    st["traj"] = parse_traj_blob(row[0]) if row and row[0] else {}
                    tc = st["traj"].get("created")
                    if tc is not None:
                        st["last_line_ms"] = tc if st["last_line_ms"] is None else max(st["last_line_ms"], tc)
                except Exception:
                    st["traj"] = {}
            try:
                for gidx, gdata in con.execute(
                    "SELECT idx, CASE WHEN length(data) <= 1048576 THEN data END FROM gen_metadata WHERE idx > ? ORDER BY idx, rowid", (st["last_gidx"],)
                ):
                    if gdata:
                        parse_gen_meta(gdata, st["cat"])
                        parse_gen_meta(gdata, global_cat)
                    if gidx > st["last_gidx"]:
                        st["last_gidx"] = gidx
            except Exception:
                pass
            try:
                for eidx, edata in con.execute(
                    "SELECT idx, CASE WHEN length(data) <= 1048576 THEN data END FROM executor_metadata WHERE idx > ? ORDER BY idx, rowid", (st["last_eidx"],)
                ):
                    if eidx > st["last_eidx"]:
                        st["last_eidx"] = eidx
                    if edata:
                        term, lidx, emodel, ethink = parse_exec_meta(edata)
                        if term != 0:
                            st["max_term_idx"] = lidx if st["max_term_idx"] is None else max(st["max_term_idx"], lidx)
                        if not st["last_model"] and emodel:
                            st["last_model"] = emodel
                            st["last_effort"] = extract_effort("", emodel) or ethink
            except Exception:
                pass
            rescan = sorted(st["open_steps"])
            if len(rescan) > 256:
                rescan = rescan[-256:]
            if rescan:
                in_s = ",".join(str(x) for x in rescan)
                q = (f"SELECT idx, step_type, status, CASE WHEN length(metadata) <= 1048576 THEN metadata END, (error_details IS NOT NULL) "
                     f"FROM steps WHERE idx > ?1 "
                     f"UNION ALL "
                     f"SELECT idx, step_type, status, CASE WHEN length(metadata) <= 1048576 THEN metadata END, (error_details IS NOT NULL) "
                     f"FROM steps WHERE idx IN ({in_s}) AND idx <= ?1 ORDER BY idx")
            else:
                q = ("SELECT idx, step_type, status, CASE WHEN length(metadata) <= 1048576 THEN metadata END, (error_details IS NOT NULL) "
                     "FROM steps WHERE idx > ?1 ORDER BY idx")
            traj = st["traj"] or {}
            traj_c = traj.get("created")
            sm = summaries.get(cid, ("", "", ""))
            parent = traj.get("parent") or sm[2] or None
            root_id = traj.get("root") or None
            agent = traj.get("agent") or sm[1] or None
            role = traj.get("role") or None
            title = sm[0] or None
            try:
                cur = con.execute(q, (st["last_idx"],))
            except Exception:
                q_fb = q.replace(", (error_details IS NOT NULL)", ", 0")
                cur = con.execute(q_fb, (st["last_idx"],))
            for idx, stype, scode, meta, has_err in cur:
                if idx > st["last_idx"]:
                    st["last_idx"] = idx
                is_open = scode in OPEN_SET
                if is_open:
                    st["open_steps"].add(idx)
                else:
                    st["open_steps"].discard(idx)
                if not meta:
                    continue
                if stype == 15:
                    p = parse_planner(meta)
                    if max(p["in"], p["out"], p["cache"], p["think"], p["ans"]) > 10000000:
                        continue
                    if traj_c is not None and p["t1"] is not None and p["t1"] < traj_c - 2000:
                        continue
                    times = [x for x in (p["t1"], p["t6"], p["t7"], p["t8"], p["t22"], p["t32"]) if x is not None]
                    latest_t = max(times) if times else None
                    if latest_t is not None:
                        st["last_line_ms"] = latest_t if st["last_line_ms"] is None else max(st["last_line_ms"], latest_t)
                    if st["latest"] is None or idx >= st["latest"][0]:
                        st["latest"] = (idx, stype, scode, p["t1"], p["t8"], None)
                    me = p["m"] or p["u_m"]
                    minfo = st["cat"].get(me) or global_cat.get(me) or {}
                    base = minfo.get("base", "")
                    full = minfo.get("full", "")
                    effort = minfo.get("effort")
                    if full:
                        st["last_model"] = full
                        st["last_effort"] = effort
                    if is_open:
                        continue
                    eff_out = p["out"] if p["out"] > 0 else (p["think"] + p["ans"])
                    has_tok = (p["in"] > 0 or eff_out > 0 or p["cache"] > 0 or p["think"] > 0 or p["ans"] > 0)
                    if not has_tok:
                        continue
                    is_failed = scode in FAIL_SET
                    raw_end = p["t7"] or p["t22"] or p["t8"]
                    if raw_end is not None:
                        end_ms = raw_end
                        meas = max(1, raw_end - p["t1"]) if (not is_failed and p["t1"] is not None and raw_end >= p["t1"]) else 0
                    elif latest_t is not None:
                        end_ms = latest_t
                        meas = 0
                    else:
                        continue
                    if end_ms < emit_turn_cutoff_ms:
                        continue
                    dk = p["mid"] or p["rid"] or f"antigravity:{cid}:{idx}"
                    if dk in seen_rids:
                        continue
                    seen_rids.add(dk)
                    c_ms = p["t1"] if p["t1"] is not None else end_ms
                    turns.append({
                        "cid": cid, "parent": parent, "root": root_id,
                        "agent": agent, "role": role, "title": title,
                        "idx": idx, "st": scode, "rid": dk,
                        "me": me, "base": base, "full": full, "eff": effort,
                        "in": p["in"], "cache": p["cache"], "out": eff_out,
                        "think": p["think"], "ans": p["ans"],
                        "t1": c_ms, "t6": p["t6"], "t7": end_ms, "meas": meas,
                    })
                elif stype == 132:
                    t1, t6, t7, t8, t22, t32, latest_t = parse_step_times(meta)
                    if traj_c is not None and t1 is not None and t1 < traj_c - 2000:
                        continue
                    if latest_t is not None:
                        st["last_line_ms"] = latest_t if st["last_line_ms"] is None else max(st["last_line_ms"], latest_t)
                    t = parse_tool(meta)
                    if st["latest"] is None or idx >= st["latest"][0]:
                        st["latest"] = (idx, stype, scode, t1, t8, t["name"] or None)
                    e_ms = t["t1"] or t["t6"] or t["t8"] or latest_ms
                    if scode in OPEN_SET or e_ms < today_start_ms:
                        continue
                    tkey = (cid, idx)
                    if tkey in seen_tools:
                        continue
                    seen_tools.add(tkey)
                    tools.append({
                        "cid": cid, "idx": idx, "call": t["cid"], "name": t["name"],
                        "st": scode, "err": bool(has_err or scode in FAIL_SET or scode == 4),
                        "t1": e_ms, "t6": t["t6"], "t8": t["t8"],
                    })
                else:
                    t1, t6, t7, t8, t22, t32, latest_t = parse_step_times(meta)
                    if traj_c is not None and t1 is not None and t1 < traj_c - 2000:
                        continue
                    if latest_t is not None:
                        st["last_line_ms"] = latest_t if st["last_line_ms"] is None else max(st["last_line_ms"], latest_t)
                    if st["latest"] is None or idx >= st["latest"][0]:
                        st["latest"] = (idx, stype, scode, t1, t8, None)
            if len(st["open_steps"]) > 256:
                st["open_steps"] = set(sorted(st["open_steps"])[-256:])
            st["phase"], st["inf_start"] = compute_phase(st["latest"], st["max_term_idx"])
            con.close()
        except Exception:
            continue
    live = None
    live_changed = False
    if last_emit_s == 0.0 or any_scanned or turns or tools:
        live = []
        sig = []
        for cid, st in states.items():
            last_line = st["last_line_ms"]
            last_ms = last_line if last_line is not None else (max(st["fp"][1], st["fp"][3]) // 1000000)
            if st["phase"] == "idle" and last_ms < today_start_ms:
                continue
            traj = st["traj"] or {}
            sm = summaries.get(cid, ("", "", ""))
            tnames = [st["latest"][5]] if (st["phase"] == "tools" and st["latest"] and st["latest"][5]) else []
            name = traj.get("agent") or sm[1] or sm[0] or cid[:8]
            live.append({
                "cid": cid,
                "parent": traj.get("parent") or sm[2] or None,
                "root": traj.get("root") or None,
                "name": name,
                "role": traj.get("role") or None,
                "model": st["last_model"],
                "eff": st["last_effort"],
                "phase": st["phase"],
                "inf_start": st["inf_start"],
                "last_line_ms": last_line,
                "gen": 1 if st["phase"] == "generating" else 0,
                "tools": 1 if st["phase"] == "tools" else 0,
                "tnames": tnames,
                "last_ms": last_ms,
            })
            sig.append((cid, st["phase"], st["inf_start"], last_line, st["last_model"], st["last_effort"], tuple(tnames), name))
        sig.sort()
        if sig != last_live_sig:
            live_changed = True
            last_live_sig = sig
    emit_data = (last_emit_s == 0.0 or bool(turns) or bool(tools) or live_changed)
    emit_hb = (not emit_data and (now_s - last_emit_s) >= 15.0)
    if emit_data:
        payload = {"ok": True, "ts": int(time.time() * 1000), "turns": turns, "tools": tools, "live": live or []}
        try:
            sys.stdout.write(json.dumps(payload, separators=(",", ":"), ensure_ascii=False) + "\n")
            sys.stdout.flush()
            last_emit_s = time.time()
        except BrokenPipeError:
            break
    elif emit_hb:
        payload = {"ok": True, "ts": int(time.time() * 1000), "hb": True}
        try:
            sys.stdout.write(json.dumps(payload, separators=(",", ":")) + "\n")
            sys.stdout.flush()
            last_emit_s = time.time()
        except BrokenPipeError:
            break
    time.sleep(0.25)
"#;

#[derive(Debug, Deserialize)]
struct RemoteTick {
    ts: i64,
    #[serde(default)]
    hb: bool,
    #[serde(default)]
    turns: Vec<RemoteTurnDto>,
    #[serde(default)]
    tools: Vec<RemoteToolDto>,
    /// 全量节点快照（仅首帧或 Python 兜底探针发送）
    #[serde(default)]
    live: Option<Vec<RemoteLiveDto>>,
    /// 增量变更节点（`#149` Rust `agent-speed-probe` 仅发送有字段变化的 1~2 个节点）
    #[serde(default)]
    live_delta: Vec<RemoteLiveDto>,
    /// 已下线/跨日移除的节点 `cid`
    #[serde(default)]
    live_removed: Vec<String>,
    /// 远程探针通过现有 SSH 管道顺带推送的官方 `agy usage --json` 额度快照
    #[serde(default)]
    quota: Option<crate::quota::QuotaSnapshot>,
}

#[derive(Debug, Deserialize)]
struct RemoteTurnDto {
    cid: String,
    parent: Option<String>,
    root: Option<String>,
    agent: Option<String>,
    role: Option<String>,
    title: Option<String>,
    idx: i64,
    st: u32,
    #[serde(default)]
    rid: String,
    #[serde(default)]
    me: u32,
    #[serde(default)]
    base: String,
    #[serde(default)]
    full: String,
    eff: Option<String>,
    #[serde(rename = "in", default)]
    uncached_in: u64,
    #[serde(default)]
    cache: u64,
    #[serde(default)]
    out: u64,
    #[serde(default)]
    think: u64,
    #[serde(default)]
    ans: u64,
    t1: i64,
    t6: Option<i64>,
    t7: Option<i64>,
    #[serde(default)]
    meas: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct RemoteToolDto {
    cid: String,
    idx: i64,
    #[serde(default)]
    call: String,
    #[serde(default)]
    name: String,
    st: u32,
    #[serde(default)]
    err: bool,
    t1: i64,
    t6: Option<i64>,
    t8: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct RemoteLiveDto {
    cid: String,
    parent: Option<String>,
    root: Option<String>,
    name: String,
    role: Option<String>,
    #[serde(default)]
    model: String,
    eff: Option<String>,
    #[serde(default)]
    phase: String,
    #[serde(default)]
    inf_start: Option<i64>,
    #[serde(default)]
    last_line_ms: Option<i64>,
    #[serde(default)]
    gen: u32,
    #[serde(default)]
    tools: u32,
    #[serde(default)]
    tnames: Vec<String>,
    #[serde(default)]
    last_ms: i64,
}

fn remote_probe_thread_loop(
    host: String,
    tz_offset_secs: i32,
    lookback_secs: i64,
    stop: Arc<AtomicBool>,
    active_stdin: Arc<Mutex<Option<ChildStdin>>>,
    inbox: Arc<Mutex<RemoteSharedInbox>>,
) {
    let mut backoff_idx: usize = 0;
    let fallback_catalog = ModelCatalog::new();

    while !stop.load(Ordering::SeqCst) {
        let mut cmd = build_ssh_command(&host, tz_offset_secs, lookback_secs);
        match cmd.spawn() {
            Ok(mut child) => {
                // 双模零孤儿握手：
                // - 若远端存在 `~/.local/bin/agent-speed-probe`，保持 `stdin` 打开供其 `poll(STDIN_FILENO)` 监听秒退；
                // - 若远端无该二进制并输出 `__NEED_PY__`，立刻写入 `REMOTE_PROBE_PYTHON` 并关闭 `stdin` 无感降级回 Python！
                if let Ok(mut slot) = active_stdin.lock() {
                    *slot = child.stdin.take();
                }

                let mut received_any = false;
                if let Some(stdout) = child.stdout.take() {
                    let reader = BufReader::new(stdout);
                    for line_res in reader.lines() {
                        if stop.load(Ordering::SeqCst) {
                            break;
                        }
                        let Ok(line) = line_res else {
                            break;
                        };
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if trimmed == "__NEED_PY__" {
                            if let Ok(mut slot) = active_stdin.lock() {
                                if let Some(mut stdin) = slot.take() {
                                    let _ = stdin.write_all(REMOTE_PROBE_PYTHON.as_bytes());
                                    let _ = stdin.flush();
                                    // drop(stdin) 发送 EOF 让远端 `python3 -` 开始执行
                                }
                            }
                            continue;
                        }
                        if let Ok(tick) = serde_json::from_str::<RemoteTick>(trimmed) {
                            received_any = true;
                            backoff_idx = 0;
                            apply_remote_tick(&host, tz_offset_secs, &fallback_catalog, tick, &inbox);
                        }
                    }
                }

                // 主动关闭 stdin（触发远端 `agent-speed-probe` `<1ms` 自退），再回收 ssh 子进程
                if let Ok(mut slot) = active_stdin.lock() {
                    let _ = slot.take();
                }
                let _ = child.kill();
                let _ = child.wait();

                if stop.load(Ordering::SeqCst) {
                    break;
                }

                let wait_secs = BACKOFF_SCHEDULE_SECS[backoff_idx.min(BACKOFF_SCHEDULE_SECS.len() - 1)];
                backoff_idx = (backoff_idx + 1).min(BACKOFF_SCHEDULE_SECS.len() - 1);
                let msg = if received_any {
                    "SSH 连接中断，等待重连".to_string()
                } else {
                    "SSH 探针未返回数据，等待重试".to_string()
                };
                set_remote_status(
                    &host,
                    HostConnectionState::Reconnecting {
                        backoff_secs: wait_secs,
                        last_error: msg,
                    },
                    &inbox,
                );
                sleep_interruptible(wait_secs, &stop);
            }
            Err(e) => {
                let wait_secs = BACKOFF_SCHEDULE_SECS[backoff_idx.min(BACKOFF_SCHEDULE_SECS.len() - 1)];
                backoff_idx = (backoff_idx + 1).min(BACKOFF_SCHEDULE_SECS.len() - 1);
                set_remote_status(
                    &host,
                    HostConnectionState::Reconnecting {
                        backoff_secs: wait_secs,
                        last_error: format!("启动 ssh 失败: {e}"),
                    },
                    &inbox,
                );
                sleep_interruptible(wait_secs, &stop);
            }
        }
    }
}

/// 构造远程 SSH 双模启动命令：优先 `exec ~/.local/bin/agent-speed-probe`，缺失时输出 `__NEED_PY__` 并无感降级 `python3 -`。
pub(crate) fn build_remote_probe_shell_cmd(tz_offset_secs: i32, lookback_secs: i64) -> String {
    format!(
        "if [ -x $HOME/.local/bin/agent-speed-probe ]; then exec $HOME/.local/bin/agent-speed-probe {tz_offset_secs} {lookback_secs}; else echo __NEED_PY__; exec python3 - {tz_offset_secs} {lookback_secs}; fi"
    )
}

fn build_ssh_command(host: &str, tz_offset_secs: i32, lookback_secs: i64) -> Command {
    #[cfg(windows)]
    let program = "ssh.exe";
    #[cfg(not(windows))]
    let program = "ssh";

    let remote_cmd = build_remote_probe_shell_cmd(tz_offset_secs, lookback_secs);
    let mut cmd = Command::new(program);
    cmd.args([
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=4",
        "-o",
        "Compression=yes",
        "-o",
        "ServerAliveInterval=15",
        "-o",
        "ServerAliveCountMax=2",
        host,
        &remote_cmd,
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    cmd
}

/// 1:1 对齐 `RemoteClock.cs`：将远程时间戳按 `t - δ` 换算为本机时间。
fn shift_remote_ms(ms: i64, delta: i64) -> i64 {
    ms.saturating_sub(delta)
}

fn shift_remote_opt(ms: Option<i64>, delta: i64) -> Option<i64> {
    ms.map(|v| shift_remote_ms(v, delta))
}

fn parse_phase_str(s: &str, gen: u32, tools: u32) -> AgentPhase {
    match s {
        "generating" => AgentPhase::Generating,
        "tools" => AgentPhase::Tools,
        "idle" => AgentPhase::Idle,
        _ if gen > 0 => AgentPhase::Generating,
        _ if tools > 0 => AgentPhase::Tools,
        _ => AgentPhase::Idle,
    }
}

fn convert_remote_live_dto(item: RemoteLiveDto, host: &str, delta: i64) -> LiveAgentNode {
    let phase = parse_phase_str(&item.phase, item.gen, item.tools);
    let inf_start = shift_remote_opt(item.inf_start, delta);
    let last_line = shift_remote_opt(item.last_line_ms, delta);
    let last_active = last_line.unwrap_or_else(|| shift_remote_ms(item.last_ms, delta));
    LiveAgentNode {
        id: item.cid,
        parent_id: item.parent,
        root_id: item.root,
        source_id: "antigravity".to_string(),
        host: host.to_string(),
        display_name: item.name,
        role: item.role,
        model: item.model,
        effort: item.eff,
        phase,
        in_flight_start_ms: inf_start,
        last_line_ms: last_line,
        is_generating: phase == AgentPhase::Generating,
        generating_count: u32::from(phase == AgentPhase::Generating),
        active_tools: u32::from(phase == AgentPhase::Tools),
        active_tool_names: item.tnames,
        live_tok_s: 0.0,
        avg_tok_s: 0.0,
        today_output_tokens: 0,
        today_input_tokens: 0,
        today_cached_tokens: 0,
        today_requests: 0,
        today_tool_calls: 0,
        today_tool_failures: 0,
        score: 0,
        perf_detail: None,
        last_active_ms: last_active,
        children: Vec::new(),
    }
}

fn apply_remote_tick(
    host: &str,
    tz_offset_secs: i32,
    fallback_catalog: &ModelCatalog,
    tick: RemoteTick,
    inbox: &Arc<Mutex<RemoteSharedInbox>>,
) {
    let local_recv_ms = now_epoch_ms();
    let Ok(mut guard) = inbox.lock() else {
        return;
    };

    // 对齐 `RemoteClock.cs`：取最近 8 帧中最大 `remote_ts - local_recv_ms`（对应最小网络单向延迟）作为 `δ = remote - local`。
    let samples = guard.clock_samples.entry(host.to_string()).or_default();
    samples.push_back(tick.ts.saturating_sub(local_recv_ms));
    while samples.len() > 8 {
        samples.pop_front();
    }
    let raw_delta = samples.iter().copied().max().unwrap_or(0);
    // 偏差 ≥ 250ms 时进行校正，避免 NTP 已同步主机引入微小抖动
    let delta = if raw_delta.abs() >= 250 { raw_delta } else { 0 };

    if let Some(mut q) = tick.quota {
        q.host = host.to_string();
        q.fetched_at_ms = local_recv_ms;
        guard.latest_quota = Some(q);
        guard.dirty = true;
    }

    for t in tick.turns {
        let dedup_key = if !t.rid.is_empty() {
            Some(fnv1a_64(&t.rid))
        } else {
            None
        };
        let (base_model, full_model, effort) = if !t.base.is_empty() || !t.full.is_empty() {
            let b = if t.base.is_empty() {
                t.full.clone()
            } else {
                t.base
            };
            let f = if t.full.is_empty() { b.clone() } else { t.full };
            (b, f, t.eff)
        } else {
            let info = fallback_catalog.resolve(t.me);
            (info.base_model, info.full_variant, t.eff.or(info.effort))
        };

        let turn_status = TurnStatus::from_agy_status(t.st);
        let t1_local = shift_remote_ms(t.t1, delta);
        let t6_local = shift_remote_opt(t.t6, delta);
        let t7_local = shift_remote_opt(t.t7, delta);
        let measured_ms = match t.meas {
            Some(m) => m,
            None if turn_status.is_failed() || turn_status == TurnStatus::InFlight => 0,
            None => match t7_local {
                Some(t7) if t7 >= t1_local => ((t7 - t1_local) as u64).max(1),
                _ => 0,
            },
        };
        let ttft_ms = match t6_local {
            Some(t6) if t6 >= t1_local => Some((t6 - t1_local) as u64),
            _ => None,
        };
        let decode_ms = match (t6_local, t7_local) {
            (Some(t6), Some(t7)) if t7 >= t6 => Some((t7 - t6) as u64),
            _ => None,
        };
        let date_anchor_ms = t7_local.unwrap_or(t1_local);

        guard.turns.push_back(TurnSample {
            source_id: "antigravity".to_string(),
            host: host.to_string(),
            conversation_id: t.cid,
            parent_conversation_id: t.parent,
            root_conversation_id: t.root,
            agent_name: t.agent,
            agent_role: t.role,
            title: t.title,
            step_idx: t.idx,
            response_id: t.rid,
            dedup_key,
            status: turn_status,
            model_enum: t.me,
            base_model,
            full_model,
            effort,
            uncached_input_tokens: t.uncached_in,
            cache_read_tokens: t.cache,
            cache_write_tokens: 0,
            output_tokens: t.out,
            thinking_tokens: t.think,
            answer_tokens: t.ans,
            created_ms: t1_local,
            stream_start_ms: t6_local,
            completed_ms: t7_local,
            ttft_ms,
            measured_ms,
            decode_ms,
            payload_bytes: 0,
            local_date: format_local_date(date_anchor_ms, tz_offset_secs),
        });
    }

    for tool in tick.tools {
        let t1_local = shift_remote_ms(tool.t1, delta);
        let t6_local = shift_remote_opt(tool.t6, delta);
        let t8_local = shift_remote_opt(tool.t8, delta);
        let duration_ms = match (t6_local, t8_local) {
            (Some(t6), Some(t8)) if t8 >= t6 => Some((t8 - t6) as u64),
            _ => None,
        };
        guard.tools.push_back(ToolCallSample {
            source_id: "antigravity".to_string(),
            host: host.to_string(),
            conversation_id: tool.cid,
            step_idx: tool.idx,
            call_id: tool.call,
            tool_name: tool.name,
            status: tool.st,
            failed: tool.err,
            enqueued_ms: t1_local,
            started_ms: t6_local,
            ended_ms: t8_local,
            duration_ms,
            local_date: format_local_date(t1_local, tz_offset_secs),
        });
    }

    if let Some(full_live) = tick.live {
        if !tick.hb || !full_live.is_empty() {
            let mut host_live = HashMap::with_capacity(full_live.len());
            for item in full_live {
                let node = convert_remote_live_dto(item, host, delta);
                host_live.insert(node.id.clone(), node);
            }
            guard.live_by_host.insert(host.to_string(), host_live);
            guard.dirty = true;
        }
    } else if !tick.live_delta.is_empty() || !tick.live_removed.is_empty() {
        let host_map = guard.live_by_host.entry(host.to_string()).or_default();
        for cid in tick.live_removed {
            host_map.remove(&cid);
        }
        for item in tick.live_delta {
            let node = convert_remote_live_dto(item, host, delta);
            host_map.insert(node.id.clone(), node);
        }
        guard.dirty = true;
    }
    let was_connected = guard
        .statuses
        .get(host)
        .map(|s| matches!(s.state, HostConnectionState::Connected))
        .unwrap_or(false);
    if !was_connected {
        guard.dirty = true;
    }
    guard.statuses.insert(
        host.to_string(),
        HostConnectionStatus {
            host: host.to_string(),
            display_name: host_display_name(host),
            state: HostConnectionState::Connected,
            last_sync_ms: Some(local_recv_ms),
        },
    );
}

fn set_remote_status(
    host: &str,
    state: HostConnectionState,
    inbox: &Arc<Mutex<RemoteSharedInbox>>,
) {
    if let Ok(mut guard) = inbox.lock() {
        let prev_sync = guard.statuses.get(host).and_then(|s| s.last_sync_ms);
        // 对齐上游 `SpeedEngine.SetIdle(host)`：远端断线后将远端节点置为 Idle 避免估速悬挂
        if let Some(host_map) = guard.live_by_host.get_mut(host) {
            for node in host_map.values_mut() {
                node.phase = AgentPhase::Idle;
                node.in_flight_start_ms = None;
                node.is_generating = false;
                node.generating_count = 0;
                node.active_tools = 0;
            }
        }
        guard.statuses.insert(
            host.to_string(),
            HostConnectionStatus {
                host: host.to_string(),
                display_name: host_display_name(host),
                state,
                last_sync_ms: prev_sync,
            },
        );
        guard.dirty = true;
    }
}

fn sleep_interruptible(secs: u64, stop: &AtomicBool) {
    let steps = secs.saturating_mul(5);
    for _ in 0..steps {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        thread::sleep(Duration::from_millis(200));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
        loop {
            let mut b = (v & 0x7F) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        }
    }

    fn push_varint(field: u32, v: u64, out: &mut Vec<u8>) {
        encode_varint(((field as u64) << 3) | 0, out);
        encode_varint(v, out);
    }

    fn push_bytes(field: u32, data: &[u8], out: &mut Vec<u8>) {
        encode_varint(((field as u64) << 3) | 2, out);
        encode_varint(data.len() as u64, out);
        out.extend_from_slice(data);
    }

    fn make_ts(secs: u64) -> Vec<u8> {
        let mut b = Vec::new();
        push_varint(1, secs, &mut b);
        b
    }

    fn make_planner_meta(t1_s: u64, t6_s: u64, t7_s: u64, out_toks: u64, rid: &str) -> Vec<u8> {
        let mut f9 = Vec::new();
        push_varint(1, 1532, &mut f9);
        push_varint(2, 1000, &mut f9);
        push_varint(3, out_toks, &mut f9);
        push_varint(5, 9000, &mut f9);
        push_bytes(7, rid.as_bytes(), &mut f9);
        push_varint(9, out_toks / 3, &mut f9);
        push_varint(10, out_toks - out_toks / 3, &mut f9);

        let mut m = Vec::new();
        push_bytes(1, &make_ts(t1_s), &mut m);
        push_bytes(6, &make_ts(t6_s), &mut m);
        push_bytes(7, &make_ts(t7_s), &mut m);
        push_bytes(9, &f9, &mut m);
        push_varint(11, 1532, &mut m);
        m
    }

    fn make_tool_meta(t1_s: u64, t6_s: u64, t8_s: Option<u64>, name: &str) -> Vec<u8> {
        let mut f4 = Vec::new();
        push_bytes(1, b"call-1", &mut f4);
        push_bytes(2, name.as_bytes(), &mut f4);
        let mut m = Vec::new();
        push_bytes(1, &make_ts(t1_s), &mut m);
        push_bytes(4, &f4, &mut m);
        push_bytes(6, &make_ts(t6_s), &mut m);
        if let Some(t8) = t8_s {
            push_bytes(8, &make_ts(t8), &mut m);
        }
        m
    }

    fn make_exec_meta(termination_reason: u64, last_step_idx: u64) -> Vec<u8> {
        let mut m = Vec::new();
        push_varint(1, termination_reason, &mut m);
        push_varint(3, last_step_idx, &mut m);
        m
    }

    fn create_test_conv_db(path: &Path, agent_name: Option<&str>, parent: Option<&str>) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE trajectory_metadata_blob (id TEXT PRIMARY KEY, data BLOB);
             CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB, size INTEGER DEFAULT 0);
             CREATE TABLE executor_metadata (idx INTEGER PRIMARY KEY, data BLOB);
             CREATE TABLE steps (
                 idx INTEGER PRIMARY KEY,
                 step_type INTEGER NOT NULL,
                 status INTEGER NOT NULL,
                 has_subtrajectory NUMERIC DEFAULT 0,
                 metadata BLOB,
                 error_details BLOB,
                 step_payload BLOB
             );",
        )
        .unwrap();

        let mut traj = Vec::new();
        if let Some(a) = agent_name {
            let mut f4 = Vec::new();
            push_bytes(1, a.as_bytes(), &mut f4);
            push_bytes(4, &f4, &mut traj);
        }
        if let Some(p) = parent {
            push_bytes(5, p.as_bytes(), &mut traj);
        }
        conn.execute(
            "INSERT INTO trajectory_metadata_blob (id, data) VALUES ('main', ?1)",
            [&traj],
        )
        .unwrap();

        let mut f1 = Vec::new();
        push_varint(3, 1532, &mut f1);
        push_bytes(19, b"gemini-4-neon", &mut f1);
        let mut f3 = Vec::new();
        push_varint(1, 1532, &mut f3);
        push_bytes(28, b"gemini-4-neon-high", &mut f3);
        let mut gm = Vec::new();
        push_bytes(1, &f1, &mut gm);
        push_bytes(3, &f3, &mut gm);
        conn.execute("INSERT INTO gen_metadata (idx, data) VALUES (0, ?1)", [&gm])
            .unwrap();
        conn
    }

    #[test]
    fn local_incremental_scan_handles_update_phase_and_fork_dedup() {
        let tmp = std::env::temp_dir().join(format!(
            "agy_speed_test_{}_{}",
            std::process::id(),
            now_epoch_ms()
        ));
        let conv_dir = tmp.join("conversations");
        fs::create_dir_all(&conv_dir).unwrap();

        let summ_conn = Connection::open(tmp.join("conversation_summaries.db")).unwrap();
        summ_conn
            .execute_batch(
                "CREATE TABLE conversation_summaries (
                    conversation_id TEXT PRIMARY KEY,
                    title TEXT NOT NULL DEFAULT '',
                    agent_name TEXT NOT NULL DEFAULT '',
                    parent_conversation_id TEXT NOT NULL DEFAULT ''
                 );
                 INSERT INTO conversation_summaries VALUES ('root-1', '主协调会话', '', '');",
            )
            .unwrap();
        drop(summ_conn);

        let now_s = (now_epoch_ms() / 1000) as u64;
        let db1_path = conv_dir.join("root-1.db");
        let conn1 = create_test_conv_db(&db1_path, None, None);
        // Step 1: completed planner response; Step 2: in-flight planner response (status = 8)
        let m1 = make_planner_meta(now_s - 20, now_s - 18, now_s - 15, 600, "shared-resp-1");
        let m2 = make_planner_meta(now_s - 5, now_s - 4, now_s - 4, 0, "");
        conn1
            .execute(
                "INSERT INTO steps (idx, step_type, status, metadata) VALUES (1, 15, 3, ?1)",
                [&m1],
            )
            .unwrap();
        conn1
            .execute(
                "INSERT INTO steps (idx, step_type, status, metadata) VALUES (2, 15, 8, ?1)",
                [&m2],
            )
            .unwrap();

        // Forked DB sharing `shared-resp-1` + adding unique `fork-resp-2`, plus tool step 3 (status=3 Done -> Generating!)
        let db2_path = conv_dir.join("fork-2.db");
        let conn2 = create_test_conv_db(&db2_path, Some("worker-fork"), Some("root-1"));
        let m_dup = make_planner_meta(now_s - 20, now_s - 18, now_s - 15, 600, "shared-resp-1");
        let m_uniq = make_planner_meta(now_s - 10, now_s - 9, now_s - 6, 900, "fork-resp-2");
        let m_tool_done = make_tool_meta(now_s - 5, now_s - 4, Some(now_s - 2), "run_command");
        conn2
            .execute(
                "INSERT INTO steps (idx, step_type, status, metadata) VALUES (1, 15, 3, ?1)",
                [&m_dup],
            )
            .unwrap();
        conn2
            .execute(
                "INSERT INTO steps (idx, step_type, status, metadata) VALUES (2, 15, 3, ?1)",
                [&m_uniq],
            )
            .unwrap();
        conn2
            .execute(
                "INSERT INTO steps (idx, step_type, status, metadata) VALUES (3, 132, 3, ?1)",
                [&m_tool_done],
            )
            .unwrap();

        let mut src = AntigravitySource::new(AntigravityConfig {
            local_root: Some(tmp.clone()),
            remote_hosts: Vec::new(),
            tz_offset_secs: 8 * 3600,
            lookback_before_today_secs: 86_400,
        });

        let batch1 = src.poll_incremental();
        // Only finalized turns emitted; `shared-resp-1` deduplicated across root-1 & fork-2!
        assert_eq!(batch1.len(), 2);
        assert_eq!(batch1.iter().map(|t| t.output_tokens).sum::<u64>(), 1500);

        let live1 = src.active_agents();
        let root_live = live1.iter().find(|n| n.id == "root-1").unwrap();
        assert_eq!(root_live.display_name, "主协调会话");
        assert_eq!(root_live.phase, AgentPhase::Generating);
        assert!(root_live.is_generating);
        assert_eq!(root_live.in_flight_start_ms, Some((now_s - 5) as i64 * 1000));

        // 1:1 `AntigravityParser.UpdatePhase`: latest step is tool (132) with status=3 (Done) -> Generating!
        let fork_live = live1.iter().find(|n| n.id == "fork-2").unwrap();
        assert_eq!(fork_live.phase, AgentPhase::Generating);
        assert_eq!(fork_live.generating_count, 1);
        assert_eq!(fork_live.active_tools, 0);
        assert_eq!(
            fork_live.in_flight_start_ms,
            Some((now_s - 2) as i64 * 1000)
        );

        // 等待 15ms 以跨过 Linux CLOCK_REALTIME_COARSE (~4ms) 粒度，验证原地写入立刻触发指纹变更与增量扫描
        thread::sleep(Duration::from_millis(15));

        // Now executor_metadata terminates fork-2 at last_step_idx=3 -> Idle!
        let ex_done = make_exec_meta(1, 3);
        conn2
            .execute(
                "INSERT INTO executor_metadata (idx, data) VALUES (1, ?1)",
                [&ex_done],
            )
            .unwrap();

        // Transition root-1 step 2 from status=8 to status=3 (Completed) -> Idle!
        let m2_done = make_planner_meta(now_s - 5, now_s - 4, now_s - 1, 750, "root-resp-2");
        conn1
            .execute(
                "UPDATE steps SET status = 3, metadata = ?1 WHERE idx = 2",
                [&m2_done],
            )
            .unwrap();

        let batch2 = src.poll_incremental();
        assert_eq!(batch2.len(), 1);
        assert_eq!(batch2[0].status, TurnStatus::Completed);
        assert_eq!(batch2[0].output_tokens, 750);
        assert_eq!(batch2[0].effort.as_deref(), Some("high"));

        let live2 = src.active_agents();
        let root_live2 = live2.iter().find(|n| n.id == "root-1").unwrap();
        assert_eq!(root_live2.phase, AgentPhase::Idle);
        assert!(!root_live2.is_generating);

        let fork_live2 = live2.iter().find(|n| n.id == "fork-2").unwrap();
        assert_eq!(fork_live2.phase, AgentPhase::Idle);
        assert!(!fork_live2.is_generating);

        drop(conn1);
        drop(conn2);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn compute_agent_phase_matches_upstream_antigravity_parser_all_cases() {
        // 1. PlannerResponse open -> Generating(created_ms); closed -> Idle
        let p_open = LatestStepInfo {
            idx: 5,
            step_type: 15,
            status: 8,
            created_ms: Some(1000),
            completed_ms: None,
            tool_name: None,
        };
        assert_eq!(
            compute_agent_phase(Some(&p_open), None),
            (AgentPhase::Generating, Some(1000))
        );
        // Terminated by executor at idx >= 5 -> Idle
        assert_eq!(
            compute_agent_phase(Some(&p_open), Some(5)),
            (AgentPhase::Idle, None)
        );
        // Earlier executor termination (idx=4 < 5) does not block idx=5
        assert_eq!(
            compute_agent_phase(Some(&p_open), Some(4)),
            (AgentPhase::Generating, Some(1000))
        );

        // 2. UserInput (14) non-failed -> Generating; failed -> Idle
        let u_ok = LatestStepInfo {
            idx: 6,
            step_type: 14,
            status: 3,
            created_ms: Some(2000),
            completed_ms: Some(2001),
            tool_name: None,
        };
        assert_eq!(
            compute_agent_phase(Some(&u_ok), None),
            (AgentPhase::Generating, Some(2000))
        );
        let u_fail = LatestStepInfo {
            status: 7,
            ..u_ok.clone()
        };
        assert_eq!(
            compute_agent_phase(Some(&u_fail), None),
            (AgentPhase::Idle, None)
        );

        // 3. Tool (132) open -> Tools; status=3 (Done) -> Generating(completed_ms ?? created_ms)
        let t_open = LatestStepInfo {
            idx: 7,
            step_type: 132,
            status: 2,
            created_ms: Some(3000),
            completed_ms: None,
            tool_name: Some("run_command".into()),
        };
        assert_eq!(
            compute_agent_phase(Some(&t_open), None),
            (AgentPhase::Tools, None)
        );
        let t_done = LatestStepInfo {
            status: 3,
            completed_ms: Some(3500),
            ..t_open.clone()
        };
        assert_eq!(
            compute_agent_phase(Some(&t_done), None),
            (AgentPhase::Generating, Some(3500))
        );
    }

    #[test]
    fn parse_remote_hosts_setting_splits_and_deduplicates() {
        assert_eq!(
            parse_remote_hosts_setting("linux-dev, gpu-box ; linux-dev  "),
            vec!["linux-dev".to_string(), "gpu-box".to_string()]
        );
        assert!(parse_remote_hosts_setting("  ").is_empty());
    }

    #[test]
    fn watch_dirs_discovers_multi_store_conversations_and_skips_backups() {
        let tmp = std::env::temp_dir().join(format!(
            "agy_watch_dirs_{}_{}",
            std::process::id(),
            now_epoch_ms()
        ));
        let gemini = tmp.join(".gemini");
        let agy_conv = gemini.join("antigravity").join("conversations");
        let cli_conv = gemini.join("antigravity-cli").join("conversations");
        let bak_conv = gemini.join("antigravity-backup").join("conversations");
        fs::create_dir_all(&agy_conv).unwrap();
        fs::create_dir_all(&cli_conv).unwrap();
        fs::create_dir_all(&bak_conv).unwrap();

        let src = AntigravitySource::new(AntigravityConfig {
            local_root: Some(gemini.join("antigravity")),
            remote_hosts: Vec::new(),
            tz_offset_secs: 8 * 3600,
            lookback_before_today_secs: 86_400,
        });
        let dirs = src.watch_dirs();
        assert_eq!(dirs, vec![cli_conv, agy_conv]);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn mark_dirty_forces_immediate_rescan_of_wal_and_db_paths() {
        let tmp = std::env::temp_dir().join(format!(
            "agy_mark_dirty_{}_{}",
            std::process::id(),
            now_epoch_ms()
        ));
        let conv_dir = tmp.join("conversations");
        fs::create_dir_all(&conv_dir).unwrap();

        let now_s = (now_epoch_ms() / 1000) as u64;
        let db_path = conv_dir.join("dirty-1.db");
        let conn = create_test_conv_db(&db_path, Some("dirty-worker"), None);
        let m1 = make_planner_meta(now_s - 10, now_s - 9, now_s - 5, 500, "dirty-resp-1");
        conn.execute(
            "INSERT INTO steps (idx, step_type, status, metadata) VALUES (1, 15, 3, ?1)",
            [&m1],
        )
        .unwrap();

        let mut src = AntigravitySource::new(AntigravityConfig {
            local_root: Some(tmp.clone()),
            remote_hosts: Vec::new(),
            tz_offset_secs: 8 * 3600,
            lookback_before_today_secs: 86_400,
        });
        let mut engine = crate::metrics::MetricsEngine::new(crate::metrics::MetricsConfig::default());
        assert!(src.poll_into_engine(&mut engine, now_epoch_ms()));
        assert_eq!(engine.snapshot(now_epoch_ms()).today.output_tokens, 500);
        // Unchanged immediate second poll -> zero work, returns false
        assert!(!src.poll_into_engine(&mut engine, now_epoch_ms()));

        // Write step 2 with zero sleep, then mark the `-wal` path dirty -> must immediately rescan!
        let m2 = make_planner_meta(now_s - 4, now_s - 3, now_s - 1, 700, "dirty-resp-2");
        conn.execute(
            "INSERT INTO steps (idx, step_type, status, metadata) VALUES (2, 15, 3, ?1)",
            [&m2],
        )
        .unwrap();
        let wal_path = conv_dir.join("dirty-1.db-wal");
        src.mark_dirty(&[wal_path]);
        assert!(src.poll_into_engine(&mut engine, now_epoch_ms()));
        assert_eq!(engine.snapshot(now_epoch_ms()).today.output_tokens, 1200);

        drop(conn);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn remote_tick_supports_full_live_delta_removed_and_heartbeat() {
        let inbox = Arc::new(Mutex::new(RemoteSharedInbox::default()));
        let catalog = ModelCatalog::new();
        let now = now_epoch_ms();

        // 1. 首帧全量 live
        let init_json = format!(
            r#"{{"ok":true,"ts":{now},"live":[{{"cid":"a1","name":"alpha","model":"gemini-4-neon-high","phase":"idle","gen":0,"tools":0,"last_ms":{now}}},{{"cid":"a2","name":"beta","model":"gemini-helium-high","phase":"generating","inf_start":{now},"last_line_ms":{now},"gen":1,"tools":0,"last_ms":{now}}}]}}"#
        );
        let t1: RemoteTick = serde_json::from_str(&init_json).unwrap();
        apply_remote_tick("linux-dev", 28_800, &catalog, t1, &inbox);
        {
            let g = inbox.lock().unwrap();
            let map = g.live_by_host.get("linux-dev").unwrap();
            assert_eq!(map.len(), 2);
            assert_eq!(map["a2"].phase, AgentPhase::Generating);
        }

        // 2. 增量 live_delta + live_removed
        let delta_json = format!(
            r#"{{"ok":true,"ts":{now},"live_delta":[{{"cid":"a2","name":"beta","model":"gemini-helium-high","phase":"tools","gen":0,"tools":1,"tnames":["run_command"],"last_line_ms":{now},"last_ms":{now}}}],"live_removed":["a1"]}}"#
        );
        let t2: RemoteTick = serde_json::from_str(&delta_json).unwrap();
        apply_remote_tick("linux-dev", 28_800, &catalog, t2, &inbox);
        {
            let g = inbox.lock().unwrap();
            let map = g.live_by_host.get("linux-dev").unwrap();
            assert_eq!(map.len(), 1);
            assert!(!map.contains_key("a1"));
            assert_eq!(map["a2"].phase, AgentPhase::Tools);
            assert_eq!(map["a2"].active_tool_names, vec!["run_command".to_string()]);
        }

        // 3. 15s 心跳帧不清空 live_by_host
        let hb_json = format!(r#"{{"ok":true,"ts":{now},"hb":true}}"#);
        let t3: RemoteTick = serde_json::from_str(&hb_json).unwrap();
        apply_remote_tick("linux-dev", 28_800, &catalog, t3, &inbox);
        {
            let g = inbox.lock().unwrap();
            assert_eq!(g.live_by_host.get("linux-dev").unwrap().len(), 1);
        }
    }

    #[test]
    fn remote_tick_parses_probe_quota_payload_into_inbox() {
        let line = r#"{"ok":true,"ts":1798509790052,"hb":true,"quota":{"source":"agy","host":"remote","fetched_at_ms":1798509789847,"groups":[{"id":"gemini","label":"Gemini","buckets":[{"window":"5h","remaining_pct":83.0,"reset_at_ms":1798515180000},{"window":"weekly","remaining_pct":96.0,"reset_at_ms":1798936159000}]},{"id":"claude","label":"Claude / GPT","buckets":[{"window":"5h","remaining_pct":100.0},{"window":"weekly","remaining_pct":34.0,"reset_at_ms":1798762875000}]}]}}"#;
        let tick: RemoteTick = serde_json::from_str(line).expect("parse RemoteTick with quota");
        let inbox = Arc::new(Mutex::new(RemoteSharedInbox::default()));
        let catalog = ModelCatalog::new();
        apply_remote_tick("linux-box", 28_800, &catalog, tick, &inbox);
        let guard = inbox.lock().unwrap();
        let q = guard.latest_quota.as_ref().expect("quota stored in inbox");
        assert_eq!(q.source, "agy");
        assert_eq!(q.host, "linux-box");
        assert_eq!(q.groups.len(), 2);
        assert_eq!(q.groups[0].buckets[0].remaining_pct, 83.0);
        assert_eq!(q.groups[1].buckets[1].remaining_pct, 34.0);
    }
}
