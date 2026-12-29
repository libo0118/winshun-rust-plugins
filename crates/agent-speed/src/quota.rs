//! Antigravity 账号额度双源采集（优先官方 `agy usage --json`，无 `agy` 时回退本地 `antigravity-lan-bridge`）。
//!
//! - 主源：官方 Antigravity CLI `agy usage --json`（0 Token 消耗，优先复用远程 SSH 探针推送，次选本机 `agy`）；
//! - 回退源：本地回环 `antigravity-lan-bridge` `GET /api/v2/quota`（配合只读 Access Key 换取 Session）；
//! - 纯逻辑与解析器跨平台编译，支持 Linux 宿主单元测试。

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 远程/本地 `agy` 额度被视为“新鲜”（可跳过本地兜底探测）的有效时长（4 分钟）。
pub const AGY_PRIMARY_FRESH_MS: i64 = 4 * 60_000;
/// 任意额度快照被视为有效（优先于另一源的过期快照）的最长有效期（15 分钟）。
pub const QUOTA_STALE_LIMIT_MS: i64 = 15 * 60_000;
/// 远端/本机 `agy usage --json` 默认后台轮询周期（3 分钟）。
pub const AGY_POLL_INTERVAL_SECS: u64 = 180;
/// `lan-bridge` 兜底查询周期（2 分钟，其服务端自带 30s 缓存）。
pub const BRIDGE_POLL_INTERVAL_SECS: u64 = 120;

/// 单个额度时间窗口（如 `5h` 或 `weekly`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaBucket {
    /// 规范化窗口标识：`"5h"` 或 `"weekly"`（或服务端自定义 ID）。
    pub window: String,
    /// 剩余百分比（`0.0..=100.0`）。
    pub remaining_pct: f64,
    /// 重置绝对时间戳（UTC 毫秒；满额无倒计时时为 `None`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_at_ms: Option<i64>,
}

/// 单个共享模型池额度组（如 `Gemini` 或 `Claude / GPT`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaGroup {
    /// 规范化池 ID：`"gemini"` | `"claude"` | 其它。
    pub id: String,
    /// 简洁展示名称（如 `"Gemini"` / `"Claude / GPT"`）。
    pub label: String,
    /// 按展示顺序排列的窗口列表（`5h` 在前，`weekly` 在后）。
    pub buckets: Vec<QuotaBucket>,
}

/// 统一账号额度快照（所有主机共享同一账号时合并展示一份）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaSnapshot {
    /// 采集来源：`"agy"` 或 `"lan-bridge"`。
    pub source: String,
    /// 来源主机名（`"local"` 或远端别名）。
    #[serde(default)]
    pub host: String,
    /// 套餐名（如有，如 `"Ultra"` / `"Pro"`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// 拉取时间戳（UTC 毫秒）。
    pub fetched_at_ms: i64,
    /// 共享模型池列表（通常 2 组：Gemini 与 Claude / GPT）。
    pub groups: Vec<QuotaGroup>,
}

/// 额度合并协调器：严格执行「有 `agy`（远端或本机）优先用 `agy`，无新鲜 `agy` 时回退 `lan-bridge`」。
#[derive(Debug, Default, Clone)]
pub struct QuotaCoordinator {
    remote_agy: Option<QuotaSnapshot>,
    local_agy: Option<QuotaSnapshot>,
    lan_bridge: Option<QuotaSnapshot>,
}

impl QuotaCoordinator {
    pub fn update_remote_agy(&mut self, snap: QuotaSnapshot) {
        self.remote_agy = Some(snap);
    }

    pub fn update_local_agy(&mut self, snap: QuotaSnapshot) {
        self.local_agy = Some(snap);
    }

    pub fn update_lan_bridge(&mut self, snap: QuotaSnapshot) {
        self.lan_bridge = Some(snap);
    }

    pub fn clear_remote_agy(&mut self) {
        self.remote_agy = None;
    }

    /// 远端 `agy` 是否在新鲜期内（若是，Windows 端可完全跳过本机 `agy` 与 `lan-bridge` 轮询）。
    pub fn has_fresh_remote_agy(&self, now_ms: i64) -> bool {
        self.remote_agy
            .as_ref()
            .is_some_and(|q| !q.groups.is_empty() && now_ms.saturating_sub(q.fetched_at_ms) <= AGY_PRIMARY_FRESH_MS)
    }

    /// 任一 `agy`（远端或本机）是否在新鲜期内（若是，完全跳过 `lan-bridge` 兜底轮询）。
    pub fn has_fresh_agy(&self, now_ms: i64) -> bool {
        self.best_agy()
            .is_some_and(|q| now_ms.saturating_sub(q.fetched_at_ms) <= AGY_PRIMARY_FRESH_MS)
    }

    fn best_agy(&self) -> Option<&QuotaSnapshot> {
        match (&self.remote_agy, &self.local_agy) {
            (Some(r), Some(l)) => {
                if r.fetched_at_ms >= l.fetched_at_ms {
                    Some(r)
                } else {
                    Some(l)
                }
            }
            (Some(r), None) => Some(r),
            (None, Some(l)) => Some(l),
            (None, None) => None,
        }
    }

    /// 按优先级选出当前生效的共享账号额度快照：
    /// 1. 有效期内（`<= 15 min`）最新的 `agy`（远端或本机）；
    /// 2. 有效期内（`<= 15 min`）的 `lan-bridge`；
    /// 3. 兜底返回任一尚存的旧快照（`agy` 优先于 `lan-bridge`）。
    pub fn effective(&self, now_ms: i64) -> Option<QuotaSnapshot> {
        let agy = self.best_agy().filter(|q| !q.groups.is_empty());
        let bridge = self.lan_bridge.as_ref().filter(|q| !q.groups.is_empty());

        if let Some(a) = agy {
            if now_ms.saturating_sub(a.fetched_at_ms) <= QUOTA_STALE_LIMIT_MS {
                return Some(a.clone());
            }
        }
        if let Some(b) = bridge {
            if now_ms.saturating_sub(b.fetched_at_ms) <= QUOTA_STALE_LIMIT_MS {
                return Some(b.clone());
            }
        }
        agy.or(bridge).cloned()
    }
}

/// 将 ISO-8601 UTC / 带偏移时间戳解析为 UTC 毫秒（支持 `Z`、小数秒与 `±HH:MM`）。
pub fn parse_iso8601_utc_ms(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.len() < 19 {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' || (bytes[10] != b'T' && bytes[10] != b't' && bytes[10] != b' ') {
        return None;
    }
    if bytes[13] != b':' || bytes[16] != b':' {
        return None;
    }
    let year: i64 = s[0..4].parse().ok()?;
    let month: u32 = s[5..7].parse().ok()?;
    let day: u32 = s[8..10].parse().ok()?;
    let hour: i64 = s[11..13].parse().ok()?;
    let min: i64 = s[14..16].parse().ok()?;
    let sec: i64 = s[17..19].parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 60 {
        return None;
    }

    let mut rest = &s[19..];
    let mut millis: i64 = 0;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits_end = after_dot
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(after_dot.len());
        let frac = &after_dot[..digits_end];
        if !frac.is_empty() {
            let mut val: i64 = 0;
            for i in 0..3 {
                val *= 10;
                if let Some(b) = frac.as_bytes().get(i) {
                    val += (b - b'0') as i64;
                }
            }
            millis = val;
        }
        rest = &after_dot[digits_end..];
    }

    let tz_offset_secs: i64 = if rest.is_empty() || rest == "Z" || rest == "z" {
        0
    } else if (rest.starts_with('+') || rest.starts_with('-')) && rest.len() >= 5 {
        let sign = if rest.starts_with('-') { -1i64 } else { 1i64 };
        let r = &rest[1..];
        let (th, tm) = if r.len() >= 5 && r.as_bytes()[2] == b':' {
            (r[0..2].parse::<i64>().ok()?, r[3..5].parse::<i64>().ok()?)
        } else if r.len() >= 4 {
            (r[0..2].parse::<i64>().ok()?, r[2..4].parse::<i64>().ok()?)
        } else {
            return None;
        };
        sign * (th * 3600 + tm * 60)
    } else {
        return None;
    };

    let days = days_from_civil(year, month, day);
    let total_secs = days * 86_400 + hour * 3600 + min * 60 + sec - tz_offset_secs;
    Some(total_secs.saturating_mul(1000).saturating_add(millis))
}

/// Howard Hinnant 公历转自 `1970-01-01` 起的整数天数。
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = i64::from(month);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// 格式化额度重置倒计时（如 `4d 22h`、`1h 54m`、`12m`、`满额`）。
pub fn format_reset_countdown(reset_at_ms: Option<i64>, now_ms: i64, remaining_pct: f64) -> String {
    let Some(target) = reset_at_ms else {
        return if remaining_pct >= 99.5 {
            "满额".to_string()
        } else {
            "--".to_string()
        };
    };
    let diff_secs = (target - now_ms) / 1000;
    if diff_secs <= 0 {
        return "即将刷新".to_string();
    }
    let days = diff_secs / 86_400;
    let hours = (diff_secs % 86_400) / 3600;
    let mins = (diff_secs % 3600) / 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {mins}m")
    } else {
        format!("{}m", mins.max(1))
    }
}

/// 格式化快照年龄标签（如 `刚刚`、`2分前`）。
pub fn format_quota_age(fetched_at_ms: i64, now_ms: i64) -> String {
    let secs = now_ms.saturating_sub(fetched_at_ms) / 1000;
    if secs < 45 {
        "刚刚".to_string()
    } else if secs < 3600 {
        format!("{}分前", (secs / 60).max(1))
    } else {
        format!("{}时前", secs / 3600)
    }
}

fn bucket_rank(window: &str) -> u8 {
    match window {
        "5h" => 0,
        "weekly" | "7d" => 1,
        _ => 2,
    }
}

fn canonical_window(raw: &str) -> String {
    let low = raw.trim().to_ascii_lowercase();
    if low.contains("5h") || low.contains("five") || low == "5_hour" {
        "5h".to_string()
    } else if low.contains("week") || low.contains("7d") {
        "weekly".to_string()
    } else if low.is_empty() {
        "quota".to_string()
    } else {
        low
    }
}

fn canonical_group(raw_id: &str, raw_name: &str) -> (String, String, u8) {
    let joined = format!("{} {}", raw_id, raw_name).to_ascii_lowercase();
    if joined.contains("claude") || joined.contains("3p") || joined.contains("gpt") || joined.contains("anthropic") {
        ("claude".to_string(), "Claude / GPT".to_string(), 1)
    } else if joined.contains("gemini") || joined.contains("neon") || joined.contains("helium") {
        ("gemini".to_string(), "Gemini".to_string(), 0)
    } else {
        let label = raw_name.trim();
        let out_label = if label.is_empty() {
            raw_id.trim().to_string()
        } else {
            label.to_string()
        };
        let id = if raw_id.trim().is_empty() {
            out_label.to_ascii_lowercase()
        } else {
            raw_id.trim().to_ascii_lowercase()
        };
        (id, out_label, 2)
    }
}

/// 解析官方 CLI `agy usage --json` 输出。
pub fn parse_agy_usage_json(raw: &str, host: &str, now_ms: i64) -> Option<QuotaSnapshot> {
    let val: Value = serde_json::from_str(raw.trim()).ok()?;
    if val.get("status").and_then(|v| v.as_str()) == Some("ERROR") {
        return None;
    }
    let groups_arr = val
        .get("command")
        .and_then(|c| c.get("data"))
        .and_then(|d| d.get("groups"))
        .and_then(|g| g.as_array())?;

    let mut parsed: Vec<(u8, QuotaGroup)> = Vec::new();
    for g in groups_arr {
        let name = g.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let (gid, glabel, order) = canonical_group("", name);
        let mut buckets = Vec::new();
        if let Some(arr) = g.get("buckets").and_then(|v| v.as_array()) {
            for b in arr {
                let frac = b
                    .get("remaining_fraction")
                    .or_else(|| b.get("remainingFraction"))
                    .and_then(|v| v.as_f64());
                let Some(f) = frac else {
                    continue;
                };
                if !f.is_finite() {
                    continue;
                }
                let pct = (f.clamp(0.0, 1.0) * 1000.0).round() / 10.0;
                let win_hint = b
                    .get("window")
                    .and_then(|v| v.as_str())
                    .or_else(|| b.get("id").and_then(|v| v.as_str()))
                    .unwrap_or("");
                let window = canonical_window(win_hint);
                let reset_at_ms = b
                    .get("reset_time")
                    .or_else(|| b.get("resetTime"))
                    .and_then(|v| v.as_str())
                    .and_then(parse_iso8601_utc_ms);
                buckets.push(QuotaBucket {
                    window,
                    remaining_pct: pct,
                    reset_at_ms,
                });
            }
        }
        if buckets.is_empty() {
            continue;
        }
        buckets.sort_by_key(|b| bucket_rank(&b.window));
        parsed.push((
            order,
            QuotaGroup {
                id: gid,
                label: glabel,
                buckets,
            },
        ));
    }

    if parsed.is_empty() {
        return None;
    }
    parsed.sort_by_key(|(ord, _)| *ord);
    Some(QuotaSnapshot {
        source: "agy".to_string(),
        host: host.to_string(),
        plan: None,
        fetched_at_ms: now_ms,
        groups: parsed.into_iter().map(|(_, g)| g).collect(),
    })
}

/// 解析本地 `antigravity-lan-bridge` `GET /api/v2/quota` 响应。
pub fn parse_lan_bridge_quota_json(raw: &str, now_ms: i64) -> Option<QuotaSnapshot> {
    let val: Value = serde_json::from_str(raw.trim()).ok()?;
    if val.get("ok").and_then(|v| v.as_bool()) == Some(false) {
        return None;
    }
    let groups_arr = val.get("groups").and_then(|g| g.as_array())?;
    let plan = val
        .get("plan")
        .and_then(|p| p.get("planName").or_else(|| p.get("tierName")))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let mut merged: Vec<(u8, QuotaGroup)> = Vec::new();
    for g in groups_arr {
        if g.get("unavailable").and_then(|v| v.as_bool()) == Some(true) {
            continue;
        }
        let raw_id = g.get("id").and_then(|v| v.as_str()).unwrap_or("");
        let raw_label = g
            .get("shortLabel")
            .or_else(|| g.get("label"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let (gid, glabel, order) = canonical_group(raw_id, raw_label);

        let mut buckets: Vec<QuotaBucket> = Vec::new();
        if let Some(arr) = g.get("buckets").and_then(|v| v.as_array()) {
            for b in arr {
                let Some(pct) = b.get("remainingPct").and_then(|v| v.as_f64()) else {
                    continue;
                };
                if !pct.is_finite() {
                    continue;
                }
                let bid = b
                    .get("id")
                    .and_then(|v| v.as_str())
                    .or_else(|| b.get("label").and_then(|v| v.as_str()))
                    .unwrap_or("");
                let window = canonical_window(bid);
                let reset_at_ms = b
                    .get("resetsAt")
                    .and_then(|v| v.as_str())
                    .and_then(parse_iso8601_utc_ms)
                    .or_else(|| {
                        b.get("resetsInSec")
                            .and_then(|v| v.as_i64())
                            .map(|s| now_ms.saturating_add(s.saturating_mul(1000)))
                    });
                buckets.push(QuotaBucket {
                    window,
                    remaining_pct: pct.clamp(0.0, 100.0),
                    reset_at_ms,
                });
            }
        }
        if buckets.is_empty() {
            if let Some(pct) = g.get("remainingPct").and_then(|v| v.as_f64()) {
                if pct.is_finite() {
                    let reset_at_ms = g
                        .get("resetsAt")
                        .and_then(|v| v.as_str())
                        .and_then(parse_iso8601_utc_ms)
                        .or_else(|| {
                            g.get("resetsInSec")
                                .and_then(|v| v.as_i64())
                                .map(|s| now_ms.saturating_add(s.saturating_mul(1000)))
                        });
                    buckets.push(QuotaBucket {
                        window: "5h".to_string(),
                        remaining_pct: pct.clamp(0.0, 100.0),
                        reset_at_ms,
                    });
                }
            }
        }
        if buckets.is_empty() {
            continue;
        }
        buckets.sort_by_key(|b| bucket_rank(&b.window));

        // 若多个细分 Gemini 池映射到同一规范组，保留剩余比例更低（更紧）或窗口更全的一份
        if let Some((_, existing)) = merged.iter_mut().find(|(_, eg)| eg.id == gid) {
            if buckets.len() > existing.buckets.len() {
                existing.buckets = buckets;
            } else {
                for nb in buckets {
                    if let Some(eb) = existing.buckets.iter_mut().find(|b| b.window == nb.window) {
                        if nb.remaining_pct < eb.remaining_pct {
                            *eb = nb;
                        }
                    } else {
                        existing.buckets.push(nb);
                    }
                }
                existing.buckets.sort_by_key(|b| bucket_rank(&b.window));
            }
        } else {
            merged.push((
                order,
                QuotaGroup {
                    id: gid,
                    label: glabel,
                    buckets,
                },
            ));
        }
    }

    if merged.is_empty() {
        return None;
    }
    merged.sort_by_key(|(ord, _)| *ord);
    let fetched_at_ms = val
        .get("fetchedAt")
        .and_then(|v| v.as_str())
        .and_then(parse_iso8601_utc_ms)
        .unwrap_or(now_ms);
    Some(QuotaSnapshot {
        source: "lan-bridge".to_string(),
        host: "local".to_string(),
        plan,
        fetched_at_ms,
        groups: merged.into_iter().map(|(_, g)| g).collect(),
    })
}

/// 查找本机或远端已安装的官方 `agy` CLI 可执行路径。
pub fn find_agy_binary() -> Option<PathBuf> {
    #[cfg(windows)]
    let names = ["agy.exe", "agy.cmd"];
    #[cfg(not(windows))]
    let names = ["agy"];

    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        let home_dir = PathBuf::from(home);
        for sub in [".local/bin", "AppData/Roaming/Antigravity/bin", "bin"] {
            for name in &names {
                let cand = home_dir.join(sub).join(name);
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }

    #[cfg(not(windows))]
    {
        for dir in ["/usr/local/bin", "/usr/bin"] {
            let cand = Path::new(dir).join("agy");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            for name in &names {
                let cand = dir.join(name);
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }
    None
}

/// 调用一次官方 `agy usage --json` 并解析结果（阻塞调用，应在后台线程运行）。
pub fn run_agy_usage_once(host: &str) -> Option<QuotaSnapshot> {
    let bin = find_agy_binary()?;
    let mut cmd = Command::new(&bin);
    cmd.args(["usage", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    parse_agy_usage_json(&text, host, now_ms)
}

/// 发现本地 `antigravity-lan-bridge` 地址：优先使用显式配置，留空时读取其 `data/runtime.json`（仅限回环地址）。
pub fn discover_lan_bridge_url(configured_url: &str) -> Option<String> {
    let trimmed = configured_url.trim().trim_end_matches('/');
    if !trimmed.is_empty() {
        return Some(trimmed.to_string());
    }
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    let rt_path = PathBuf::from(home)
        .join(".gemini")
        .join("config")
        .join("plugins")
        .join("antigravity-lan-bridge")
        .join("data")
        .join("runtime.json");
    parse_lan_bridge_runtime_file(&rt_path)
}

pub fn parse_lan_bridge_runtime_file(path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let port = val.get("port").and_then(|v| v.as_u64())?;
    if port == 0 || port > 65535 {
        return None;
    }
    let base = val
        .get("basePath")
        .and_then(|v| v.as_str())
        .unwrap_or("/")
        .trim()
        .trim_end_matches('/');
    if base.is_empty() || base == "/" {
        Some(format!("http://127.0.0.1:{port}"))
    } else if base.starts_with('/') {
        Some(format!("http://127.0.0.1:{port}{base}"))
    } else {
        Some(format!("http://127.0.0.1:{port}/{base}"))
    }
}

/// 通过 WinHTTP 调用本地 `antigravity-lan-bridge` 的 `/api/v2/quota`（支持 `agy_k_*` 只读 Access Key 自动换取 Session）。
#[cfg(windows)]
pub fn fetch_lan_bridge_quota(
    base_url: &str,
    access_key: &str,
    cached_sid: &mut Option<String>,
    cancel: Option<&ws_plugin_kit::win32::HttpCancel>,
) -> Result<QuotaSnapshot, String> {
    use ws_plugin_kit::win32::WinHttpClient;

    let base = base_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return Err("lan-bridge URL is empty".to_string());
    }
    let key = access_key.trim();
    if key.is_empty() && cached_sid.is_none() {
        return Err("lan-bridge access key not configured".to_string());
    }

    let http = WinHttpClient::new()?;
    let quota_url = format!("{base}/api/v2/quota");

    // 若已有缓存 Session（或传入的直接就是非 `agy_k_` 令牌），先直接试一次 GET
    if cached_sid.is_none() && !key.starts_with("agy_k_") && !key.is_empty() {
        *cached_sid = Some(key.to_string());
    }

    for attempt in 0..2 {
        if cached_sid.is_none() {
            if !key.starts_with("agy_k_") {
                return Err("missing lan-bridge key".to_string());
            }
            let login_url = format!("{base}/remote/login");
            let payload = serde_json::json!({ "mode": "key", "key": key }).to_string();
            let (st, body) = http.request_text(
                "POST",
                &login_url,
                &[("Content-Type", "application/json")],
                Some(payload.as_bytes()),
                5000,
                cancel,
            )?;
            if st != 200 {
                return Err(format!("lan-bridge login HTTP {st}"));
            }
            let v: Value = serde_json::from_str(&body)
                .map_err(|e| format!("lan-bridge login JSON error: {e}"))?;
            let sid = v
                .get("token")
                .and_then(|t| t.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "lan-bridge login missing token".to_string())?;
            *cached_sid = Some(sid);
        }

        let sid = cached_sid.as_deref().unwrap_or("");
        let auth_hdr = format!("Bearer {sid}");
        let (st, body) = http.request_text(
            "GET",
            &quota_url,
            &[("Authorization", auth_hdr.as_str())],
            None,
            6000,
            cancel,
        )?;
        if st == 401 && attempt == 0 && key.starts_with("agy_k_") {
            *cached_sid = None;
            continue;
        }
        if st != 200 {
            return Err(format!("lan-bridge quota HTTP {st}"));
        }
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        return parse_lan_bridge_quota_json(&body, now_ms)
            .ok_or_else(|| "lan-bridge quota payload empty".to_string());
    }
    Err("lan-bridge quota unauthorized".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_iso8601_utc_and_offsets_accurately() {
        // 2026-12-29T03:33:00Z
        let ms = parse_iso8601_utc_ms("2026-12-29T03:33:00Z").unwrap();
        let ms_frac = parse_iso8601_utc_ms("2026-12-29T03:33:00.500Z").unwrap();
        assert_eq!(ms_frac - ms, 500);
        let ms_tz = parse_iso8601_utc_ms("2026-12-29T11:33:00+08:00").unwrap();
        assert_eq!(ms_tz, ms);
        // 2027-01-03T00:29:19Z > 2026-12-29T03:33:00Z by ~4d 20h 56m 19s
        let future = parse_iso8601_utc_ms("2027-01-03T00:29:19Z").unwrap();
        assert_eq!(format_reset_countdown(Some(future), ms, 97.0), "4d 20h");
        assert_eq!(format_reset_countdown(None, ms, 100.0), "满额");
    }

    #[test]
    fn parse_official_agy_usage_json_orders_groups_and_buckets() {
        let sample = r#"{
            "status":"SUCCESS",
            "command":{"name":"usage","data":{"groups":[
                {"name":"Claude and GPT models","buckets":[
                    {"id":"3p-weekly","window":"weekly","remaining_fraction":0.3355,"reset_time":"2027-01-01T00:21:15Z"},
                    {"id":"3p-5h","window":"5h","remaining_fraction":1}
                ]},
                {"name":"Gemini Models","buckets":[
                    {"id":"gemini-weekly","window":"weekly","remaining_fraction":0.9693,"reset_time":"2027-01-03T00:29:19Z"},
                    {"id":"gemini-5h","window":"5h","remaining_fraction":0.8915,"reset_time":"2026-12-29T03:33:00Z"}
                ]}
            ]}}
        }"#;
        let now_ms = parse_iso8601_utc_ms("2026-12-29T01:39:00Z").unwrap();
        let snap = parse_agy_usage_json(sample, "linux-dev", now_ms).expect("parsed");
        assert_eq!(snap.source, "agy");
        assert_eq!(snap.host, "linux-dev");
        assert_eq!(snap.groups.len(), 2);
        assert_eq!(snap.groups[0].id, "gemini");
        assert_eq!(snap.groups[0].label, "Gemini");
        assert_eq!(snap.groups[0].buckets[0].window, "5h");
        assert!((snap.groups[0].buckets[0].remaining_pct - 89.2).abs() < 0.05);
        assert_eq!(snap.groups[0].buckets[1].window, "weekly");
        assert!((snap.groups[0].buckets[1].remaining_pct - 96.9).abs() < 0.05);

        assert_eq!(snap.groups[1].id, "claude");
        assert_eq!(snap.groups[1].label, "Claude / GPT");
        assert_eq!(snap.groups[1].buckets[0].window, "5h");
        assert!((snap.groups[1].buckets[0].remaining_pct - 100.0).abs() < 0.05);
        assert!(snap.groups[1].buckets[0].reset_at_ms.is_none());
        assert_eq!(snap.groups[1].buckets[1].window, "weekly");
        assert!((snap.groups[1].buckets[1].remaining_pct - 33.6).abs() < 0.05);
    }

    #[test]
    fn parse_lan_bridge_quota_json_normalizes_pools() {
        let sample = r#"{
            "ok": true,
            "fetchedAt": "2026-12-29T01:40:00Z",
            "plan": {"tierKey": "ultra", "planName": "Ultra"},
            "groups": [
                {
                    "id": "shared_gemini_main",
                    "shortLabel": "Gemini",
                    "remainingPct": 91.0,
                    "buckets": [
                        {"id": "7d", "remainingPct": 97.0, "resetsAt": "2027-01-03T00:29:19Z"},
                        {"id": "5h", "remainingPct": 91.0, "resetsAt": "2026-12-29T03:33:00Z"}
                    ]
                },
                {
                    "id": "shared_3p_pool",
                    "shortLabel": "Claude/3P",
                    "remainingPct": 34.0,
                    "buckets": [
                        {"id": "7d", "remainingPct": 34.0, "resetsAt": "2027-01-01T00:21:15Z"},
                        {"id": "5h", "remainingPct": 100.0, "resetsAt": null}
                    ]
                }
            ]
        }"#;
        let now_ms = parse_iso8601_utc_ms("2026-12-29T01:40:00Z").unwrap();
        let snap = parse_lan_bridge_quota_json(sample, now_ms).expect("bridge parsed");
        assert_eq!(snap.source, "lan-bridge");
        assert_eq!(snap.plan.as_deref(), Some("Ultra"));
        assert_eq!(snap.groups.len(), 2);
        assert_eq!(snap.groups[0].id, "gemini");
        assert_eq!(snap.groups[0].buckets[0].window, "5h");
        assert_eq!(snap.groups[0].buckets[1].window, "weekly");
        assert_eq!(snap.groups[1].id, "claude");
        assert_eq!(snap.groups[1].buckets[1].remaining_pct, 34.0);
    }

    #[test]
    fn coordinator_prefers_agy_over_lan_bridge_and_falls_back_when_stale() {
        let now = 1_800_000_000_000_i64;
        let make_q = |src: &str, ts: i64, pct: f64| QuotaSnapshot {
            source: src.to_string(),
            host: "h".to_string(),
            plan: None,
            fetched_at_ms: ts,
            groups: vec![QuotaGroup {
                id: "gemini".to_string(),
                label: "Gemini".to_string(),
                buckets: vec![QuotaBucket {
                    window: "5h".to_string(),
                    remaining_pct: pct,
                    reset_at_ms: None,
                }],
            }],
        };

        let mut coord = QuotaCoordinator::default();
        coord.update_lan_bridge(make_q("lan-bridge", now - 10_000, 80.0));
        assert_eq!(coord.effective(now).unwrap().source, "lan-bridge");
        assert!(!coord.has_fresh_agy(now));

        // 即使 lan-bridge 更新时间更近，只要 agy 在新鲜期内就优先用 agy
        coord.update_remote_agy(make_q("agy", now - 60_000, 88.0));
        assert!(coord.has_fresh_remote_agy(now));
        assert_eq!(coord.effective(now).unwrap().source, "agy");

        // 若 agy 过期（> 15 分钟）且 lan-bridge 仍在有效期内，自动平滑回退 lan-bridge
        coord.update_remote_agy(make_q("agy", now - 20 * 60_000, 88.0));
        assert!(!coord.has_fresh_agy(now));
        assert_eq!(coord.effective(now).unwrap().source, "lan-bridge");
    }
}
