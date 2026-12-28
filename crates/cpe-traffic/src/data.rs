//! `fiberhome-cpe-monitor` 精简接口数据结构与格式化工具。
//!
//! 字段严格对齐已上线的 `fiberhome-cpe-monitor` commit `b825424`:
//! - `GET /api/widget/summary?mask=0|1`
//! - `GET /api/widget/wait?since=<rev>&wait=45&mask=0|1`（无变化返回 204）
//! - `GET /api/sms?filter=otp&page_size=8`

use serde::{Deserialize, Deserializer, Serialize};

fn de_string_or_null<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(d)?.unwrap_or_default())
}

fn de_i64_or_null<'de, D: Deserializer<'de>>(d: D) -> Result<i64, D::Error> {
    Ok(Option::<i64>::deserialize(d)?.unwrap_or(0))
}

fn de_i32_or_null<'de, D: Deserializer<'de>>(d: D) -> Result<i32, D::Error> {
    Ok(Option::<i32>::deserialize(d)?.unwrap_or(0))
}

fn de_u64_or_null<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    Ok(Option::<u64>::deserialize(d)?.unwrap_or(0))
}

fn de_f64_or_null<'de, D: Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
    Ok(Option::<f64>::deserialize(d)?.unwrap_or(0.0))
}

fn de_bool_or_null<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    Ok(Option::<bool>::deserialize(d)?.unwrap_or(false))
}

/// `/api/widget/summary` 与 `/api/widget/wait` 中的 `latest_otp` 字段。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct WidgetOtp {
    #[serde(default, deserialize_with = "de_i64_or_null")]
    pub id: i64,
    #[serde(default, deserialize_with = "de_string_or_null")]
    pub sender: String,
    #[serde(default, deserialize_with = "de_string_or_null")]
    pub phone: String,
    #[serde(default, deserialize_with = "de_string_or_null")]
    pub code: String,
    #[serde(default, deserialize_with = "de_string_or_null")]
    pub time: String,
    #[serde(default, deserialize_with = "de_i64_or_null")]
    pub received_at: i64,
    #[serde(default, deserialize_with = "de_string_or_null")]
    pub snippet: String,
}

impl WidgetOtp {
    /// 返回清洗后的发送方显示名。
    pub fn display_sender(&self) -> &str {
        let s = self.sender.trim();
        if !s.is_empty() {
            return s;
        }
        let p = self.phone.trim();
        if !p.is_empty() {
            return p;
        }
        "CPE 短信"
    }
}

/// `/api/widget/summary` 与 `/api/widget/wait` 响应载荷。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct WidgetSummary {
    #[serde(default, deserialize_with = "de_u64_or_null")]
    pub rev: u64,
    #[serde(default, deserialize_with = "de_string_or_null")]
    pub state: String,
    #[serde(default, deserialize_with = "de_string_or_null")]
    pub last_error: String,
    #[serde(default, deserialize_with = "de_string_or_null")]
    pub phone: String,
    #[serde(default, deserialize_with = "de_string_or_null")]
    pub phone_masked: String,
    #[serde(default, deserialize_with = "de_string_or_null")]
    pub phone_tail: String,
    #[serde(default, deserialize_with = "de_string_or_null")]
    pub alias: String,
    #[serde(default, deserialize_with = "de_string_or_null")]
    pub carrier: String,
    #[serde(default, deserialize_with = "de_string_or_null")]
    pub rat: String,
    #[serde(default, deserialize_with = "de_string_or_null")]
    pub band: String,
    #[serde(default, deserialize_with = "de_string_or_null")]
    pub signal_level: String,
    #[serde(default, deserialize_with = "de_f64_or_null")]
    pub rsrp: f64,
    #[serde(default, deserialize_with = "de_bool_or_null")]
    pub has_rsrp: bool,
    #[serde(default, deserialize_with = "de_f64_or_null")]
    pub sinr: f64,
    #[serde(default, deserialize_with = "de_bool_or_null")]
    pub has_sinr: bool,
    #[serde(default, deserialize_with = "de_i64_or_null")]
    pub speed_rx: i64,
    #[serde(default, deserialize_with = "de_i64_or_null")]
    pub speed_tx: i64,
    #[serde(default, deserialize_with = "de_i64_or_null")]
    pub today_bytes: i64,
    #[serde(default, deserialize_with = "de_i64_or_null")]
    pub quota_bytes: i64,
    #[serde(default, deserialize_with = "de_i64_or_null")]
    pub used_bytes: i64,
    #[serde(default, deserialize_with = "de_i64_or_null")]
    pub remain_bytes: i64,
    #[serde(default, deserialize_with = "de_f64_or_null")]
    pub used_pct: f64,
    #[serde(default, deserialize_with = "de_i32_or_null")]
    pub days_left: i32,
    #[serde(default, deserialize_with = "de_string_or_null")]
    pub next_reset: String,
    #[serde(default, deserialize_with = "de_i64_or_null")]
    pub daily_avg: i64,
    #[serde(default, deserialize_with = "de_bool_or_null")]
    pub reserve_warn: bool,
    #[serde(default, deserialize_with = "de_bool_or_null")]
    pub quota_exceeded: bool,
    #[serde(default)]
    pub latest_otp: Option<WidgetOtp>,
    #[serde(default, deserialize_with = "de_i32_or_null")]
    pub sms_total: i32,
    #[serde(default, deserialize_with = "de_i32_or_null")]
    pub sms_otp_count: i32,
    #[serde(default, deserialize_with = "de_i32_or_null")]
    pub sms_today_otp: i32,
    #[serde(default, deserialize_with = "de_i64_or_null")]
    pub ts: i64,
}

impl WidgetSummary {
    /// 组合运营商 + 制式 + 频段徽章（如 `"中国电信 5G n78"`）。
    pub fn net_badge(&self) -> String {
        let mut parts = Vec::with_capacity(3);
        if !self.carrier.trim().is_empty() {
            parts.push(self.carrier.trim());
        }
        if !self.rat.trim().is_empty() {
            parts.push(self.rat.trim());
        }
        if !self.band.trim().is_empty() {
            parts.push(self.band.trim());
        }
        parts.join(" ")
    }

    /// 组合卡别名 + 射频质量摘要（如 `"测试主卡 · RSRP -85dBm · SINR 18dB"`）。
    pub fn rf_summary(&self) -> String {
        let mut parts = Vec::with_capacity(3);
        if !self.alias.trim().is_empty() {
            parts.push(self.alias.trim().to_string());
        }
        if self.has_rsrp {
            parts.push(format!("RSRP {}dBm", self.rsrp.round() as i64));
        }
        if self.has_sinr {
            parts.push(format!("SINR {}dB", self.sinr.round() as i64));
        }
        parts.join(" · ")
    }

    /// 返回用于界面显示的手机号：`mask=true` 时优先返回脱敏号，否则返回明文号。
    pub fn display_phone(&self, mask: bool) -> &str {
        let raw = self.phone.trim();
        let masked = self.phone_masked.trim();
        if mask {
            if !masked.is_empty() {
                masked
            } else {
                raw
            }
        } else if !raw.is_empty() {
            raw
        } else {
            masked
        }
    }

    /// 返回用于剪贴板复制的手机号：始终优先返回完整未脱敏明文号，兜底脱敏号。
    pub fn copy_phone(&self) -> &str {
        let raw = self.phone.trim();
        if !raw.is_empty() {
            raw
        } else {
            self.phone_masked.trim()
        }
    }

    /// 解析 `/api/widget/summary` 或 `/api/widget/wait` JSON 文本。
    pub fn from_json(raw: &str) -> Result<Self, String> {
        serde_json::from_str(raw.trim()).map_err(|e| format!("解析 CPE 摘要 JSON 失败: {e}"))
    }
}

/// `/api/sms` 单条短信记录（对齐 `internal/store/store.go` 的 `SMSRecord`）。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SmsRecord {
    #[serde(default, deserialize_with = "de_i64_or_null")]
    pub id: i64,
    #[serde(default, deserialize_with = "de_string_or_null")]
    pub fingerprint: String,
    #[serde(default, deserialize_with = "de_string_or_null")]
    pub cpe_id: String,
    #[serde(default, deserialize_with = "de_string_or_null")]
    pub phone: String,
    #[serde(default, deserialize_with = "de_string_or_null")]
    pub sender: String,
    #[serde(default, deserialize_with = "de_string_or_null")]
    pub otp_code: String,
    #[serde(default, deserialize_with = "de_string_or_null")]
    pub content: String,
    #[serde(default, deserialize_with = "de_string_or_null")]
    pub sms_time: String,
    #[serde(default, deserialize_with = "de_i64_or_null")]
    pub received_at: i64,
    #[serde(default, deserialize_with = "de_bool_or_null")]
    pub is_sent: bool,
    #[serde(default, deserialize_with = "de_i32_or_null")]
    pub pushed: i32,
    #[serde(default, deserialize_with = "de_string_or_null")]
    pub push_title: String,
    #[serde(default, deserialize_with = "de_string_or_null")]
    pub push_error: String,
}

impl SmsRecord {
    pub fn has_otp(&self) -> bool {
        !self.otp_code.trim().is_empty()
    }

    pub fn display_sender(&self) -> &str {
        let s = self.sender.trim();
        if !s.is_empty() {
            return s;
        }
        let p = self.phone.trim();
        if !p.is_empty() {
            return p;
        }
        if self.has_otp() {
            "验证码"
        } else {
            "短信通知"
        }
    }
}

/// `/api/sms` 统计字段。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SmsStats {
    #[serde(default, deserialize_with = "de_i32_or_null")]
    pub total: i32,
    #[serde(default, deserialize_with = "de_i32_or_null")]
    pub otp_count: i32,
    #[serde(default, deserialize_with = "de_i32_or_null")]
    pub notice_count: i32,
    #[serde(default, deserialize_with = "de_i32_or_null")]
    pub sent_count: i32,
    #[serde(default, deserialize_with = "de_i32_or_null")]
    pub today_otp: i32,
}

/// `/api/sms` 分页响应载荷。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SmsPageResponse {
    #[serde(default, deserialize_with = "de_bool_or_null")]
    pub ok: bool,
    #[serde(default, deserialize_with = "de_i32_or_null")]
    pub total: i32,
    #[serde(default, deserialize_with = "de_i32_or_null")]
    pub page: i32,
    #[serde(default, deserialize_with = "de_i32_or_null")]
    pub page_size: i32,
    #[serde(default, deserialize_with = "de_i32_or_null")]
    pub total_pages: i32,
    #[serde(default)]
    pub stats: Option<SmsStats>,
    #[serde(default)]
    pub items: Vec<SmsRecord>,
}

impl SmsPageResponse {
    pub fn from_json(raw: &str) -> Result<Self, String> {
        serde_json::from_str(raw.trim()).map_err(|e| format!("解析 SMS 列表 JSON 失败: {e}"))
    }
}

/// `/api/widget/wait` 长轮询结果。
#[derive(Debug, Clone, PartialEq)]
pub enum WaitResult {
    /// 200 OK：状态发生变化，返回最新摘要。
    Changed(WidgetSummary),
    /// 204 No Content：等待窗口内无显著变化（零字节省流量）。
    Unchanged,
}

/// 过滤非法字符并校验 `http://` / `https://` 前缀，去除尾部斜杠。
pub fn sanitize_url(raw: &str, fallback: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| {
            !matches!(
                c,
                '\r' | '\n' | '"' | '\'' | '`' | '\\' | '|' | '&' | ';' | '<' | '>' | '^' | '$'
            )
        })
        .collect();
    let trimmed = cleaned.trim_end_matches('/').trim();
    let rest = if let Some(r) = trimmed.strip_prefix("http://") {
        r
    } else if let Some(r) = trimmed.strip_prefix("https://") {
        r
    } else {
        return fallback.trim_end_matches('/').to_string();
    };
    let host_ok = !rest.is_empty()
        && rest
            .chars()
            .next()
            .map(|c| c.is_ascii_alphanumeric() || c == '[')
            .unwrap_or(false);
    if host_ok {
        trimmed.to_string()
    } else {
        fallback.trim_end_matches('/').to_string()
    }
}

/// 仅保留 SSH 别名安全字符，防止命令注入。
pub fn sanitize_ssh_alias(raw: &str, fallback: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '@' | '-'))
        .collect();
    if cleaned.is_empty() {
        fallback.to_string()
    } else {
        cleaned
    }
}

/// 清洗可安全写入剪贴板的验证码/手机号（拒绝空串）。
pub fn clean_copy_value(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.to_string())
}

/// 默认 CPE Monitor 统一入口（部署在 OpenWrt 路由器上，同接口提供 CPE 与局域网主机流量）。
pub const DEFAULT_CPE_URL: &str = "http://192.168.1.1:8090";

/// 构造 `/api/widget/summary` 请求 URL。
pub fn widget_summary_url(base_url: &str, mask_phone: bool) -> String {
    let base = sanitize_url(base_url, DEFAULT_CPE_URL);
    let mask = if mask_phone { 1 } else { 0 };
    format!("{base}/api/widget/summary?mask={mask}")
}

/// 构造 `/api/widget/wait` 长轮询请求 URL。
pub fn widget_wait_url(base_url: &str, since_rev: u64, wait_sec: u32, mask_phone: bool) -> String {
    let base = sanitize_url(base_url, DEFAULT_CPE_URL);
    let mask = if mask_phone { 1 } else { 0 };
    let wait = wait_sec.clamp(1, 55);
    format!("{base}/api/widget/wait?since={since_rev}&wait={wait}&mask={mask}")
}

/// 构造 `/api/widget/maofan` 路由器主机流量聚合请求 URL。
pub fn widget_maofan_url(base_url: &str) -> String {
    let base = sanitize_url(base_url, DEFAULT_CPE_URL);
    format!("{base}/api/widget/maofan")
}

/// 构造 `/api/sms` 请求 URL。
pub fn sms_list_url(base_url: &str, otp_only: bool, page_size: u32) -> String {
    let base = sanitize_url(base_url, DEFAULT_CPE_URL);
    let size = page_size.clamp(1, 100);
    if otp_only {
        format!("{base}/api/sms?filter=otp&page_size={size}")
    } else {
        format!("{base}/api/sms?page_size={size}")
    }
}

/// 格式化字节数（二进制 1024 进制），与 `deskglaze/plugins/cpe-net/main.js` 保持一致。
pub fn fmt_bytes(bytes: i64, compact: bool) -> String {
    if bytes <= 0 {
        return if compact {
            "0M".to_string()
        } else {
            "0 B".to_string()
        };
    }
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const KB: f64 = 1024.0;
    let v = bytes as f64;
    if v >= GB {
        let g = v / GB;
        if compact {
            if g >= 100.0 {
                format!("{g:.0}G")
            } else {
                format!("{g:.1}G")
            }
        } else if g >= 100.0 {
            format!("{g:.1} GB")
        } else {
            format!("{g:.2} GB")
        }
    } else if v >= MB {
        let m = v / MB;
        if compact {
            if m >= 10.0 {
                format!("{m:.0}M")
            } else {
                format!("{m:.1}M")
            }
        } else if m >= 100.0 {
            format!("{m:.0} MB")
        } else {
            format!("{m:.1} MB")
        }
    } else if v >= KB {
        let k = v / KB;
        if compact {
            format!("{k:.0}K")
        } else {
            format!("{k:.0} KB")
        }
    } else {
        format!("{bytes} B")
    }
}

/// 格式化瞬时速率（B/s），与 `deskglaze/plugins/cpe-net/main.js` 保持一致。
pub fn fmt_speed(bps: i64, compact: bool) -> String {
    if bps < 1024 {
        return if compact {
            "0K".to_string()
        } else if bps > 0 {
            format!("{bps} B/s")
        } else {
            "0 K/s".to_string()
        };
    }
    const MB: f64 = 1024.0 * 1024.0;
    let v = bps as f64;
    if v >= MB {
        let m = v / MB;
        if compact {
            format!("{m:.1}M")
        } else {
            format!("{m:.1} MB/s")
        }
    } else {
        let k = v / 1024.0;
        let suffix = if compact { "K" } else { " KB/s" };
        if k >= 100.0 {
            format!("{k:.0}{suffix}")
        } else {
            format!("{k:.1}{suffix}")
        }
    }
}

/// 精简短信时间，例如 `"2026/12/23 11:08:23"` -> `"12/23 11:08"`。
pub fn short_time(s: &str) -> String {
    let t = s.trim();
    if t.is_empty() {
        return String::new();
    }
    let bytes = t.as_bytes();
    if bytes.len() >= 11 {
        for i in 0..=bytes.len() - 11 {
            let chunk = &bytes[i..i + 11];
            let sep_date = chunk[2] == b'/' || chunk[2] == b'-';
            let ok = chunk[0].is_ascii_digit()
                && chunk[1].is_ascii_digit()
                && sep_date
                && chunk[3].is_ascii_digit()
                && chunk[4].is_ascii_digit()
                && chunk[5] == b' '
                && chunk[6].is_ascii_digit()
                && chunk[7].is_ascii_digit()
                && chunk[8] == b':'
                && chunk[9].is_ascii_digit()
                && chunk[10].is_ascii_digit();
            if ok && !(i > 0 && bytes[i - 1].is_ascii_digit()) {
                let mm = &t[i..i + 2];
                let dd = &t[i + 3..i + 5];
                let hhmm = &t[i + 6..i + 11];
                return format!("{mm}/{dd} {hhmm}");
            }
        }
    }
    t.chars().take(16).collect()
}

/// 精简主机接入方式标签。
pub fn short_access(s: &str) -> String {
    let t = s.trim();
    if t.is_empty() {
        return "未知".to_string();
    }
    if t.contains("5 GHz") || t.contains("5GHz") || t.eq_ignore_ascii_case("5g") {
        return "Wi-Fi 5G".to_string();
    }
    if t.contains("2.4") {
        return "Wi-Fi 2.4G".to_string();
    }
    if t.contains("有线") || t.eq_ignore_ascii_case("wired") || t.eq_ignore_ascii_case("lan") {
        return "有线".to_string();
    }
    t.chars().take(10).collect()
}

/// 折叠空白并按 Unicode 字符数截断，超出部分追加 `…`。
pub fn trim_chars(s: &str, max: usize) -> String {
    let normalized = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if max == 0 {
        return String::new();
    }
    if normalized.chars().count() <= max {
        normalized
    } else {
        let mut out: String = normalized.chars().take(max).collect();
        out.push('…');
        out
    }
}

/// 信号等级对应的 Segoe Fluent Icons 码点。
pub fn signal_glyph(level: &str) -> u32 {
    match level.trim() {
        "3" => 0xE86F,
        "2" => 0xE86E,
        "1" => 0xE86D,
        _ => 0xE870,
    }
}

/// 路由器主机图标名对应的 Segoe Fluent Icons 码点。
pub fn host_icon_glyph(icon: &str) -> u32 {
    match icon.trim().to_ascii_lowercase().as_str() {
        "laptop" => 0xE7F8,
        "phone" => 0xE8EA,
        "desktop" => 0xE977,
        "docker" | "server" => 0xE753,
        "router" => 0xE968,
        "camera" => 0xE722,
        _ => 0xE839,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fmt_bytes_compact_and_full() {
        assert_eq!(fmt_bytes(0, true), "0M");
        assert_eq!(fmt_bytes(-12, true), "0M");
        assert_eq!(fmt_bytes(0, false), "0 B");
        assert_eq!(fmt_bytes(512, false), "512 B");
        assert_eq!(fmt_bytes(512, true), "512 B");
        assert_eq!(fmt_bytes(2048, true), "2K");
        assert_eq!(fmt_bytes(2048, false), "2 KB");
        assert_eq!(fmt_bytes(5 * 1024 * 1024 + 512 * 1024, true), "5.5M");
        assert_eq!(fmt_bytes(42 * 1024 * 1024, true), "42M");
        assert_eq!(fmt_bytes(150 * 1024 * 1024, false), "150 MB");
        assert_eq!(fmt_bytes(25 * 1024 * 1024 + 512 * 1024, false), "25.5 MB");
        let gib = 1024_i64 * 1024 * 1024;
        assert_eq!(fmt_bytes(12 * gib + gib / 2, true), "12.5G");
        assert_eq!(fmt_bytes(120 * gib, true), "120G");
        assert_eq!(fmt_bytes(12 * gib + gib / 2, false), "12.50 GB");
        assert_eq!(fmt_bytes(120 * gib + gib / 2, false), "120.5 GB");
    }

    #[test]
    fn test_fmt_speed_compact_and_full() {
        assert_eq!(fmt_speed(0, true), "0K");
        assert_eq!(fmt_speed(0, false), "0 K/s");
        assert_eq!(fmt_speed(300, false), "300 B/s");
        assert_eq!(fmt_speed(300, true), "0K");
        assert_eq!(fmt_speed(15 * 1024 + 512, true), "15.5K");
        assert_eq!(fmt_speed(150 * 1024, true), "150K");
        assert_eq!(fmt_speed(15 * 1024 + 512, false), "15.5 KB/s");
        assert_eq!(fmt_speed(150 * 1024, false), "150 KB/s");
        assert_eq!(fmt_speed(3 * 1024 * 1024 + 256 * 1024, true), "3.2M");
        assert_eq!(fmt_speed(3 * 1024 * 1024 + 256 * 1024, false), "3.2 MB/s");
    }

    #[test]
    fn test_short_time() {
        assert_eq!(short_time(""), "");
        assert_eq!(short_time("2026/12/23 11:08:23"), "12/23 11:08");
        assert_eq!(short_time("2026-12-23 09:05:00"), "12/23 09:05");
        assert_eq!(short_time("12/23 11:08"), "12/23 11:08");
        assert_eq!(short_time("未知时间"), "未知时间");
        assert_eq!(short_time("2026/12/23T11:08:23+08:00"), "2026/12/23T11:08");
    }

    #[test]
    fn test_short_access() {
        assert_eq!(short_access(""), "未知");
        assert_eq!(short_access("Wi-Fi 5 GHz (CH 36)"), "Wi-Fi 5G");
        assert_eq!(short_access("2.4 GHz"), "Wi-Fi 2.4G");
        assert_eq!(short_access("有线 LAN1"), "有线");
        assert_eq!(short_access("wired"), "有线");
        assert_eq!(short_access("超长未知接入方式名称测试"), "超长未知接入方式名称");
    }

    #[test]
    fn test_trim_chars_utf8() {
        assert_eq!(trim_chars("  hello\n  world\t", 20), "hello world");
        assert_eq!(trim_chars("您的验证码是123456，五分钟内有效", 8), "您的验证码是12…");
        assert_eq!(trim_chars("中文短句", 4), "中文短句");
        assert_eq!(trim_chars("abc", 0), "");
    }

    #[test]
    fn test_sanitize_url_and_alias() {
        assert_eq!(
            sanitize_url("http://10.0.0.10:8090/", "http://fallback"),
            "http://10.0.0.10:8090"
        );
        assert_eq!(
            sanitize_url("https://cpe.example.com/path/", "http://fallback"),
            "https://cpe.example.com/path"
        );
        assert_eq!(
            sanitize_url("javascript:alert(1)", "http://fallback"),
            "http://fallback"
        );
        assert_eq!(
            sanitize_url("http://10.0.0.1:80;rm -rf /", "http://fallback"),
            "http://10.0.0.1:80rm -rf"
        );
        assert_eq!(sanitize_ssh_alias("openwrt-router; whoami", "openwrt-router"), "openwrt-routerwhoami");
        assert_eq!(sanitize_ssh_alias("  !!!  ", "openwrt-router"), "openwrt-router");
        assert_eq!(sanitize_ssh_alias("root@openwrt-router-lan", "openwrt-router"), "root@openwrt-router-lan");
        assert_eq!(
            widget_wait_url("http://192.168.1.1:8090", 42, 45, true),
            "http://192.168.1.1:8090/api/widget/wait?since=42&wait=45&mask=1"
        );
        assert_eq!(
            widget_maofan_url("http://192.168.1.1:8090/"),
            "http://192.168.1.1:8090/api/widget/maofan"
        );
        assert_eq!(
            sms_list_url("http://192.168.1.1:8090", true, 8),
            "http://192.168.1.1:8090/api/sms?filter=otp&page_size=8"
        );
    }

    #[test]
    fn test_deserialize_widget_summary_and_sms_page() {
        let summary_json = r#"{
            "rev": 19,
            "state": "watching",
            "phone": "138****0000",
            "phone_masked": "138****0000",
            "phone_tail": "0000",
            "alias": "测试主卡",
            "carrier": "中国电信",
            "rat": "5G",
            "band": "n78",
            "signal_level": "4",
            "rsrp": -84.5,
            "has_rsrp": true,
            "sinr": 18.2,
            "has_sinr": true,
            "speed_rx": 204800,
            "speed_tx": 10240,
            "today_bytes": 536870912,
            "quota_bytes": 107374182400,
            "used_bytes": 21474836480,
            "remain_bytes": 85899345920,
            "used_pct": 20.0,
            "days_left": 12,
            "next_reset": "01-01",
            "daily_avg": 1073741824,
            "reserve_warn": false,
            "quota_exceeded": false,
            "latest_otp": {
                "id": 101,
                "sender": "10690000",
                "phone": "138****0000",
                "code": "482910",
                "time": "2026/12/28 09:30:00",
                "received_at": 1798421400,
                "snippet": "【测试平台】验证码 482910"
            },
            "sms_total": 12,
            "sms_otp_count": 5,
            "sms_today_otp": 1,
            "ts": 1798421450
        }"#;
        let s = WidgetSummary::from_json(summary_json).unwrap();
        assert_eq!(s.rev, 19);
        assert_eq!(s.phone_tail, "0000");
        assert_eq!(s.net_badge(), "中国电信 5G n78");
        assert_eq!(s.rf_summary(), "测试主卡 · RSRP -85dBm · SINR 18dB");
        assert_eq!(s.latest_otp.as_ref().unwrap().code, "482910");

        let sms_json = r#"{
            "ok": true,
            "total": 1,
            "page": 1,
            "page_size": 8,
            "total_pages": 1,
            "stats": {
                "total": 12,
                "otp_count": 5,
                "notice_count": 7,
                "sent_count": 0,
                "today_otp": 1
            },
            "items": [
                {
                    "id": 101,
                    "fingerprint": "fp-1",
                    "cpe_id": "cpe-1",
                    "phone": "138****0000",
                    "sender": "10690000",
                    "otp_code": "482910",
                    "content": "【测试平台】您的验证码是 482910",
                    "sms_time": "2026/12/28 09:30:00",
                    "received_at": 1798421400,
                    "is_sent": false,
                    "pushed": 1,
                    "push_title": "",
                    "push_error": ""
                }
            ]
        }"#;
        let page = SmsPageResponse::from_json(sms_json).unwrap();
        assert!(page.ok);
        assert_eq!(page.items.len(), 1);
        assert!(page.items[0].has_otp());
        assert_eq!(page.items[0].otp_code, "482910");
        assert_eq!(page.stats.unwrap().today_otp, 1);
    }

    #[test]
    fn test_deserialize_null_fields_tolerant() {
        let minimal = r#"{"rev": 2, "state": "idle", "latest_otp": null, "phone": null}"#;
        let s = WidgetSummary::from_json(minimal).unwrap();
        assert_eq!(s.rev, 2);
        assert!(s.latest_otp.is_none());
        assert_eq!(s.phone, "");
    }

    #[test]
    fn test_display_phone_and_copy_phone() {
        let s = WidgetSummary {
            phone: "13800138000".to_string(),
            phone_masked: "138****8000".to_string(),
            ..Default::default()
        };
        assert_eq!(s.display_phone(true), "138****8000");
        assert_eq!(s.display_phone(false), "13800138000");
        assert_eq!(s.copy_phone(), "13800138000");

        let only_masked = WidgetSummary {
            phone: String::new(),
            phone_masked: "138****8000".to_string(),
            ..Default::default()
        };
        assert_eq!(only_masked.display_phone(false), "138****8000");
        assert_eq!(only_masked.copy_phone(), "138****8000");
    }
}
