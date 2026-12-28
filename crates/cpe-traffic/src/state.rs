//! 插件设置、原子持久化状态、OTP 生命周期与 WinShun `query` 列表构造。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::data::{
    fmt_bytes, fmt_speed, sanitize_ssh_alias, sanitize_url, short_access, short_time, signal_glyph,
    trim_chars, SmsRecord, WidgetOtp, WidgetSummary,
};
use crate::maofan::{HostRange, MaofanSnapshot};

const DEFAULT_OFFICE_SUBNET: &str = "192.168.1.";
const DEFAULT_CPE_URL: &str = crate::data::DEFAULT_CPE_URL;
const DEFAULT_ROUTER_SSH: &str = "";
const DEFAULT_ROUTER_URL: &str = "http://192.168.1.1";

const BOOT_OTP_MAX_AGE_SEC: i64 = 90;
const FUTURE_SKEW_ALLOW_SEC: i64 = 60;
const COPIED_FEEDBACK_SEC: i64 = 3;

/// 任务栏胶囊显示风格。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BarStyle {
    #[default]
    Remain,
    TailRemain,
    RemainSpeed,
}

impl BarStyle {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "tail_remain" | "1" | "余量+尾号" | "尾号+余量" => Self::TailRemain,
            "remain_speed" | "2" | "余量+速率" => Self::RemainSpeed,
            _ => Self::Remain,
        }
    }
}

/// 弹出面板当前标签页。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ActiveTab {
    #[default]
    Overview,
    Hosts,
    Sms,
}

/// 短信列表筛选模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SmsFilter {
    #[default]
    Otp,
    All,
}

/// 从 WinShun `initialize.settings` / `settingsChanged` 解析的插件设置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginSettings {
    pub office_subnet: String,
    pub cpe_url: String,
    pub router_ssh: String,
    pub router_url: String,
    pub mask_phone: bool,
    pub bar_style: BarStyle,
    pub auto_copy_otp: bool,
    pub otp_notify: bool,
    pub otp_ttl_min: u32,
}

impl Default for PluginSettings {
    fn default() -> Self {
        Self {
            office_subnet: DEFAULT_OFFICE_SUBNET.to_string(),
            cpe_url: DEFAULT_CPE_URL.to_string(),
            router_ssh: DEFAULT_ROUTER_SSH.to_string(),
            router_url: DEFAULT_ROUTER_URL.to_string(),
            mask_phone: true,
            bar_style: BarStyle::Remain,
            auto_copy_otp: true,
            otp_notify: true,
            otp_ttl_min: 5,
        }
    }
}

fn value_as_bool(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => n.as_i64().map(|i| i != 0),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Some(true),
            "0" | "false" | "no" | "off" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn value_as_u32(v: &Value) -> Option<u32> {
    match v {
        Value::Number(n) => n.as_u64().map(|u| u as u32).or_else(|| {
            n.as_f64()
                .filter(|f| f.is_finite() && *f >= 0.0)
                .map(|f| f.round() as u32)
        }),
        Value::String(s) => s.trim().parse::<u32>().ok(),
        _ => None,
    }
}

fn lookup<'a>(
    obj: &'a serde_json::Map<String, Value>,
    camel: &str,
    snake: &str,
) -> Option<&'a Value> {
    obj.get(camel).or_else(|| obj.get(snake))
}

impl PluginSettings {
    /// 从 WinShun JSON 设置对象完整构造（缺省字段回退默认值）。
    pub fn from_json_value(value: &Value) -> Self {
        let mut s = Self::default();
        s.update_from_json(value);
        s
    }

    /// 增量应用 `settingsChanged` 参数（兼容 `{ "settings": {...} }` 与裸对象）。
    /// 返回是否影响了网络连接/订阅行为（`officeSubnet` / `cpeUrl` / `maskPhone`）。
    pub fn update_from_json(&mut self, value: &Value) -> bool {
        let root = match value.get("settings").and_then(Value::as_object) {
            Some(inner) => inner,
            None => match value.as_object() {
                Some(obj) => obj,
                None => return false,
            },
        };

        let prev_subnet = self.office_subnet.clone();
        let prev_cpe_url = self.cpe_url.clone();
        let prev_mask = self.mask_phone;

        if let Some(v) = lookup(root, "officeSubnet", "office_subnet").and_then(Value::as_str) {
            self.office_subnet = v.trim().to_string();
        }
        if let Some(v) = lookup(root, "cpeUrl", "cpe_url").and_then(Value::as_str) {
            self.cpe_url = sanitize_url(v, DEFAULT_CPE_URL);
        }
        if let Some(v) = lookup(root, "routerSsh", "router_ssh").and_then(Value::as_str) {
            self.router_ssh = if v.trim().is_empty() {
                String::new()
            } else {
                sanitize_ssh_alias(v, "")
            };
        }
        if let Some(v) = lookup(root, "routerUrl", "router_url").and_then(Value::as_str) {
            self.router_url = sanitize_url(v, DEFAULT_ROUTER_URL);
        }
        if let Some(b) = lookup(root, "maskPhone", "mask_phone").and_then(value_as_bool) {
            self.mask_phone = b;
        }
        if let Some(v) = lookup(root, "barStyle", "bar_style") {
            if let Some(s) = v.as_str() {
                self.bar_style = BarStyle::parse(s);
            } else if let Some(n) = v.as_u64() {
                self.bar_style = BarStyle::parse(&n.to_string());
            }
        }
        if let Some(b) = lookup(root, "autoCopyOtp", "auto_copy_otp").and_then(value_as_bool) {
            self.auto_copy_otp = b;
        }
        if let Some(b) = lookup(root, "otpNotify", "otp_notify").and_then(value_as_bool) {
            self.otp_notify = b;
        }
        if let Some(n) = lookup(root, "otpTtlMin", "otp_ttl_min").and_then(value_as_u32) {
            self.otp_ttl_min = n.clamp(1, 60);
        }

        prev_subnet != self.office_subnet
            || prev_cpe_url != self.cpe_url
            || prev_mask != self.mask_phone
    }

    pub fn otp_ttl_sec(&self) -> i64 {
        (self.otp_ttl_min.clamp(1, 60) as i64) * 60
    }

    pub fn cpe_base_url(&self) -> String {
        sanitize_url(&self.cpe_url, DEFAULT_CPE_URL)
    }

    pub fn router_base_url(&self) -> String {
        sanitize_url(&self.router_url, DEFAULT_ROUTER_URL)
    }

    pub fn ssh_alias(&self) -> String {
        if self.router_ssh.trim().is_empty() {
            String::new()
        } else {
            sanitize_ssh_alias(&self.router_ssh, "")
        }
    }
}

/// 原子持久化至 `data_dir/state.json` 的验证码已读/已收起游标。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PersistedState {
    #[serde(default)]
    pub last_otp_id: i64,
    #[serde(default)]
    pub dismissed_otp_id: i64,
}

impl PersistedState {
    pub fn file_path(data_dir: &Path) -> PathBuf {
        data_dir.join("state.json")
    }

    /// 读取持久化状态；文件不存在或损坏时回退默认值。
    pub fn load(data_dir: &Path) -> Self {
        let path = Self::file_path(data_dir);
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    /// 先写临时文件再 `rename` 替换，保证原子持久化。
    pub fn save(&self, data_dir: &Path) -> Result<(), String> {
        fs::create_dir_all(data_dir).map_err(|e| format!("创建数据目录失败: {e}"))?;
        let target = Self::file_path(data_dir);
        let tmp = data_dir.join("state.json.tmp");
        let bytes =
            serde_json::to_vec_pretty(self).map_err(|e| format!("序列化 state.json 失败: {e}"))?;
        fs::write(&tmp, bytes).map_err(|e| format!("写入 state.json.tmp 失败: {e}"))?;
        if let Err(e) = fs::rename(&tmp, &target) {
            let _ = fs::remove_file(&target);
            fs::rename(&tmp, &target).map_err(|e2| format!("替换 state.json 失败: {e} / {e2}"))?;
        }
        Ok(())
    }
}

/// 收到新验证码时返回给 `main.rs` 的一次性副作用指令。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtpAlert {
    pub id: i64,
    pub code: String,
    pub sender: String,
    pub phone: String,
    pub time: String,
    pub snippet: String,
    pub should_copy: bool,
    pub should_notify: bool,
    pub highlight_until_sec: i64,
}

/// 任务栏胶囊渲染视图模型。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapsuleView {
    pub visible: bool,
    pub text: String,
    pub glyph: u32,
    /// `0xRRGGBB` 强调色；`None` 时跟随系统/主题默认前景。
    pub accent_rgb: Option<u32>,
    pub is_otp: bool,
}

impl CapsuleView {
    pub fn hidden() -> Self {
        Self {
            visible: false,
            text: String::new(),
            glyph: 0xE870,
            accent_rgb: None,
            is_otp: false,
        }
    }
}

/// WinShun `query` 响应条目中的动作定义。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QueryAction {
    pub id: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

/// WinShun `query` 响应条目中的打开动作。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QueryOpen {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// WinShun `query` 列表条目（严格对齐留言板 `#6` 契约）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QueryItem {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub icon: String,
    pub score: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub copy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open: Option<QueryOpen>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<QueryAction>,
    #[serde(default = "default_true")]
    pub valid: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

fn default_true() -> bool {
    true
}

fn glyph_icon(codepoint: u32) -> String {
    format!("glyph:U+{codepoint:04X}")
}

fn act(id: &str, title: &str, key: Option<&str>) -> QueryAction {
    QueryAction {
        id: id.to_string(),
        title: title.to_string(),
        key: key.map(str::to_string),
    }
}

/// 线程安全共享状态句柄。
pub type SharedAppState = Arc<Mutex<AppState>>;

/// 插件核心运行状态。
#[derive(Debug, Clone)]
pub struct AppState {
    pub settings: PluginSettings,
    pub persisted: PersistedState,
    pub data_dir: Option<PathBuf>,
    pub in_office: bool,
    pub initialized: bool,
    pub last_rev: u64,
    pub summary: Option<WidgetSummary>,
    pub maofan: Option<MaofanSnapshot>,
    pub maofan_at_sec: i64,
    pub maofan_busy: bool,
    pub maofan_err: String,
    pub sms_items: Vec<SmsRecord>,
    pub sms_at_sec: i64,
    pub sms_busy: bool,
    pub sms_err: String,
    pub otp_highlight_id: i64,
    pub otp_highlight_code: String,
    pub otp_highlight_until_sec: i64,
    pub active_tab: ActiveTab,
    pub host_range: HostRange,
    pub sms_filter: SmsFilter,
    pub copied_tag: String,
    pub copied_until_sec: i64,
}

impl AppState {
    pub fn new(settings: PluginSettings, data_dir: Option<PathBuf>) -> Self {
        let persisted = data_dir
            .as_deref()
            .map(PersistedState::load)
            .unwrap_or_default();
        Self {
            settings,
            persisted,
            data_dir,
            in_office: false,
            initialized: false,
            last_rev: 0,
            summary: None,
            maofan: None,
            maofan_at_sec: 0,
            maofan_busy: false,
            maofan_err: String::new(),
            sms_items: Vec::new(),
            sms_at_sec: 0,
            sms_busy: false,
            sms_err: String::new(),
            otp_highlight_id: 0,
            otp_highlight_code: String::new(),
            otp_highlight_until_sec: 0,
            active_tab: ActiveTab::Overview,
            host_range: HostRange::Today,
            sms_filter: SmsFilter::Otp,
            copied_tag: String::new(),
            copied_until_sec: 0,
        }
    }

    pub fn into_shared(self) -> SharedAppState {
        Arc::new(Mutex::new(self))
    }

    fn persist(&self) {
        if let Some(dir) = self.data_dir.as_deref() {
            if let Err(e) = self.persisted.save(dir) {
                eprintln!("[cpe-traffic] {e}");
            }
        }
    }

    /// 应用来自 WinShun 的设置更新；若网段/地址/脱敏变化，重置 `last_rev` 并返回 `true`。
    pub fn apply_settings(&mut self, value: &Value) -> bool {
        let net_changed = self.settings.update_from_json(value);
        if net_changed {
            self.last_rev = 0;
        }
        net_changed
    }

    /// 离开办公室网段时清空实时状态并进入休眠。返回状态是否发生改变。
    pub fn enter_offline(&mut self) -> bool {
        if !self.in_office && self.summary.is_none() && self.otp_highlight_id == 0 {
            return false;
        }
        self.in_office = false;
        self.summary = None;
        self.last_rev = 0;
        self.otp_highlight_id = 0;
        self.otp_highlight_code.clear();
        self.otp_highlight_until_sec = 0;
        true
    }

    /// 处理一条新的 `WidgetSummary` 快照，并在满足条件时返回新 OTP 告警指令。
    pub fn apply_summary(&mut self, summary: WidgetSummary, now_sec: i64) -> Option<OtpAlert> {
        self.in_office = true;
        if summary.rev > 0 {
            self.last_rev = summary.rev;
        }

        let mut alert = None;
        if let Some(otp) = summary.latest_otp.as_ref() {
            let code = otp.code.trim();
            if otp.id > 0 && !code.is_empty() {
                if !self.initialized {
                    let age_sec = now_sec - otp.received_at;
                    let is_fresh_boot = otp.received_at > 0
                        && age_sec >= -FUTURE_SKEW_ALLOW_SEC
                        && age_sec <= BOOT_OTP_MAX_AGE_SEC;
                    if otp.id > self.persisted.last_otp_id && is_fresh_boot {
                        alert = Some(self.trigger_new_otp(otp, now_sec));
                    } else if otp.id > self.persisted.last_otp_id {
                        // 重启时仅推进游标，不对历史旧验证码重复弹窗或复制
                        self.persisted.last_otp_id = otp.id;
                        self.persist();
                    }
                } else if otp.id > self.persisted.last_otp_id {
                    alert = Some(self.trigger_new_otp(otp, now_sec));
                }
            }
        }

        self.summary = Some(summary);
        self.initialized = true;
        alert
    }

    fn trigger_new_otp(&mut self, otp: &WidgetOtp, now_sec: i64) -> OtpAlert {
        let code = otp.code.trim().to_string();
        self.persisted.last_otp_id = otp.id;
        self.persist();

        let ttl_sec = self.settings.otp_ttl_sec();
        let cap_sec = ttl_sec.min(300);
        let rx_sec = if otp.received_at > 0 {
            otp.received_at
        } else {
            now_sec
        };
        let remain_sec = (rx_sec + ttl_sec - now_sec).clamp(10, cap_sec);
        let until_sec = now_sec + remain_sec;

        self.otp_highlight_id = otp.id;
        self.otp_highlight_code = code.clone();
        self.otp_highlight_until_sec = until_sec;

        OtpAlert {
            id: otp.id,
            code,
            sender: otp.display_sender().to_string(),
            phone: otp.phone.clone(),
            time: otp.time.clone(),
            snippet: otp.snippet.clone(),
            should_copy: self.settings.auto_copy_otp,
            should_notify: self.settings.otp_notify,
            highlight_until_sec: until_sec,
        }
    }

    /// 概览验证码卡片是否仍应显示：未超 `otp_ttl_min` 且未被手动复制/关闭。
    pub fn is_otp_active(&self, now_sec: i64) -> bool {
        self.active_otp(now_sec).is_some()
    }

    /// 获取当前仍活跃（未过期且未 dismiss）的最新验证码。
    pub fn active_otp(&self, now_sec: i64) -> Option<&WidgetOtp> {
        let otp = self.summary.as_ref()?.latest_otp.as_ref()?;
        if otp.id <= 0 || otp.code.trim().is_empty() {
            return None;
        }
        if otp.id <= self.persisted.dismissed_otp_id {
            return None;
        }
        if otp.received_at <= 0 {
            return None;
        }
        let age_sec = now_sec - otp.received_at;
        if age_sec >= -FUTURE_SKEW_ALLOW_SEC && age_sec <= self.settings.otp_ttl_sec() {
            Some(otp)
        } else {
            None
        }
    }

    /// 任务栏胶囊当前是否处于新 OTP 绿色高亮态。
    pub fn is_otp_highlighted(&self, now_sec: i64) -> bool {
        self.otp_highlight_id > 0
            && !self.otp_highlight_code.is_empty()
            && self.otp_highlight_id > self.persisted.dismissed_otp_id
            && now_sec < self.otp_highlight_until_sec
    }

    /// 若高亮已到期则清理，返回是否发生状态变化。
    pub fn clear_expired_highlight(&mut self, now_sec: i64) -> bool {
        if self.otp_highlight_id > 0 && now_sec >= self.otp_highlight_until_sec {
            self.otp_highlight_id = 0;
            self.otp_highlight_code.clear();
            self.otp_highlight_until_sec = 0;
            true
        } else {
            false
        }
    }

    /// 标记指定验证码已被用户复制/查看，自动从概览和顶栏胶囊收起并持久化。
    pub fn dismiss_otp(&mut self, otp_id: i64) {
        if otp_id > self.persisted.dismissed_otp_id {
            self.persisted.dismissed_otp_id = otp_id;
            self.persist();
        }
        if otp_id > 0 && otp_id >= self.otp_highlight_id {
            self.otp_highlight_id = 0;
            self.otp_highlight_code.clear();
            self.otp_highlight_until_sec = 0;
        }
    }

    /// 设置“已复制”短反馈标签。
    pub fn set_copied(&mut self, tag: impl Into<String>, now_sec: i64) {
        self.copied_tag = tag.into();
        self.copied_until_sec = now_sec + COPIED_FEEDBACK_SEC;
    }

    /// 若短反馈仍有效则返回标签名。
    pub fn active_copied_tag(&self, now_sec: i64) -> Option<&str> {
        if !self.copied_tag.is_empty() && now_sec < self.copied_until_sec {
            Some(&self.copied_tag)
        } else {
            None
        }
    }

    /// 计算任务栏胶囊当前文案、图标与强调色。
    pub fn capsule_view(&self, now_sec: i64) -> CapsuleView {
        if !self.in_office {
            return CapsuleView::hidden();
        }
        let Some(s) = self.summary.as_ref() else {
            return CapsuleView::hidden();
        };

        if self.is_otp_highlighted(now_sec) {
            return CapsuleView {
                visible: true,
                text: self.otp_highlight_code.clone(),
                glyph: 0xE8D7,
                accent_rgb: Some(0x34C759),
                is_otp: true,
            };
        }

        let text = if s.quota_bytes > 0 {
            let rem = fmt_bytes(s.remain_bytes, true);
            match self.settings.bar_style {
                BarStyle::TailRemain if !s.phone_tail.is_empty() => {
                    format!("{} · 余{rem}", s.phone_tail)
                }
                BarStyle::RemainSpeed => format!("余{rem} ↓{}", fmt_speed(s.speed_rx, true)),
                _ => format!("余{rem}"),
            }
        } else if s.today_bytes > 0 {
            format!("今{}", fmt_bytes(s.today_bytes, true))
        } else if s.state == "watching" {
            "5G".to_string()
        } else {
            "CPE".to_string()
        };

        let accent_rgb = if s.quota_exceeded {
            Some(0xFF453A)
        } else if s.reserve_warn || (s.quota_bytes > 0 && s.used_pct >= 85.0) {
            Some(0xFF9F0A)
        } else {
            None
        };

        CapsuleView {
            visible: true,
            text,
            glyph: signal_glyph(&s.signal_level),
            accent_rgb,
            is_otp: false,
        }
    }

    /// 构造 WinShun `cpe` 命令查询结果列表。
    pub fn build_cpe_query(&self, text: &str, now_sec: i64) -> Vec<QueryItem> {
        let q = text.trim().to_ascii_lowercase();
        let cpe_url = self.settings.cpe_base_url();
        let router_url = self.settings.router_base_url();
        let mut items = Vec::new();

        if !self.in_office || self.summary.is_none() {
            items.push(QueryItem {
                id: "cpe-status".to_string(),
                title: if self.in_office {
                    "CPE 数据连接中…".to_string()
                } else {
                    "当前不在目标局域网段（已休眠省流量）".to_string()
                },
                subtitle: format!("CPE: {cpe_url} · 回车刷新或打开面板"),
                icon: glyph_icon(0xE870),
                score: 90,
                copy: None,
                open: Some(QueryOpen {
                    url: Some(cpe_url.clone()),
                    path: None,
                }),
                actions: vec![
                    act("refresh", "立即刷新", Some("Enter")),
                    act("open-cpe", "打开 CPE 后台", Some("Shift+Enter")),
                    act("open-router", "打开路由器后台", None),
                ],
                valid: true,
                data: Some(json!({ "kind": "status", "inOffice": self.in_office })),
            });
            return items;
        }

        let s = self.summary.as_ref().unwrap();

        // 1. 活跃验证码置顶提示
        if let Some(otp) = self.active_otp(now_sec) {
            if q.is_empty()
                || otp.code.to_ascii_lowercase().contains(&q)
                || otp.display_sender().to_ascii_lowercase().contains(&q)
                || "yzm".contains(&q)
                || "验证码".contains(&q)
            {
                items.push(QueryItem {
                    id: format!("otp-{}", otp.id),
                    title: format!("验证码 {}  ·  {}", otp.code, otp.display_sender()),
                    subtitle: format!("{} · Enter 直接复制并收起提醒", short_time(&otp.time)),
                    icon: glyph_icon(0xE8D7),
                    score: 100,
                    copy: Some(otp.code.clone()),
                    open: None,
                    actions: vec![
                        act("default", "复制验证码", Some("Enter")),
                        act("open-panel", "打开验证码面板", Some("Shift+Enter")),
                    ],
                    valid: true,
                    data: Some(json!({ "kind": "otp", "id": otp.id, "code": otp.code })),
                });
            }
        }

        // 2. CPE 概览条目（显示遵循 mask_phone，复制始终取明文）
        let disp_phone = s.display_phone(self.settings.mask_phone);
        let raw_copy_phone = s.copy_phone();
        let phone = if disp_phone.is_empty() {
            "未读取号码"
        } else {
            disp_phone
        };
        let title = if s.quota_bytes > 0 {
            format!(
                "5G CPE 剩余 {}（已用 {:.1}%）",
                fmt_bytes(s.remain_bytes, false),
                s.used_pct
            )
        } else {
            format!("5G CPE 今日已用 {}", fmt_bytes(s.today_bytes, false))
        };
        let mut sub_parts = vec![format!("卡号 {phone}")];
        let badge = s.net_badge();
        if !badge.is_empty() {
            sub_parts.push(badge.clone());
        }
        if s.days_left > 0 {
            sub_parts.push(format!("剩 {} 天", s.days_left));
        }
        sub_parts.push(format!(
            "↓{} ↑{}",
            fmt_speed(s.speed_rx, false),
            fmt_speed(s.speed_tx, false)
        ));

        let overview_match = q.is_empty()
            || title.to_ascii_lowercase().contains(&q)
            || phone.to_ascii_lowercase().contains(&q)
            || s.phone_tail.to_ascii_lowercase().contains(&q)
            || badge.to_ascii_lowercase().contains(&q)
            || "cpe".contains(&q)
            || "5g".contains(&q)
            || "流量".contains(&q);
        if overview_match {
            items.push(QueryItem {
                id: "cpe-overview".to_string(),
                title,
                subtitle: sub_parts.join(" · "),
                icon: glyph_icon(signal_glyph(&s.signal_level)),
                score: 96,
                copy: if raw_copy_phone.is_empty() {
                    None
                } else {
                    Some(raw_copy_phone.to_string())
                },
                open: None,
                actions: vec![
                    act("default", "打开详情面板", Some("Enter")),
                    act("copy-phone", "复制当前卡号", Some("Ctrl+Enter")),
                    act("open-cpe", "打开 CPE 后台", Some("Shift+Enter")),
                    act("refresh", "立即刷新", None),
                ],
                valid: true,
                data: Some(json!({ "kind": "overview", "phone": disp_phone })),
            });
        }

        // 3. 路由器概要与主机流量排行
        if let Some(m) = self.maofan.as_ref() {
            if q.is_empty() || "路由".contains(&q) || "主机".contains(&q) || "router".contains(&q) {
                items.push(QueryItem {
                    id: "maofan-summary".to_string(),
                    title: format!("路由器 · {} 台在线 · {} 连接", m.online, m.conns),
                    subtitle: format!(
                        "CPU {:.0}% · 温度 {:.0}°C · 今日合计 {}",
                        m.cpu,
                        m.temp,
                        fmt_bytes(m.total_bytes(HostRange::Today), false)
                    ),
                    icon: glyph_icon(0xE968),
                    score: 88,
                    copy: None,
                    open: Some(QueryOpen {
                        url: Some(router_url.clone()),
                        path: None,
                    }),
                    actions: vec![
                        act("open-router", "打开路由器后台", Some("Enter")),
                        act("open-hosts", "打开主机面板", Some("Shift+Enter")),
                        act("refresh", "刷新主机", None),
                    ],
                    valid: true,
                    data: Some(json!({ "kind": "maofan-summary" })),
                });
            }

            let limit = if q.is_empty() { 6 } else { 15 };
            let mut matched = 0;
            for h in m.sorted_hosts(HostRange::Today) {
                if !h.online && h.today_bytes() <= 0 {
                    continue;
                }
                if !q.is_empty() {
                    let hit = h.name.to_ascii_lowercase().contains(&q)
                        || h.ip.to_ascii_lowercase().contains(&q)
                        || h.access.to_ascii_lowercase().contains(&q)
                        || "路由".contains(&q);
                    if !hit {
                        continue;
                    }
                }
                let tot = h.today_bytes();
                let state_dot = if h.online { "●" } else { "○" };
                let mut hsub = vec![
                    if h.ip.is_empty() { "-" } else { &h.ip }.to_string(),
                    short_access(&h.access),
                ];
                if h.online && h.conns > 0 {
                    hsub.push(format!("{}连接", h.conns));
                } else if !h.online {
                    hsub.push("离线".to_string());
                }
                if tot > 0 {
                    hsub.push(format!(
                        "↓{} ↑{}",
                        fmt_bytes(h.trx, true),
                        fmt_bytes(h.ttx, true)
                    ));
                }
                items.push(QueryItem {
                    id: format!("host-{}-{}", h.ip, h.name),
                    title: format!("{state_dot} {} · 今日 {}", h.name, fmt_bytes(tot, false)),
                    subtitle: hsub.join(" · "),
                    icon: glyph_icon(crate::data::host_icon_glyph(&h.icon)),
                    score: (82 - matched as i32).max(40),
                    copy: if h.ip.is_empty() {
                        None
                    } else {
                        Some(h.ip.clone())
                    },
                    open: Some(QueryOpen {
                        url: Some(router_url.clone()),
                        path: None,
                    }),
                    actions: vec![
                        act("open-router", "打开路由器后台", Some("Enter")),
                        act("open-hosts", "打开主机面板", Some("Shift+Enter")),
                    ],
                    valid: true,
                    data: Some(json!({ "kind": "host", "ip": h.ip, "name": h.name })),
                });
                matched += 1;
                if matched >= limit {
                    break;
                }
            }
        }

        // 4. 快捷操作
        if q.is_empty() || "刷新".contains(&q) || "后台".contains(&q) || "面板".contains(&q) {
            items.push(QueryItem {
                id: "action-open-cpe".to_string(),
                title: "打开 CPE Monitor 后台".to_string(),
                subtitle: cpe_url.clone(),
                icon: glyph_icon(0xE8A7),
                score: 35,
                copy: None,
                open: Some(QueryOpen {
                    url: Some(cpe_url),
                    path: None,
                }),
                actions: vec![act("open-cpe", "打开", Some("Enter"))],
                valid: true,
                data: Some(json!({ "kind": "open-cpe" })),
            });
            items.push(QueryItem {
                id: "action-refresh".to_string(),
                title: "立即刷新 CPE 与路由器数据".to_string(),
                subtitle: "重新拉取摘要并按需采集路由器主机流量".to_string(),
                icon: glyph_icon(0xE72C),
                score: 30,
                copy: None,
                open: None,
                actions: vec![act("refresh", "立即刷新", Some("Enter"))],
                valid: true,
                data: Some(json!({ "kind": "refresh" })),
            });
        }

        items.sort_by(|a, b| b.score.cmp(&a.score));
        items
    }

    /// 构造 WinShun `yzm` 命令查询结果列表。
    pub fn build_yzm_query(&self, text: &str, now_sec: i64) -> Vec<QueryItem> {
        let q = text.trim().to_ascii_lowercase();
        let cpe_url = self.settings.cpe_base_url();
        let mut items = Vec::new();
        let mut seen_ids = Vec::new();

        // 1. 优先置顶活跃最新 OTP
        if let Some(otp) = self.active_otp(now_sec) {
            let hit = q.is_empty()
                || otp.code.to_ascii_lowercase().contains(&q)
                || otp.display_sender().to_ascii_lowercase().contains(&q)
                || otp.snippet.to_ascii_lowercase().contains(&q)
                || otp.phone.to_ascii_lowercase().contains(&q);
            if hit {
                seen_ids.push(otp.id);
                items.push(QueryItem {
                    id: format!("yzm-{}", otp.id),
                    title: format!("{}  ·  {}（新）", otp.code, otp.display_sender()),
                    subtitle: format!(
                        "{} · {}",
                        short_time(&otp.time),
                        trim_chars(&otp.snippet, 48)
                    ),
                    icon: glyph_icon(0xE8D7),
                    score: 100,
                    copy: Some(otp.code.clone()),
                    open: None,
                    actions: vec![
                        act("default", "复制验证码", Some("Enter")),
                        act("open-panel", "打开验证码面板", Some("Shift+Enter")),
                        act("open-cpe", "打开 CPE 后台", None),
                    ],
                    valid: true,
                    data: Some(json!({ "kind": "otp", "id": otp.id, "code": otp.code })),
                });
            }
        }

        // 2. 缓存的短信列表（验证码优先排序）
        let mut sorted_sms: Vec<&SmsRecord> = self.sms_items.iter().collect();
        sorted_sms.sort_by(|a, b| {
            b.has_otp()
                .cmp(&a.has_otp())
                .then_with(|| b.received_at.cmp(&a.received_at))
                .then_with(|| b.id.cmp(&a.id))
        });

        for (idx, m) in sorted_sms.into_iter().enumerate() {
            if seen_ids.contains(&m.id) {
                continue;
            }
            if !q.is_empty() {
                let hit = m.otp_code.to_ascii_lowercase().contains(&q)
                    || m.display_sender().to_ascii_lowercase().contains(&q)
                    || m.content.to_ascii_lowercase().contains(&q)
                    || m.phone.to_ascii_lowercase().contains(&q);
                if !hit {
                    continue;
                }
            }
            if m.has_otp() {
                let code = m.otp_code.trim().to_string();
                items.push(QueryItem {
                    id: format!("yzm-{}", m.id),
                    title: format!("{}  ·  {}", code, m.display_sender()),
                    subtitle: format!(
                        "{} · {}",
                        short_time(&m.sms_time),
                        trim_chars(&m.content, 48)
                    ),
                    icon: glyph_icon(0xE8D7),
                    score: (94 - idx as i32).max(50),
                    copy: Some(code.clone()),
                    open: None,
                    actions: vec![
                        act("default", "复制验证码", Some("Enter")),
                        act("open-panel", "打开验证码面板", Some("Shift+Enter")),
                        act("open-cpe", "打开 CPE 后台", None),
                    ],
                    valid: true,
                    data: Some(json!({ "kind": "otp", "id": m.id, "code": code })),
                });
                seen_ids.push(m.id);
            } else if !q.is_empty() {
                items.push(QueryItem {
                    id: format!("sms-{}", m.id),
                    title: m.display_sender().to_string(),
                    subtitle: format!(
                        "{} · {}",
                        short_time(&m.sms_time),
                        trim_chars(&m.content, 48)
                    ),
                    icon: glyph_icon(0xE8BD),
                    score: (45 - idx as i32).max(20),
                    copy: Some(m.content.clone()),
                    open: None,
                    actions: vec![act("open-panel", "打开验证码面板", Some("Enter"))],
                    valid: true,
                    data: Some(json!({ "kind": "sms", "id": m.id })),
                });
            }
            if items.len() >= 10 {
                break;
            }
        }

        // 3. 若短信缓存为空但摘要里有最新验证码（即便已超概览 TTL），在 yzm 命令中仍兜底展示
        if items.is_empty() {
            if let Some(otp) = self.summary.as_ref().and_then(|s| s.latest_otp.as_ref()) {
                if !otp.code.trim().is_empty() && !seen_ids.contains(&otp.id) {
                    let hit = q.is_empty()
                        || otp.code.to_ascii_lowercase().contains(&q)
                        || otp.display_sender().to_ascii_lowercase().contains(&q)
                        || otp.snippet.to_ascii_lowercase().contains(&q);
                    if hit {
                        items.push(QueryItem {
                            id: format!("yzm-{}", otp.id),
                            title: format!("{}  ·  {}", otp.code, otp.display_sender()),
                            subtitle: format!(
                                "{} · {}",
                                short_time(&otp.time),
                                trim_chars(&otp.snippet, 48)
                            ),
                            icon: glyph_icon(0xE8D7),
                            score: 80,
                            copy: Some(otp.code.clone()),
                            open: None,
                            actions: vec![
                                act("default", "复制验证码", Some("Enter")),
                                act("open-panel", "打开验证码面板", Some("Shift+Enter")),
                            ],
                            valid: true,
                            data: Some(json!({ "kind": "otp", "id": otp.id, "code": otp.code })),
                        });
                    }
                }
            }
        }

        if items.is_empty() {
            items.push(QueryItem {
                id: "yzm-empty".to_string(),
                title: if !self.in_office {
                    "当前不在目标局域网段".to_string()
                } else if q.is_empty() {
                    "暂无可用短信验证码".to_string()
                } else {
                    format!("未找到匹配“{text}”的验证码")
                },
                subtitle: "回车打开验证码面板或 CPE 后台".to_string(),
                icon: glyph_icon(0xE8D7),
                score: 10,
                copy: None,
                open: Some(QueryOpen {
                    url: Some(cpe_url),
                    path: None,
                }),
                actions: vec![
                    act("open-panel", "打开验证码面板", Some("Enter")),
                    act("open-cpe", "打开 CPE 后台", Some("Shift+Enter")),
                ],
                valid: true,
                data: Some(json!({ "kind": "empty" })),
            });
        }

        items
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::maofan::MaofanHost;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_test_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("cpe_traffic_test_{name}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_summary(rev: u64, otp: Option<WidgetOtp>) -> WidgetSummary {
        WidgetSummary {
            rev,
            state: "watching".to_string(),
            phone: "138****0000".to_string(),
            phone_masked: "138****0000".to_string(),
            phone_tail: "0000".to_string(),
            carrier: "中国电信".to_string(),
            rat: "5G".to_string(),
            band: "n78".to_string(),
            signal_level: "4".to_string(),
            speed_rx: 512 * 1024,
            speed_tx: 64 * 1024,
            today_bytes: 512 * 1024 * 1024,
            quota_bytes: 100 * 1024 * 1024 * 1024,
            used_bytes: 20 * 1024 * 1024 * 1024,
            remain_bytes: 80 * 1024 * 1024 * 1024,
            used_pct: 20.0,
            days_left: 10,
            latest_otp: otp,
            ..Default::default()
        }
    }

    fn make_otp(id: i64, code: &str, received_at: i64) -> WidgetOtp {
        WidgetOtp {
            id,
            sender: "10690000".to_string(),
            phone: "138****0000".to_string(),
            code: code.to_string(),
            time: "2026/12/28 10:00:00".to_string(),
            received_at,
            snippet: format!("【测试平台】验证码 {code}"),
        }
    }

    #[test]
    fn test_settings_parse_camel_and_snake_case() {
        let val = json!({
            "officeSubnet": "10.0.0.",
            "cpeUrl": "http://10.0.0.102:8090/",
            "routerSsh": "openwrt-office",
            "routerUrl": "http://192.168.1.1/",
            "maskPhone": false,
            "barStyle": "tail_remain",
            "autoCopyOtp": false,
            "otpNotify": true,
            "otpTtlMin": 99
        });
        let s = PluginSettings::from_json_value(&val);
        assert_eq!(s.office_subnet, "10.0.0.");
        assert_eq!(s.cpe_base_url(), "http://10.0.0.102:8090");
        assert_eq!(s.router_ssh, "openwrt-office");
        assert!(!s.mask_phone);
        assert_eq!(s.bar_style, BarStyle::TailRemain);
        assert!(!s.auto_copy_otp);
        assert!(s.otp_notify);
        assert_eq!(s.otp_ttl_min, 60);

        let mut s2 = PluginSettings::default();
        assert_eq!(s2.cpe_base_url(), "http://192.168.1.1:8090");
        assert_eq!(s2.ssh_alias(), "");
        assert!(!s2.update_from_json(&json!({"settings": {"bar_style": "remain_speed"}})));
        assert_eq!(s2.bar_style, BarStyle::RemainSpeed);
        assert!(s2.update_from_json(&json!({"settings": {"mask_phone": "0"}})));
        assert!(!s2.mask_phone);
        assert!(!s2.update_from_json(&json!({"settings": {"routerSsh": "openwrt-router"}})));
        assert_eq!(s2.ssh_alias(), "openwrt-router");
        assert!(!s2.update_from_json(&json!({"settings": {"routerSsh": ""}})));
        assert_eq!(s2.ssh_alias(), "");
    }

    #[test]
    fn test_persisted_state_atomic_roundtrip() {
        let dir = temp_test_dir("persist");
        let st = PersistedState {
            last_otp_id: 42,
            dismissed_otp_id: 40,
        };
        st.save(&dir).unwrap();
        let loaded = PersistedState::load(&dir);
        assert_eq!(loaded, st);
        assert!(!dir.join("state.json.tmp").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_otp_restart_does_not_repop_old_code() {
        let dir = temp_test_dir("restart_old");
        let now = 1_800_000_000;
        let mut app = AppState::new(PluginSettings::default(), Some(dir.clone()));

        // 首次启动时收到一条 120 秒前的历史 OTP（>90s），应静默推进游标不弹窗
        let old_otp = make_otp(10, "111222", now - 120);
        let alert = app.apply_summary(make_summary(1, Some(old_otp)), now);
        assert!(alert.is_none());
        assert_eq!(app.persisted.last_otp_id, 10);
        assert!(!app.is_otp_highlighted(now));
        assert!(app.is_otp_active(now));

        // 模拟重启加载同一 data_dir，再次收到 id=10 且仅 10s 前也绝不重复弹窗
        let mut app2 = AppState::new(PluginSettings::default(), Some(dir.clone()));
        let same_otp = make_otp(10, "111222", now - 10);
        assert!(app2
            .apply_summary(make_summary(2, Some(same_otp)), now)
            .is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_otp_fresh_boot_alert_and_ttl_expiry_and_dismiss() {
        let dir = temp_test_dir("fresh_ttl");
        let now = 1_800_000_000;
        let mut app = AppState::new(PluginSettings::default(), Some(dir.clone()));

        // 启动后收到一条 20s 前的新 OTP（<=90s），触发高亮 + 自动复制 + 通知
        let otp = make_otp(20, "654321", now - 20);
        let alert = app.apply_summary(make_summary(1, Some(otp)), now).unwrap();
        assert_eq!(alert.code, "654321");
        assert!(alert.should_copy);
        assert!(alert.should_notify);
        assert!(app.is_otp_active(now));
        assert!(app.is_otp_highlighted(now));

        let cap = app.capsule_view(now);
        assert!(cap.visible);
        assert!(cap.is_otp);
        assert_eq!(cap.text, "654321");
        assert_eq!(cap.accent_rgb, Some(0x34C759));

        // 手动复制后 dismiss -> 立即从概览和顶栏胶囊隐藏，并持久化
        app.dismiss_otp(20);
        assert!(!app.is_otp_active(now));
        assert!(!app.is_otp_highlighted(now));
        let cap_after = app.capsule_view(now);
        assert!(!cap_after.is_otp);
        assert_eq!(cap_after.text, "余80.0G");
        assert_eq!(PersistedState::load(&dir).dismissed_otp_id, 20);

        // 到达新 OTP 后验证 TTL 超期自动隐藏
        let otp2 = make_otp(21, "987654", now + 10);
        assert!(app
            .apply_summary(make_summary(2, Some(otp2)), now + 10)
            .is_some());
        assert!(app.is_otp_active(now + 100));
        assert!(!app.is_otp_active(now + 10 + 301));
        assert!(app.clear_expired_highlight(now + 10 + 301));
        assert!(!app.is_otp_highlighted(now + 10 + 301));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_capsule_styles_and_warning_colors() {
        let now = 1_800_000_000;
        let mut app = AppState::new(PluginSettings::default(), None);
        assert!(!app.capsule_view(now).visible);

        let mut s = make_summary(1, None);
        app.apply_summary(s.clone(), now);
        assert_eq!(app.capsule_view(now).text, "余80.0G");
        assert_eq!(app.capsule_view(now).accent_rgb, None);

        app.settings.bar_style = BarStyle::TailRemain;
        assert_eq!(app.capsule_view(now).text, "0000 · 余80.0G");

        app.settings.bar_style = BarStyle::RemainSpeed;
        assert_eq!(app.capsule_view(now).text, "余80.0G ↓512K");

        s.used_pct = 90.0;
        s.rev = 2;
        app.apply_summary(s.clone(), now);
        assert_eq!(app.capsule_view(now).accent_rgb, Some(0xFF9F0A));

        s.quota_exceeded = true;
        s.rev = 3;
        app.apply_summary(s, now);
        assert_eq!(app.capsule_view(now).accent_rgb, Some(0xFF453A));

        assert!(app.enter_offline());
        assert!(!app.capsule_view(now).visible);
    }

    #[test]
    fn test_winshun_cpe_and_yzm_queries() {
        let now = 1_800_000_000;
        let mut app = AppState::new(PluginSettings::default(), None);
        let otp = make_otp(50, "246810", now - 30);
        app.apply_summary(make_summary(1, Some(otp)), now);
        app.maofan = Some(MaofanSnapshot {
            cpu: 18.0,
            temp: 52.0,
            conns: 80,
            online: 2,
            hosts: vec![
                MaofanHost {
                    name: "laptop-work".to_string(),
                    ip: "192.168.1.100".to_string(),
                    icon: "laptop".to_string(),
                    access: "5 GHz".to_string(),
                    online: true,
                    conns: 20,
                    trx: 900 * 1024 * 1024,
                    ttx: 100 * 1024 * 1024,
                    ..Default::default()
                },
                MaofanHost {
                    name: "phone-test".to_string(),
                    ip: "192.168.1.120".to_string(),
                    icon: "phone".to_string(),
                    access: "2.4 GHz".to_string(),
                    online: true,
                    conns: 5,
                    trx: 100 * 1024 * 1024,
                    ttx: 0,
                    ..Default::default()
                },
            ],
            ..Default::default()
        });
        app.sms_items = vec![
            SmsRecord {
                id: 50,
                sender: "10690000".to_string(),
                phone: "138****0000".to_string(),
                otp_code: "246810".to_string(),
                content: "【测试平台】验证码 246810".to_string(),
                sms_time: "2026/12/28 09:59:30".to_string(),
                received_at: now - 30,
                ..Default::default()
            },
            SmsRecord {
                id: 49,
                sender: "银行提醒".to_string(),
                phone: "138****0000".to_string(),
                otp_code: "135790".to_string(),
                content: "您的验证码为 135790".to_string(),
                sms_time: "2026/12/28 08:10:00".to_string(),
                received_at: now - 6600,
                ..Default::default()
            },
        ];

        // cpe 无过滤查询：OTP 置顶，其次概览，然后主机排行顺序正确
        let cpe_all = app.build_cpe_query("", now);
        assert_eq!(cpe_all[0].id, "otp-50");
        assert_eq!(cpe_all[1].id, "cpe-overview");
        let host_ids: Vec<&str> = cpe_all
            .iter()
            .filter(|i| i.id.starts_with("host-"))
            .map(|i| i.id.as_str())
            .collect();
        assert_eq!(
            host_ids,
            vec![
                "host-192.168.1.100-laptop-work",
                "host-192.168.1.120-phone-test"
            ]
        );

        // cpe 关键词过滤主机
        let cpe_filtered = app.build_cpe_query("laptop", now);
        assert_eq!(cpe_filtered.len(), 1);
        assert_eq!(cpe_filtered[0].id, "host-192.168.1.100-laptop-work");

        // yzm 查询去重且置顶新 OTP
        let yzm_all = app.build_yzm_query("", now);
        assert_eq!(yzm_all.len(), 2);
        assert_eq!(yzm_all[0].id, "yzm-50");
        assert_eq!(yzm_all[0].copy.as_deref(), Some("246810"));
        assert_eq!(yzm_all[1].id, "yzm-49");

        // yzm 按发送方过滤
        let yzm_bank = app.build_yzm_query("银行", now);
        assert_eq!(yzm_bank.len(), 1);
        assert_eq!(yzm_bank[0].id, "yzm-49");
    }

    #[test]
    fn test_query_masks_display_but_copies_plaintext_phone() {
        let now = 1_800_000_000;
        let mut settings = PluginSettings::default();
        settings.mask_phone = true;
        let mut app = AppState::new(settings, None);
        let mut s = make_summary(1, None);
        s.phone = "13800138000".to_string();
        s.phone_masked = "138****8000".to_string();
        s.phone_tail = "8000".to_string();
        app.apply_summary(s, now);

        let items = app.build_cpe_query("", now);
        let ov = items.iter().find(|i| i.id == "cpe-overview").unwrap();
        assert!(ov.subtitle.contains("138****8000"));
        assert!(!ov.subtitle.contains("13800138000"));
        assert_eq!(ov.copy.as_deref(), Some("13800138000"));
        assert_eq!(ov.data.as_ref().unwrap()["phone"], "138****8000");

        app.settings.mask_phone = false;
        let items_plain = app.build_cpe_query("", now);
        let ov_plain = items_plain.iter().find(|i| i.id == "cpe-overview").unwrap();
        assert!(ov_plain.subtitle.contains("13800138000"));
        assert_eq!(ov_plain.copy.as_deref(), Some("13800138000"));
    }
}
