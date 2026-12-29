//! 远端 Linux 原生只读增量探针 `agent-speed-probe`。
//!
//! 100% 复用 `agent_speed::sources::antigravity::AntigravitySource` 与 `proto.rs`（含 `UpdatePhase`、
//! `executor_metadata`、多目录发现 `watch_dirs()` 与纳秒级指纹增量 SQLite 读取），零额外外部依赖：
//! - Linux 原生 `inotify` 监听全部 `watch_dirs()` 下 `.db` / `.db-wal` 变更，带 `80ms` 防抖合并 + `250ms` 扫描限频；
//! - 将 `STDIN_FILENO` 纳入同一个 `poll()` 循环：SSH 断开或 Windows 侧关闭 stdin 时 `<1ms` 立刻干净自退，绝不留孤儿进程；
//! - 极省流增量协议（`#149`）：首帧发全量 `live`，之后仅发 `live_delta`（发生变化的 1~2 个节点）与 `live_removed`，
//!   空数组一律跳过序列化，静默每 `15s` 发 1 条 36B 心跳 `{"ok":true,"ts":...,"hb":true}`；
//! - 严格隐私红线：绝不读取或输出任何 `step_payload` 或用户对话正文。

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("agent-speed-probe is only supported on Linux hosts.");
}

#[cfg(target_os = "linux")]
fn main() {
    linux_probe::run();
}

#[cfg(target_os = "linux")]
mod linux_probe {
    use agent_speed::source::{
        local_day_start_epoch_secs, now_epoch_ms, AgentPhase, AgentSource, LiveAgentNode,
        ToolCallSample, TurnSample, TurnStatus,
    };
    use agent_speed::sources::antigravity::{
        default_local_antigravity_root, AntigravityConfig, AntigravitySource,
    };
    use serde::Serialize;
    use std::collections::{HashMap, HashSet};
    use std::ffi::{c_void, CString};
    use std::io::{self, BufWriter, Write};
    use std::os::unix::ffi::OsStrExt;
    use agent_speed::quota::{
        find_agy_binary, run_agy_usage_once, QuotaSnapshot, AGY_POLL_INTERVAL_SECS,
    };
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    // Linux <sys/inotify.h> & <poll.h> ABI constants
    const STDIN_FILENO: i32 = 0;
    const IN_NONBLOCK: i32 = 0o0000_4000;
    const IN_CLOEXEC: i32 = 0o0200_0000;
    const IN_MODIFY: u32 = 0x0000_0002;
    const IN_MOVED_TO: u32 = 0x0000_0080;
    const IN_CREATE: u32 = 0x0000_0100;
    /// 监听真实写入、原子替换以及新 `.db` 创建（`drain_dirty_paths` 对 `.db-wal` 严格过滤 `IN_CREATE`，杜绝空 `-wal` 自激）。
    const WATCH_MASK: u32 = IN_MODIFY | IN_MOVED_TO | IN_CREATE;

    const POLLIN: i16 = 0x0001;
    const POLLERR: i16 = 0x0008;
    const POLLHUP: i16 = 0x0010;
    const POLLNVAL: i16 = 0x0020;

    /// 合并单次写盘突发（80ms），同时将流式 WAL 期间扫描限频至最高 4 Hz（250ms），兼顾低延迟与极低 CPU。
    const DEBOUNCE_MS: u64 = 80;
    const MIN_SCAN_INTERVAL_MS: u64 = 250;
    /// 已有 inotify 毫秒级感知新 `.db` 与 `.db-wal` 写入，兜底目录发现与静默心跳统一 `15s`（对齐 `#149` 与 `ServerAliveInterval=15`）。
    const DISCOVERY_INTERVAL_MS: u64 = 15_000;
    const HEARTBEAT_INTERVAL_MS: u64 = 15_000;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct InotifyEventHeader {
        wd: i32,
        mask: u32,
        cookie: u32,
        len: u32,
    }

    extern "C" {
        fn inotify_init1(flags: i32) -> i32;
        fn inotify_add_watch(fd: i32, pathname: *const i8, mask: u32) -> i32;
        fn poll(fds: *mut PollFd, nfds: usize, timeout: i32) -> i32;
        fn read(fd: i32, buf: *mut c_void, count: usize) -> isize;
        fn close(fd: i32) -> i32;
        #[cfg(target_env = "gnu")]
        fn malloc_trim(pad: usize) -> i32;
    }

    fn trim_heap_after_init() {
        #[cfg(target_env = "gnu")]
        unsafe {
            let _ = malloc_trim(0);
        }
    }

    struct InotifyWatcher {
        fd: i32,
        wd_to_dir: HashMap<i32, PathBuf>,
        watched_dirs: HashSet<PathBuf>,
    }

    impl InotifyWatcher {
        fn new() -> Option<Self> {
            let fd = unsafe { inotify_init1(IN_NONBLOCK | IN_CLOEXEC) };
            if fd < 0 {
                return None;
            }
            Some(Self {
                fd,
                wd_to_dir: HashMap::new(),
                watched_dirs: HashSet::new(),
            })
        }

        fn sync_dirs(&mut self, dirs: &[PathBuf]) {
            for dir in dirs {
                if self.watched_dirs.contains(dir) {
                    continue;
                }
                let Ok(cpath) = CString::new(dir.as_os_str().as_bytes()) else {
                    continue;
                };
                let wd = unsafe { inotify_add_watch(self.fd, cpath.as_ptr(), WATCH_MASK) };
                if wd >= 0 {
                    self.wd_to_dir.insert(wd, dir.clone());
                    self.watched_dirs.insert(dir.clone());
                }
            }
        }

        /// 非阻塞排空全部待处理的 inotify 事件，返回去重后的 `.db` / `.db-wal` 变更路径。
        fn drain_dirty_paths(&self, out: &mut HashSet<PathBuf>) -> bool {
            let mut buf = [0u8; 8192];
            let hdr_size = std::mem::size_of::<InotifyEventHeader>();
            let mut added = false;
            loop {
                let n = unsafe { read(self.fd, buf.as_mut_ptr() as *mut c_void, buf.len()) };
                if n <= 0 {
                    break;
                }
                let total = n as usize;
                let mut offset = 0usize;
                while offset + hdr_size <= total {
                    let hdr = unsafe {
                        std::ptr::read_unaligned(buf.as_ptr().add(offset) as *const InotifyEventHeader)
                    };
                    offset += hdr_size;
                    let name_len = hdr.len as usize;
                    if offset + name_len > total {
                        break;
                    }
                    if name_len > 0 {
                        let raw = &buf[offset..offset + name_len];
                        let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
                        if let Ok(fname) = std::str::from_utf8(&raw[..end]) {
                            let is_db = fname.ends_with(".db");
                            let is_wal_write = fname.ends_with(".db-wal")
                                && (hdr.mask & (IN_MODIFY | IN_MOVED_TO)) != 0;
                            if is_db || is_wal_write {
                                if let Some(dir) = self.wd_to_dir.get(&hdr.wd) {
                                    out.insert(dir.join(fname));
                                    added = true;
                                }
                            }
                        }
                    }
                    offset += name_len;
                }
            }
            added
        }
    }

    impl Drop for InotifyWatcher {
        fn drop(&mut self) {
            if self.fd >= 0 {
                unsafe {
                    close(self.fd);
                }
            }
        }
    }

    /// 首帧全量包（仅启动时发送一次）。
    #[derive(Serialize)]
    struct WireInitTick<'a> {
        ok: bool,
        ts: i64,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        turns: &'a Vec<WireTurn>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        tools: &'a Vec<WireTool>,
        live: &'a Vec<WireLive>,
    }

    /// 增量数据帧（`#149`：仅发发生变化的 1~2 个 `live_delta` 节点及 `live_removed`，空数组绝不序列化）。
    #[derive(Serialize)]
    struct WireDeltaTick<'a> {
        ok: bool,
        ts: i64,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        turns: &'a Vec<WireTurn>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        tools: &'a Vec<WireTool>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        live_delta: &'a Vec<WireLive>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        live_removed: &'a Vec<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        quota: Option<&'a QuotaSnapshot>,
    }

    #[derive(Serialize)]
    struct WireHeartbeat<'a> {
        ok: bool,
        ts: i64,
        hb: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        quota: Option<&'a QuotaSnapshot>,
    }

    #[derive(Serialize)]
    struct WireTurn {
        cid: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        parent: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        root: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        agent: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        role: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        idx: i64,
        st: u32,
        rid: String,
        me: u32,
        base: String,
        full: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        eff: Option<String>,
        #[serde(rename = "in")]
        uncached_in: u64,
        cache: u64,
        out: u64,
        think: u64,
        ans: u64,
        t1: i64,
        #[serde(skip_serializing_if = "Option::is_none")]
        t6: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        t7: Option<i64>,
        meas: u64,
    }

    #[derive(Serialize)]
    struct WireTool {
        cid: String,
        idx: i64,
        call: String,
        name: String,
        st: u32,
        err: bool,
        t1: i64,
        #[serde(skip_serializing_if = "Option::is_none")]
        t6: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        t8: Option<i64>,
    }

    #[derive(Clone, PartialEq, Eq, Serialize)]
    struct WireLive {
        cid: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        parent: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        root: Option<String>,
        name: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        role: Option<String>,
        model: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        eff: Option<String>,
        phase: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        inf_start: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        last_line_ms: Option<i64>,
        gen: u32,
        tools: u32,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        tnames: Vec<String>,
        last_ms: i64,
    }

    fn status_to_code(status: TurnStatus) -> u32 {
        match status {
            TurnStatus::Completed => 3,
            TurnStatus::InFlight => 8,
            TurnStatus::Cancelled => 6,
            TurnStatus::Failed => 7,
            TurnStatus::Other(c) => c,
        }
    }

    fn phase_to_str(phase: AgentPhase) -> &'static str {
        match phase {
            AgentPhase::Idle => "idle",
            AgentPhase::Generating => "generating",
            AgentPhase::Tools => "tools",
        }
    }

    fn turn_to_wire(t: TurnSample) -> WireTurn {
        WireTurn {
            cid: t.conversation_id,
            parent: t.parent_conversation_id,
            root: t.root_conversation_id,
            agent: t.agent_name,
            role: t.agent_role,
            title: t.title,
            idx: t.step_idx,
            st: status_to_code(t.status),
            rid: t.response_id,
            me: t.model_enum,
            base: t.base_model,
            full: t.full_model,
            eff: t.effort,
            uncached_in: t.uncached_input_tokens,
            cache: t.cache_read_tokens,
            out: t.output_tokens,
            think: t.thinking_tokens,
            ans: t.answer_tokens,
            t1: t.created_ms,
            t6: t.stream_start_ms,
            t7: t.completed_ms,
            meas: t.measured_ms,
        }
    }

    fn tool_to_wire(t: ToolCallSample) -> WireTool {
        WireTool {
            cid: t.conversation_id,
            idx: t.step_idx,
            call: t.call_id,
            name: t.tool_name,
            st: t.status,
            err: t.failed,
            t1: t.enqueued_ms,
            t6: t.started_ms,
            t8: t.ended_ms,
        }
    }

    fn node_to_wire(n: LiveAgentNode) -> WireLive {
        WireLive {
            cid: n.id,
            parent: n.parent_id,
            root: n.root_id,
            name: n.display_name,
            role: n.role,
            model: n.model,
            eff: n.effort,
            phase: phase_to_str(n.phase),
            inf_start: n.in_flight_start_ms,
            last_line_ms: n.last_line_ms,
            gen: n.generating_count,
            tools: n.active_tools,
            tnames: n.active_tool_names,
            last_ms: n.last_active_ms,
        }
    }

    fn build_live_map(nodes: Vec<LiveAgentNode>, today_start_ms: i64) -> HashMap<String, WireLive> {
        let mut map = HashMap::new();
        for n in nodes {
            if n.phase == AgentPhase::Idle && n.last_active_ms < today_start_ms {
                continue;
            }
            let wl = node_to_wire(n);
            map.insert(wl.cid.clone(), wl);
        }
        map
    }

    fn diff_live_maps(
        prev: &mut HashMap<String, WireLive>,
        curr: HashMap<String, WireLive>,
    ) -> (Vec<WireLive>, Vec<String>) {
        let mut delta = Vec::new();
        let mut removed = Vec::new();
        for cid in prev.keys() {
            if !curr.contains_key(cid) {
                removed.push(cid.clone());
            }
        }
        for (cid, wl) in &curr {
            if prev.get(cid) != Some(wl) {
                delta.push(wl.clone());
            }
        }
        *prev = curr;
        (delta, removed)
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum StdinEvent {
        None,
        Closed,
        RefreshQuota,
    }

    fn poll_stdin_event(revents: i16) -> StdinEvent {
        if (revents & (POLLHUP | POLLERR | POLLNVAL)) != 0 {
            return StdinEvent::Closed;
        }
        if (revents & POLLIN) != 0 {
            let mut tmp = [0u8; 128];
            let n = unsafe { read(STDIN_FILENO, tmp.as_mut_ptr() as *mut c_void, tmp.len()) };
            if n <= 0 {
                return StdinEvent::Closed;
            }
            if let Ok(s) = std::str::from_utf8(&tmp[..n as usize]) {
                if s.contains("refresh") {
                    return StdinEvent::RefreshQuota;
                }
            }
        }
        StdinEvent::None
    }

    struct QuotaThreadState {
        latest: Mutex<(u64, Option<QuotaSnapshot>)>,
        wake: (Mutex<bool>, Condvar),
        stop: AtomicBool,
    }

    fn spawn_probe_quota_thread() -> Option<Arc<QuotaThreadState>> {
        find_agy_binary()?;
        let state = Arc::new(QuotaThreadState {
            latest: Mutex::new((0, None)),
            wake: (Mutex::new(false), Condvar::new()),
            stop: AtomicBool::new(false),
        });
        let st = state.clone();
        let _ = std::thread::Builder::new()
            .name("probe-quota".to_string())
            .spawn(move || {
                // 启动延迟 1.5s，确保首帧速度快照先零延迟发出
                {
                    let (lk, cv) = &st.wake;
                    if let Ok(g) = lk.lock() {
                        let _ = cv.wait_timeout(g, Duration::from_millis(1500));
                    }
                }
                let mut last_run: Option<Instant> = None;
                while !st.stop.load(Ordering::SeqCst) {
                    let allow = last_run
                        .map(|t| t.elapsed() >= Duration::from_secs(25))
                        .unwrap_or(true);
                    if allow {
                        last_run = Some(Instant::now());
                        if let Some(q) = run_agy_usage_once("remote") {
                            if let Ok(mut slot) = st.latest.lock() {
                                slot.0 = slot.0.wrapping_add(1);
                                slot.1 = Some(q);
                            }
                        }
                    }
                    let (lk, cv) = &st.wake;
                    if let Ok(mut woken) = lk.lock() {
                        if !*woken && !st.stop.load(Ordering::SeqCst) {
                            let (g, _) = cv
                                .wait_timeout(woken, Duration::from_secs(AGY_POLL_INTERVAL_SECS))
                                .unwrap_or_else(|e| e.into_inner());
                            woken = g;
                        }
                        *woken = false;
                    }
                }
            });
        Some(state)
    }

    fn write_json_line<T: Serialize>(out: &mut BufWriter<io::StdoutLock<'_>>, val: &T) -> bool {
        if serde_json::to_writer(&mut *out, val).is_err() {
            return false;
        }
        if out.write_all(b"\n").is_err() {
            return false;
        }
        out.flush().is_ok()
    }

    pub fn run() {
        let args: Vec<String> = std::env::args().collect();
        let tz_offset_secs: i32 = args
            .get(1)
            .and_then(|s| s.parse::<i32>().ok())
            .unwrap_or(28_800);
        // 第 2 参数兼容两种传参：
        // - `<= 1_000_000_000`：lookback_secs（如 `86400`，动态按当地午夜滚动）
        // - `> 1_000_000_000`：固定 `today_start_sec`（兼容手工调用 `agent-speed-probe 28800 <today_s>`）
        let arg2: Option<i64> = args.get(2).and_then(|s| s.parse::<i64>().ok());
        let (fixed_today_start_sec, lookback_secs) = match arg2 {
            Some(v) if v > 1_000_000_000 => (Some(v), 86_400),
            Some(v) if v >= 0 => (None, v),
            _ => (None, 86_400),
        };

        let mut source = AntigravitySource::new(AntigravityConfig {
            local_root: default_local_antigravity_root(),
            remote_hosts: Vec::new(),
            tz_offset_secs,
            lookback_before_today_secs: lookback_secs,
        });

        let mut watcher = InotifyWatcher::new();
        if let Some(ref mut w) = watcher {
            w.sync_dirs(&source.watch_dirs());
        }

        let stdout = io::stdout();
        let mut out = BufWriter::new(stdout.lock());
        let mut seen_tools: HashSet<(String, i64)> = HashSet::new();

        let compute_today_start_ms = |now_ms: i64| -> i64 {
            let today_sec = fixed_today_start_sec
                .unwrap_or_else(|| local_day_start_epoch_secs(now_ms, tz_offset_secs));
            today_sec.saturating_mul(1000)
        };

        // 首帧全量扫描并立即推送，随后释放临时初始化堆内存（压低常驻 RSS）
        let mut last_live_map: HashMap<String, WireLive> = {
            let init_now = now_epoch_ms();
            let init_today_ms = compute_today_start_ms(init_now);
            let init_turn_cutoff_ms = init_today_ms - 300_000;
            let init_turns: Vec<WireTurn> = source
                .poll_incremental()
                .into_iter()
                .filter(|t| t.completed_ms.unwrap_or(t.created_ms) >= init_turn_cutoff_ms)
                .map(turn_to_wire)
                .collect();
            let init_tools: Vec<WireTool> = source
                .poll_tool_events()
                .into_iter()
                .filter(|t| {
                    !t.is_active()
                        && t.enqueued_ms >= init_today_ms
                        && seen_tools.insert((t.conversation_id.clone(), t.step_idx))
                })
                .map(tool_to_wire)
                .collect();
            let live_map = build_live_map(source.active_agents(), init_today_ms);
            let init_live: Vec<WireLive> = live_map.values().cloned().collect();
            let first_payload = WireInitTick {
                ok: true,
                ts: now_epoch_ms(),
                turns: &init_turns,
                tools: &init_tools,
                live: &init_live,
            };
            if !write_json_line(&mut out, &first_payload) {
                return;
            }
            live_map
        };
        trim_heap_after_init();

        let quota_state = spawn_probe_quota_thread();
        let mut last_sent_quota_seq: u64 = 0;
        let take_pending_quota = |last_seq: &mut u64| -> Option<QuotaSnapshot> {
            let st = quota_state.as_ref()?;
            let guard = st.latest.lock().ok()?;
            if guard.0 != *last_seq {
                if let Some(ref q) = guard.1 {
                    *last_seq = guard.0;
                    return Some(q.clone());
                }
            }
            None
        };
        let wake_quota = || {
            if let Some(ref st) = quota_state {
                let (lk, cv) = &st.wake;
                if let Ok(mut w) = lk.lock() {
                    *w = true;
                    cv.notify_all();
                }
            }
        };

        let mut last_emit = Instant::now();
        let mut last_scan = Instant::now();
        let mut last_discovery = Instant::now();
        let mut pending_dirty: HashSet<PathBuf> = HashSet::new();
        let mut debounce_deadline: Option<Instant> = None;

        loop {
            let now = Instant::now();
            let hb_deadline = last_emit + Duration::from_millis(HEARTBEAT_INTERVAL_MS);
            let disc_deadline = last_discovery + Duration::from_millis(DISCOVERY_INTERVAL_MS);
            let mut next_deadline = hb_deadline.min(disc_deadline);
            if let Some(db_dl) = debounce_deadline {
                // 使用 `last_scan`（而非 `last_emit`）做 250ms 扫描节流，杜绝流式 WAL 期间 20 Hz 空转！
                let scan_rl = last_scan + Duration::from_millis(MIN_SCAN_INTERVAL_MS);
                next_deadline = next_deadline.min(db_dl.max(scan_rl));
            }

            let mut timeout_ms = {
                let d = next_deadline.saturating_duration_since(now);
                let ms = d.as_millis().min(i32::MAX as u128) as i32;
                if ms == 0 && !d.is_zero() {
                    1
                } else {
                    ms
                }
            };
            // 有后台额度线程且尚未发出过首次额度时，缩短 poll 等待至 1.5s，拿到额度立刻推送
            if quota_state.is_some() && last_sent_quota_seq == 0 {
                timeout_ms = timeout_ms.min(1500);
            }

            if let Some(ref w) = watcher {
                let mut fds = [
                    PollFd {
                        fd: w.fd,
                        events: POLLIN,
                        revents: 0,
                    },
                    PollFd {
                        fd: STDIN_FILENO,
                        events: POLLIN | POLLHUP | POLLERR,
                        revents: 0,
                    },
                ];
                let rc = unsafe { poll(fds.as_mut_ptr(), fds.len(), timeout_ms) };
                if rc > 0 {
                    match poll_stdin_event(fds[1].revents) {
                        StdinEvent::Closed => break,
                        StdinEvent::RefreshQuota => wake_quota(),
                        StdinEvent::None => {}
                    }
                    if (fds[0].revents & POLLIN) != 0 && w.drain_dirty_paths(&mut pending_dirty) {
                        if debounce_deadline.is_none() {
                            debounce_deadline =
                                Some(Instant::now() + Duration::from_millis(DEBOUNCE_MS));
                        }
                    }
                }
            } else {
                let mut fds = [PollFd {
                    fd: STDIN_FILENO,
                    events: POLLIN | POLLHUP | POLLERR,
                    revents: 0,
                }];
                let rc = unsafe { poll(fds.as_mut_ptr(), 1, timeout_ms.min(250)) };
                if rc > 0 {
                    match poll_stdin_event(fds[0].revents) {
                        StdinEvent::Closed => break,
                        StdinEvent::RefreshQuota => wake_quota(),
                        StdinEvent::None => {}
                    }
                }
                debounce_deadline = Some(Instant::now());
            }

            let after = Instant::now();
            let debounce_ready = debounce_deadline
                .map(|dl| {
                    after >= dl
                        && after.saturating_duration_since(last_scan)
                            >= Duration::from_millis(MIN_SCAN_INTERVAL_MS)
                })
                .unwrap_or(false);
            let discovery_due = after.saturating_duration_since(last_discovery)
                >= Duration::from_millis(DISCOVERY_INTERVAL_MS);

            if !debounce_ready && !discovery_due {
                let pending_quota = take_pending_quota(&mut last_sent_quota_seq);
                if pending_quota.is_some()
                    || after.saturating_duration_since(last_emit)
                        >= Duration::from_millis(HEARTBEAT_INTERVAL_MS)
                {
                    let hb = WireHeartbeat {
                        ok: true,
                        ts: now_epoch_ms(),
                        hb: true,
                        quota: pending_quota.as_ref(),
                    };
                    if !write_json_line(&mut out, &hb) {
                        break;
                    }
                    last_emit = Instant::now();
                }
                continue;
            }

            if discovery_due {
                last_discovery = after;
                if let Some(ref mut w) = watcher {
                    w.sync_dirs(&source.watch_dirs());
                }
            }

            if debounce_ready {
                debounce_deadline = None;
                if !pending_dirty.is_empty() {
                    let dirty_vec: Vec<PathBuf> = pending_dirty.drain().collect();
                    source.mark_dirty(&dirty_vec);
                }
            }

            last_scan = Instant::now();
            let now_ms = now_epoch_ms();
            let today_start_ms = compute_today_start_ms(now_ms);
            let turn_cutoff_ms = today_start_ms - 300_000;

            let turns: Vec<WireTurn> = source
                .poll_incremental()
                .into_iter()
                .filter(|t| t.completed_ms.unwrap_or(t.created_ms) >= turn_cutoff_ms)
                .map(turn_to_wire)
                .collect();
            let tools: Vec<WireTool> = source
                .poll_tool_events()
                .into_iter()
                .filter(|t| {
                    !t.is_active()
                        && t.enqueued_ms >= today_start_ms
                        && seen_tools.insert((t.conversation_id.clone(), t.step_idx))
                })
                .map(tool_to_wire)
                .collect();

            let curr_live_map = build_live_map(source.active_agents(), today_start_ms);
            let (live_delta, live_removed) = diff_live_maps(&mut last_live_map, curr_live_map);

            let pending_quota = take_pending_quota(&mut last_sent_quota_seq);
            if !turns.is_empty()
                || !tools.is_empty()
                || !live_delta.is_empty()
                || !live_removed.is_empty()
                || pending_quota.is_some()
            {
                let payload = WireDeltaTick {
                    ok: true,
                    ts: now_epoch_ms(),
                    turns: &turns,
                    tools: &tools,
                    live_delta: &live_delta,
                    live_removed: &live_removed,
                    quota: pending_quota.as_ref(),
                };
                if !write_json_line(&mut out, &payload) {
                    break;
                }
                last_emit = Instant::now();
            } else if Instant::now().saturating_duration_since(last_emit)
                >= Duration::from_millis(HEARTBEAT_INTERVAL_MS)
            {
                let hb = WireHeartbeat {
                    ok: true,
                    ts: now_epoch_ms(),
                    hb: true,
                    quota: None,
                };
                if !write_json_line(&mut out, &hb) {
                    break;
                }
                last_emit = Instant::now();
            }
        }
        if let Some(ref st) = quota_state {
            st.stop.store(true, Ordering::SeqCst);
            let (lk, cv) = &st.wake;
            if let Ok(mut w) = lk.lock() {
                *w = true;
                cv.notify_all();
            }
        }
    }
}
