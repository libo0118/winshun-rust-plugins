//! 上游同源模型价格表（1:1 移植自 `zoefix/agent-speed` `AgentSpeed.Core/Pricing` 与 `PriceTableSync.cs`，MIT）。
//!
//! 单一权威源：
//! - 编译内嵌快照：`assets/prices-schema-2.json`（离线兜底）
//! - 线上每日同源更新：
//!   1. `https://raw.githubusercontent.com/zoefix/agent-speed/main/spec/assets/prices-schema-2.json`
//!   2. `https://cdn.jsdelivr.net/gh/zoefix/agent-speed@main/spec/assets/prices-schema-2.json`
//!
//! 特点：
//! - 完整支持 schema 1/2：`aliases`、`normalize` 全部步骤（custom/route/bedrock/vertex/free/variant/rewrite/speed/date/modifier/dotHyphen）、
//!   `periods` 分时段调价、`tiers` 长上下文阶梯价、`offPeak` 谷时折扣、`fast`/`ultrafast` 速率档、`unknown` 规则、
//!   以及整数 pico-USD -> micro-USD（四舍五入 half-up）防浮点累计误差。
//! - 零外部新增依赖，后台 24h 同步直接使用 `ws_plugin_kit::win32::WinHttpClient`。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use ws_plugin_kit::win32::{HttpCancel, WinHttpClient};

/// 编译内嵌的同源价格表快照（`spec/assets/prices-schema-2.json`）。
pub const BUNDLED_PRICES_JSON: &str = include_str!("../assets/prices-schema-2.json");

/// 本构建支持的最高价格表 schema 版本。
pub const SUPPORTED_SCHEMA: i64 = 2;

/// 下载与解析的最大字节数（1 MiB）。
pub const MAX_TABLE_BYTES: usize = 1 << 20;

/// 单类 token 计费上限（保持 pico-USD 求和在 i64 安全范围内）。
pub const MAX_CLASS_TOKENS: u64 = 100_000_000;

/// 线上同源更新 URL（主源 GitHub Raw，回退 jsDelivr CDN）。
pub const SYNC_URLS: [&str; 2] = [
    "https://raw.githubusercontent.com/zoefix/agent-speed/main/spec/assets/prices-schema-2.json",
    "https://cdn.jsdelivr.net/gh/zoefix/agent-speed@main/spec/assets/prices-schema-2.json",
];

/// 上游价格表源码页 URL。
pub const SOURCE_PAGE_URL: &str =
    "https://github.com/zoefix/agent-speed/blob/main/spec/assets/prices-schema-2.json";

/// 每日同步间隔（24 小时）。
pub const SYNC_INTERVAL_MS: u64 = 24 * 60 * 60 * 1000;

/// 同步失败重试间隔（1 小时）。
pub const SYNC_RETRY_DELAY_MS: u64 = 60 * 60 * 1000;

/// 模型解析缓存上限（与上游一致）。
const RESOLVER_CACHE_LIMIT: usize = 4096;

/// Factory Droid 自定义模型前缀。
const CUSTOM_PREFIX: &str = "custom:";

const MS_PER_DAY: i64 = 86_400_000;

/// 返回当前 Unix UTC 毫秒时间戳。
pub fn now_utc_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 一组单价（单位：整数 micro-USD / 百万 tokens = pico-USD / token）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PriceSet {
    pub input: i64,
    pub cached_input: i64,
    pub cache_write: i64,
    pub cache_write_1h: i64,
    pub output: i64,
}

/// 长上下文阶梯价：当总 `input`（含缓存读写）严格大于 `above` 时整次响应套用此价。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PriceTier {
    pub above: i64,
    pub prices: PriceSet,
}

/// 基础价格 + 可选长上下文阶梯价。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TieredPrices {
    pub prices: PriceSet,
    pub tiers: Vec<PriceTier>,
}

impl TieredPrices {
    /// 选择适合 `input_tokens` 的单价集合及命中的阶梯索引（`None` 表示基础价）。
    pub fn select(&self, input_tokens: i64) -> (PriceSet, Option<usize>) {
        let mut chosen = self.prices;
        let mut idx = None;
        for (i, tier) in self.tiers.iter().enumerate() {
            if input_tokens > tier.above {
                chosen = tier.prices;
                idx = Some(i);
            }
        }
        (chosen, idx)
    }
}

/// DeepSeek 风格谷时定价规则（UTC 窗口 `[start, end)` 分钟 + ISO 工作日 + 特殊全天谷日）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OffPeakRule {
    pub peak_windows: Vec<(i32, i32)>,
    pub peak_weekdays: HashSet<i32>,
    pub off_peak_dates: HashSet<String>,
    pub pricing: TieredPrices,
}

impl OffPeakRule {
    pub fn is_off_peak(&self, ms: i64) -> bool {
        let day = UtcDay::new(ms);
        if self.off_peak_dates.contains(&day.label())
            || !self.peak_weekdays.contains(&day.iso_weekday())
        {
            return true;
        }
        let minute = day.minute_of_day();
        for &(start, end) in &self.peak_windows {
            if start <= minute && minute < end {
                return false;
            }
        }
        true
    }
}

/// 一个模型（或某个历史时期）的价格定义。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelPricing {
    pub base: TieredPrices,
    pub off_peak: Option<OffPeakRule>,
}

/// 在 `[from_ms, to_ms)` 期间生效的价格覆盖。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PricePeriod {
    pub from_ms: Option<i64>,
    pub to_ms: Option<i64>,
    pub pricing: ModelPricing,
}

impl PricePeriod {
    pub fn covers(&self, ms: i64) -> bool {
        self.from_ms.is_none_or(|f| f <= ms) && self.to_ms.is_none_or(|t| ms < t)
    }

    fn covering(periods: &[PricePeriod], ms: i64) -> Option<&PricePeriod> {
        periods.iter().find(|p| p.covers(ms))
    }
}

/// 速度档位（标准 / fast / ultrafast）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SpeedMode {
    #[default]
    Standard,
    Fast,
    Ultrafast,
}

impl SpeedMode {
    pub fn key(self) -> &'static str {
        match self {
            SpeedMode::Standard => "",
            SpeedMode::Fast => "fast",
            SpeedMode::Ultrafast => "ultrafast",
        }
    }
}

/// 某个速度档位的价格定义与历史时期。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModePricing {
    pub base: TieredPrices,
    pub periods: Vec<PricePeriod>,
}

impl ModePricing {
    pub fn at(&self, end_ms: Option<i64>) -> &TieredPrices {
        if let Some(ms) = end_ms {
            if let Some(period) = PricePeriod::covering(&self.periods, ms) {
                return &period.pricing.base;
            }
        }
        &self.base
    }
}

/// 价格表中的单条模型记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriceModel {
    pub id: String,
    pub provider: String,
    pub name: String,
    pub status: String,
    pub is_free: bool,
    pub pricing: Option<ModelPricing>,
    pub periods: Vec<PricePeriod>,
    pub fast: Option<ModePricing>,
    pub ultrafast: Option<ModePricing>,
    pub aliases: Vec<String>,
    pub source: String,
    pub checked: String,
    pub note: Option<String>,
}

impl PriceModel {
    pub fn prices_in(&self, mode: SpeedMode) -> Option<&ModePricing> {
        match mode {
            SpeedMode::Fast => self.fast.as_ref(),
            SpeedMode::Ultrafast => self.ultrafast.as_ref(),
            SpeedMode::Standard => None,
        }
    }

    pub fn pricing_for(&self, end_ms: Option<i64>, mode: SpeedMode) -> Option<&TieredPrices> {
        if mode != SpeedMode::Standard {
            return self.prices_in(mode).map(|mp| mp.at(end_ms));
        }
        let mut applied = self.pricing.as_ref()?;
        if let Some(at) = end_ms {
            if let Some(period) = PricePeriod::covering(&self.periods, at) {
                applied = &period.pricing;
            }
            if let Some(rule) = applied.off_peak.as_ref() {
                if rule.is_off_peak(at) {
                    return Some(&rule.pricing);
                }
            }
        }
        Some(&applied.base)
    }
}

/// 模型规范化规则集合（来自 JSON `normalize` 字段）。
#[derive(Debug, Clone, Default)]
pub struct PriceNormalization {
    pub free_providers: Vec<String>,
    pub cloud_suffixes: Vec<String>,
    pub bedrock_regions: Vec<String>,
    pub bedrock_vendors: Vec<String>,
    pub free_suffixes: Vec<String>,
    pub variant_suffixes: Vec<String>,
    pub fast_suffixes: Vec<String>,
    pub ultrafast_suffixes: Vec<String>,
    pub rewrites: Vec<(String, String)>,
    pub date_suffix_prefixes: Vec<String>,
    pub modifier_suffixes: Vec<(String, Vec<String>)>,
    pub dot_hyphen_prefixes: Vec<String>,
}

/// 明确已知无公开单价的模型规则。
#[derive(Debug, Clone)]
pub struct UnknownModelRule {
    pub is_prefix: bool,
    pub value: String,
    pub reason: String,
}

/// 价格表自带的自检用例。
#[derive(Debug, Clone)]
pub struct PriceTableTest {
    pub model: Option<String>,
    pub provider: Option<String>,
    pub expect: String,
}

/// 计费 token 分类（严格对齐上游 `TokenCounts`）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenCounts {
    /// 总输入 token（含 `cached_input` 与 `cache_write_input`）。
    pub input: u64,
    /// 缓存读取 token。
    pub cached_input: u64,
    /// 缓存写入 token（含 1h 写入）。
    pub cache_write_input: u64,
    /// 1h 缓存写入 token（`cache_write_input` 的子集）。
    pub cache_write_1h_input: u64,
    /// 总输出 token（含思考 token）。
    pub output: u64,
}

impl TokenCounts {
    /// 从 `(uncached_input, cached_input, output)` 构造，自动合并总 `input`。
    pub fn from_split(uncached_input: u64, cached_input: u64, output: u64) -> Self {
        Self {
            input: uncached_input.saturating_add(cached_input),
            cached_input,
            cache_write_input: 0,
            cache_write_1h_input: 0,
            output,
        }
    }
}

/// 精确整数 pico-USD 计算，返回 `(pico_usd, tier_index)`。
pub fn response_pico_usd(tokens: TokenCounts, pricing: &TieredPrices) -> (i128, Option<usize>) {
    let (prices, tier) = pricing.select(tokens.input.min(i64::MAX as u64) as i64);
    let write = tokens.cache_write_input;
    let write_1h = tokens.cache_write_1h_input.min(write);
    let cached = tokens.cached_input;
    let uncached = tokens.input.saturating_sub(cached).saturating_sub(write);
    let clamp = |v: u64| v.min(MAX_CLASS_TOKENS) as i128;
    let pico = clamp(uncached) * (prices.input as i128)
        + clamp(cached) * (prices.cached_input as i128)
        + clamp(write.saturating_sub(write_1h)) * (prices.cache_write as i128)
        + clamp(write_1h) * (prices.cache_write_1h as i128)
        + clamp(tokens.output) * (prices.output as i128);
    (pico, tier)
}

/// `pico-USD` -> `micro-USD`（非负整数，half-up 四舍五入）。
pub fn pico_to_micro_usd(pico: i128) -> u64 {
    ((pico.max(0) + 500_000) / 1_000_000) as u64
}

/// 模型解析结果类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolutionKind {
    Priced,
    Free,
    Unknown,
}

/// 模型解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelResolution {
    pub kind: ResolutionKind,
    pub index: Option<usize>,
    pub mode: SpeedMode,
    pub reason: Option<String>,
}

impl ModelResolution {
    fn free(index: Option<usize>) -> Self {
        Self {
            kind: ResolutionKind::Free,
            index,
            mode: SpeedMode::Standard,
            reason: None,
        }
    }

    fn unknown(reason: impl Into<String>) -> Self {
        Self {
            kind: ResolutionKind::Unknown,
            index: None,
            mode: SpeedMode::Standard,
            reason: Some(reason.into()),
        }
    }

    pub fn mode_for(&self, fast: bool) -> SpeedMode {
        if self.mode == SpeedMode::Standard && fast {
            SpeedMode::Fast
        } else {
            self.mode
        }
    }
}

/// UTC 日历工具（纯整数算术，与上游 `UtcDay.cs` 1:1 一致）。
#[derive(Debug, Clone, Copy)]
struct UtcDay {
    days_since_epoch: i64,
    ms_of_day: i64,
}

impl UtcDay {
    fn new(ms: i64) -> Self {
        let mut days = ms / MS_PER_DAY;
        let mut rest = ms % MS_PER_DAY;
        if rest < 0 {
            days -= 1;
            rest += MS_PER_DAY;
        }
        Self {
            days_since_epoch: days,
            ms_of_day: rest,
        }
    }

    fn minute_of_day(self) -> i32 {
        (self.ms_of_day / 60_000) as i32
    }

    /// ISO 星期：1 = 周一 .. 7 = 周日（1970-01-01 为周四）。
    fn iso_weekday(self) -> i32 {
        let mut offset = (self.days_since_epoch + 3) % 7;
        if offset < 0 {
            offset += 7;
        }
        (offset + 1) as i32
    }

    fn label(self) -> String {
        let z = self.days_since_epoch + 719_468;
        let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = doy - (153 * mp + 2) / 5 + 1;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = yoe + era * 400 + if month <= 2 { 1 } else { 0 };
        format!("{year:04}-{month:02}-{day:02}")
    }
}

/// 解析 `YYYY-MM-DD`（00:00 UTC）或 `YYYY-MM-DDTHH:MMZ` 为 Unix UTC 毫秒时间戳。
pub fn parse_utc_instant_ms(text: &str) -> Option<i64> {
    let b = text.as_bytes();
    if (b.len() != 10 && b.len() != 17) || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let num = |start: usize, len: usize| -> Option<i64> {
        let mut val = 0_i64;
        for &ch in &b[start..start + len] {
            if !ch.is_ascii_digit() {
                return None;
            }
            val = val * 10 + (ch - b'0') as i64;
        }
        Some(val)
    };
    let year = num(0, 4)?;
    let month = num(5, 2)?;
    let day = num(8, 2)?;
    if !(1..=12).contains(&month) || year < 1 {
        return None;
    }
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let lengths = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if day < 1 || day > lengths[(month - 1) as usize] {
        return None;
    }
    let mut minutes = 0_i64;
    if b.len() == 17 {
        if b[10] != b'T' || b[13] != b':' || b[16] != b'Z' {
            return None;
        }
        let hour = num(11, 2)?;
        let minute = num(14, 2)?;
        if hour >= 24 || minute >= 60 {
            return None;
        }
        minutes = hour * 60 + minute;
    }
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * MS_PER_DAY + minutes * 60_000)
}

/// 1:1 移植的 `ModelResolver`（线程安全带 4096 条缓存）。
pub struct ModelResolver {
    normalize: PriceNormalization,
    by_key: HashMap<String, usize>,
    unknown_exact: HashMap<String, String>,
    unknown_prefixes: Vec<(String, String)>,
    cache: Mutex<HashMap<(Option<String>, Option<String>), ModelResolution>>,
}

impl ModelResolver {
    fn new(
        normalize: PriceNormalization,
        models: &[PriceModel],
        unknown: &[UnknownModelRule],
    ) -> Self {
        let mut by_key = HashMap::new();
        for (i, m) in models.iter().enumerate() {
            by_key.insert(m.id.clone(), i);
            for alias in &m.aliases {
                by_key.insert(alias.clone(), i);
            }
        }
        let mut unknown_exact = HashMap::new();
        let mut unknown_prefixes = Vec::new();
        for rule in unknown {
            if rule.is_prefix {
                unknown_prefixes.push((rule.value.clone(), rule.reason.clone()));
            } else {
                unknown_exact.insert(rule.value.clone(), rule.reason.clone());
            }
        }
        Self {
            normalize,
            by_key,
            unknown_exact,
            unknown_prefixes,
            cache: Mutex::new(HashMap::new()),
        }
    }

    pub fn is_local_provider(&self, model: Option<&str>, provider: Option<&str>) -> bool {
        let Some(prov) = provider else {
            return false;
        };
        let prov_norm = py_lower(py_strip(prov));
        if !self.normalize.free_providers.iter().any(|p| p == &prov_norm) {
            return false;
        }
        if let Some(m) = model {
            let m_norm = py_lower(py_strip(m));
            if self
                .normalize
                .cloud_suffixes
                .iter()
                .any(|s| m_norm.ends_with(s))
            {
                return false;
            }
        }
        true
    }

    pub fn resolve(
        &self,
        model: Option<&str>,
        provider: Option<&str>,
        models: &[PriceModel],
    ) -> ModelResolution {
        let key = (provider.map(str::to_string), model.map(str::to_string));
        if let Ok(guard) = self.cache.lock() {
            if let Some(hit) = guard.get(&key) {
                return hit.clone();
            }
        }
        let result = self.compute(model, provider, models);
        if let Ok(mut guard) = self.cache.lock() {
            if guard.len() >= RESOLVER_CACHE_LIMIT {
                guard.clear();
            }
            guard.insert(key, result.clone());
        }
        result
    }

    fn compute(
        &self,
        model: Option<&str>,
        provider: Option<&str>,
        models: &[PriceModel],
    ) -> ModelResolution {
        if self.is_local_provider(model, provider) {
            return ModelResolution::free(None);
        }
        let Some(raw) = model else {
            return ModelResolution::unknown("no model");
        };
        if py_strip(raw).is_empty() {
            return ModelResolution::unknown("no model");
        }

        let mut seen = HashSet::new();
        for (cand_opt, mode) in self.candidates(raw) {
            let Some(cand) = cand_opt else {
                return ModelResolution::free(None);
            };
            if cand.is_empty() || !seen.insert((cand.clone(), mode)) {
                continue;
            }
            if let Some(res) = self.lookup(&cand, mode, models) {
                return res;
            }
        }
        ModelResolution::unknown("not in table")
    }

    fn lookup(
        &self,
        key: &str,
        mode: SpeedMode,
        models: &[PriceModel],
    ) -> Option<ModelResolution> {
        if let Some(&idx) = self.by_key.get(key) {
            if models[idx].is_free {
                return Some(ModelResolution::free(Some(idx)));
            }
            if mode != SpeedMode::Standard && models[idx].prices_in(mode).is_none() {
                return Some(ModelResolution {
                    kind: ResolutionKind::Unknown,
                    index: Some(idx),
                    mode,
                    reason: Some(format!("no {}-mode price", mode.key())),
                });
            }
            return Some(ModelResolution {
                kind: ResolutionKind::Priced,
                index: Some(idx),
                mode,
                reason: None,
            });
        }
        if let Some(reason) = self.unknown_exact.get(key) {
            return Some(ModelResolution::unknown(reason.clone()));
        }
        for (prefix, reason) in &self.unknown_prefixes {
            if key.starts_with(prefix) {
                return Some(ModelResolution::unknown(reason.clone()));
            }
        }
        None
    }

    fn candidates(&self, model: &str) -> Vec<(Option<String>, SpeedMode)> {
        let n = &self.normalize;
        let mut out = Vec::with_capacity(8);
        let mut k = exact_key(model);
        out.push((Some(k.clone()), SpeedMode::Standard));

        if k.starts_with(CUSTOM_PREFIX) {
            k = custom_key(&k);
            out.push((Some(k.clone()), SpeedMode::Standard));
        }

        if let Some(slash) = k.rfind('/') {
            k = k[slash + 1..].to_string();
            out.push((Some(k.clone()), SpeedMode::Standard));
        }

        for region in &n.bedrock_regions {
            if let Some(rest) = k.strip_prefix(region.as_str()).and_then(|s| s.strip_prefix('.')) {
                if n.bedrock_vendors
                    .iter()
                    .any(|v| rest.starts_with(v.as_str()) && rest.as_bytes().get(v.len()) == Some(&b'.'))
                {
                    k = rest.to_string();
                    break;
                }
            }
        }

        for vendor in &n.bedrock_vendors {
            if let Some(rest) = k.strip_prefix(vendor.as_str()).and_then(|s| s.strip_prefix('.')) {
                k = remove_bedrock_version(rest);
                break;
            }
        }

        k = remove_vertex_tag(&vertex_date(&k));
        out.push((Some(k.clone()), SpeedMode::Standard));

        for suffix in &n.free_suffixes {
            if k.len() > suffix.len() && k.ends_with(suffix.as_str()) {
                out.push((None, SpeedMode::Standard));
                return out;
            }
        }

        let mut stripped = true;
        while stripped {
            stripped = false;
            for suffix in &n.variant_suffixes {
                if k.len() > suffix.len() && k.ends_with(suffix.as_str()) {
                    let new_len = k.len() - suffix.len();
                    k.truncate(new_len);
                    stripped = true;
                }
            }
        }
        out.push((Some(k.clone()), SpeedMode::Standard));

        for (prefix, to) in &n.rewrites {
            if let Some(rest) = k.strip_prefix(prefix.as_str()) {
                k = format!("{to}{rest}");
                break;
            }
        }
        out.push((Some(k.clone()), SpeedMode::Standard));

        let mut mode = SpeedMode::Standard;
        if let Some(fast) = without_suffix(&k, &n.fast_suffixes) {
            k = fast;
            mode = SpeedMode::Fast;
        } else if let Some(ultra) = without_suffix(&k, &n.ultrafast_suffixes) {
            k = ultra;
            mode = SpeedMode::Ultrafast;
        }
        if mode != SpeedMode::Standard {
            out.push((Some(k.clone()), mode));
        }

        if n.date_suffix_prefixes.iter().any(|p| k.starts_with(p.as_str())) {
            k = remove_date_suffix(&k);
        }
        out.push((Some(k.clone()), mode));

        for (prefix, suffixes) in &n.modifier_suffixes {
            if !k.starts_with(prefix.as_str()) {
                continue;
            }
            let mut m_stripped = true;
            while m_stripped {
                m_stripped = false;
                for suffix in suffixes {
                    if k.len() > prefix.len() + suffix.len() && k.ends_with(suffix.as_str()) {
                        let new_len = k.len() - suffix.len();
                        k.truncate(new_len);
                        m_stripped = true;
                    }
                }
            }
            break;
        }
        out.push((Some(k.clone()), mode));

        if n.dot_hyphen_prefixes.iter().any(|p| k.starts_with(p.as_str())) {
            k = k.replace('.', "-");
        }
        out.push((Some(k), mode));

        out
    }
}

fn is_py_space(c: char) -> bool {
    matches!(c, '\t'..='\r' | '\x1c'..=' ') || (c as u32 >= 0x80 && c.is_whitespace())
}

fn py_strip(text: &str) -> &str {
    let start = text
        .char_indices()
        .find(|&(_, c)| !is_py_space(c))
        .map(|(i, _)| i)
        .unwrap_or(text.len());
    let end = text
        .char_indices()
        .rev()
        .find(|&(_, c)| !is_py_space(c))
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(start);
    &text[start..end]
}

fn py_lower(text: &str) -> String {
    text.to_lowercase()
}

fn exact_key(model: &str) -> String {
    let no_brackets = remove_brackets(model);
    let collapsed = collapse_whitespace(&no_brackets);
    py_lower(py_strip(&collapsed))
}

fn remove_brackets(text: &str) -> String {
    if !text.contains('[') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            if let Some(rel_close) = text[i + 1..].find(']') {
                out.push(' ');
                i += 1 + rel_close + 1;
                continue;
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_run = false;
    for c in text.chars() {
        if is_py_space(c) {
            if !in_run {
                out.push(' ');
            }
            in_run = true;
        } else {
            out.push(c);
            in_run = false;
        }
    }
    out
}

fn custom_key(key: &str) -> String {
    let body = &key[CUSTOM_PREFIX.len()..];
    let mut end = body.len();
    while end > 0 && body.as_bytes()[end - 1].is_ascii_digit() {
        end -= 1;
    }
    if end < body.len() && end > 0 && body.as_bytes()[end - 1] == b'-' {
        end -= 1;
    } else {
        end = body.len();
    }
    body[..end].trim_matches(|c| c == ' ' || c == '-').to_string()
}

fn without_suffix(key: &str, suffixes: &[String]) -> Option<String> {
    for suffix in suffixes {
        if key.len() > suffix.len() && key.ends_with(suffix.as_str()) {
            return Some(key[..key.len() - suffix.len()].to_string());
        }
    }
    None
}

fn remove_bedrock_version(key: &str) -> String {
    let bytes = key.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == b'-' && bytes[i + 1] == b'v' && is_version_tail(&key[i + 2..]) {
            return key[..i].to_string();
        }
        let ch = key[i..].chars().next().unwrap();
        i += ch.len_utf8();
    }
    key.to_string()
}

fn is_version_tail(tail: &str) -> bool {
    let mut chars = tail.chars().peekable();
    let mut digits = 0;
    while let Some(&c) = chars.peek() {
        if c.is_ascii_digit() {
            digits += 1;
            chars.next();
        } else {
            break;
        }
    }
    if digits == 0 {
        return false;
    }
    match chars.next() {
        None => true,
        Some(':') => {
            let rest: Vec<char> = chars.collect();
            !rest.is_empty() && rest.iter().all(|c| c.is_ascii_digit())
        }
        Some(_) => false,
    }
}

fn trailing_digits_start(key: &str, count: usize) -> Option<usize> {
    let bytes = key.as_bytes();
    if bytes.len() < count {
        return None;
    }
    let start = bytes.len() - count;
    if bytes[start..].iter().all(|b| b.is_ascii_digit()) {
        Some(start)
    } else {
        None
    }
}

fn vertex_date(key: &str) -> String {
    if let Some(at) = trailing_digits_start(key, 8) {
        if at > 0 && key.as_bytes()[at - 1] == b'@' {
            return format!("{}-{}", &key[..at - 1], &key[at..]);
        }
    }
    key.to_string()
}

fn remove_vertex_tag(key: &str) -> String {
    if let Some(at) = key.rfind('@') {
        if !key[at..].contains('/') {
            return key[..at].to_string();
        }
    }
    key.to_string()
}

fn remove_date_suffix(key: &str) -> String {
    if let Some(at) = trailing_digits_start(key, 8) {
        if at > 0 && key.as_bytes()[at - 1] == b'-' {
            return key[..at - 1].to_string();
        }
    }
    key.to_string()
}

/// 完整的模型价格表实例。
pub struct PriceTable {
    schema: i64,
    version: i64,
    updated: String,
    models: Vec<PriceModel>,
    tests: Vec<PriceTableTest>,
    resolver: ModelResolver,
    raw_json: Vec<u8>,
}

impl PriceTable {
    /// 获取编译内嵌的默认同源价格表（`assets/prices-schema-2.json`）。
    pub fn bundled() -> &'static PriceTable {
        static BUNDLED: OnceLock<PriceTable> = OnceLock::new();
        BUNDLED.get_or_init(|| {
            PriceTable::from_json(BUNDLED_PRICES_JSON)
                .expect("bundled assets/prices-schema-2.json must be valid")
        })
    }

    /// 从 UTF-8 JSON 字符串解析并校验价格表（含内嵌自检用例）。
    pub fn from_json(json: &str) -> Result<Self, String> {
        Self::from_bytes(json.as_bytes())
    }

    /// 从 UTF-8 JSON 字节流解析并校验价格表（拒绝 >1 MiB 或不支持的 schema）。
    pub fn from_bytes(utf8: &[u8]) -> Result<Self, String> {
        if utf8.len() > MAX_TABLE_BYTES {
            return Err(format!("价格表过大 ({} > {MAX_TABLE_BYTES})", utf8.len()));
        }
        let doc: Value =
            serde_json::from_slice(utf8).map_err(|e| format!("价格表 JSON 解析失败: {e}"))?;
        let root = doc
            .as_object()
            .ok_or_else(|| "价格表根节点必须是 JSON 对象".to_string())?;

        let schema = root
            .get("schema")
            .and_then(Value::as_i64)
            .ok_or_else(|| "价格表缺少整数 schema 字段".to_string())?;
        if !(1..=SUPPORTED_SCHEMA).contains(&schema) {
            return Err(format!("不支持的价格表 schema: {schema}（最高支持 {SUPPORTED_SCHEMA}）"));
        }
        let version = root
            .get("version")
            .and_then(Value::as_i64)
            .filter(|&v| v >= 1)
            .ok_or_else(|| "价格表缺少有效 version 字段".to_string())?;
        let updated = root
            .get("updated")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();

        let normalize = parse_normalization(root.get("normalize"))?;
        let models = parse_models(root.get("models"))?;
        if models.is_empty() {
            return Err("价格表 models 不能为空".to_string());
        }
        let unknown = parse_unknown(root.get("unknown"))?;
        let tests = parse_tests(root.get("tests"));

        let resolver = ModelResolver::new(normalize, &models, &unknown);
        let table = Self {
            schema,
            version,
            updated,
            models,
            tests,
            resolver,
            raw_json: utf8.to_vec(),
        };
        table.verify_embedded_tests()?;
        Ok(table)
    }

    fn verify_embedded_tests(&self) -> Result<(), String> {
        for (idx, t) in self.tests.iter().enumerate() {
            let res = self.resolver.resolve(t.model.as_deref(), t.provider.as_deref(), &self.models);
            let actual = self.label(&res);
            if actual != t.expect {
                return Err(format!(
                    "价格表内置测试 #{idx} 失败: model={:?} provider={:?} expect={} got={}",
                    t.model, t.provider, t.expect, actual
                ));
            }
        }
        Ok(())
    }

    pub fn schema(&self) -> i64 {
        self.schema
    }

    pub fn version(&self) -> i64 {
        self.version
    }

    pub fn updated(&self) -> &str {
        &self.updated
    }

    pub fn models(&self) -> &[PriceModel] {
        &self.models
    }

    pub fn tests_count(&self) -> usize {
        self.tests.len()
    }

    pub fn raw_bytes(&self) -> &[u8] {
        &self.raw_json
    }

    /// 规范化并解析模型名称。
    pub fn resolve(&self, model: &str, provider: Option<&str>) -> ModelResolution {
        self.resolver.resolve(Some(model), provider, &self.models)
    }

    /// 对应上游 `PriceTable.Label(resolution)`。
    pub fn label(&self, res: &ModelResolution) -> String {
        match res.kind {
            ResolutionKind::Priced => {
                let id = &self.models[res.index.unwrap()].id;
                if res.mode == SpeedMode::Standard {
                    id.clone()
                } else {
                    format!("{id} {}", res.mode.key())
                }
            }
            ResolutionKind::Free => "free".to_string(),
            ResolutionKind::Unknown => "unknown".to_string(),
        }
    }

    /// 规范化模型 ID：命中条目返回条目 ID，本地 provider 返回 `"local"`，其余返回 `"unknown"`。
    pub fn report_model_id(&self, model: &str, provider: Option<&str>) -> &str {
        let res = self.resolve(model, provider);
        if let Some(idx) = res.index {
            return &self.models[idx].id;
        }
        if self.resolver.is_local_provider(Some(model), provider) {
            return "local";
        }
        "unknown"
    }

    /// 返回整数 micro-USD 费用（`None` 表示未知/无该档位价格，免费模型返回 `Some(0)`）。
    pub fn cost_micro_usd_full(
        &self,
        model: &str,
        provider: Option<&str>,
        tokens: TokenCounts,
        end_ms: Option<i64>,
        fast: bool,
    ) -> Option<u64> {
        let res = self.resolve(model, provider);
        match res.kind {
            ResolutionKind::Free => Some(0),
            ResolutionKind::Unknown => None,
            ResolutionKind::Priced => {
                let idx = res.index?;
                let tiered = self.models[idx].pricing_for(end_ms, res.mode_for(fast))?;
                let (pico, _) = response_pico_usd(tokens, tiered);
                Some(pico_to_micro_usd(pico))
            }
        }
    }

    /// 按 `(uncached_input, cached_input, output)` 和指定 UTC 毫秒时间戳返回 micro-USD。
    pub fn cost_micro_usd_at(
        &self,
        model: &str,
        uncached_input: u64,
        cached_input: u64,
        output: u64,
        end_ms: Option<i64>,
    ) -> Option<u64> {
        self.cost_micro_usd_full(
            model,
            None,
            TokenCounts::from_split(uncached_input, cached_input, output),
            end_ms,
            false,
        )
    }

    /// 按 `(uncached_input, cached_input, output)` 和指定 UTC 毫秒时间戳计算 USD 费用。
    pub fn price_usd_at(
        &self,
        model: &str,
        uncached_input: u64,
        cached_input: u64,
        output: u64,
        end_ms: Option<i64>,
    ) -> Option<f64> {
        self.cost_micro_usd_at(model, uncached_input, cached_input, output, end_ms)
            .map(|micro| micro as f64 / 1_000_000.0)
    }

    /// 按当前 UTC 时间计算一次请求的 API 等值 USD 费用（未定价模型返回 `None`，供上层显示 `≥US$`）。
    pub fn price_usd(
        &self,
        model: &str,
        uncached_input: u64,
        cached_input: u64,
        output: u64,
    ) -> Option<f64> {
        self.price_usd_at(model, uncached_input, cached_input, output, Some(now_utc_ms()))
    }

    /// 完整参数版本（支持 `provider`、`cacheWrite`/`cacheWrite1h`、`end_ms`、`fast` 档位）。
    pub fn price_usd_full(
        &self,
        model: &str,
        provider: Option<&str>,
        tokens: TokenCounts,
        end_ms: Option<i64>,
        fast: bool,
    ) -> Option<f64> {
        self.cost_micro_usd_full(model, provider, tokens, end_ms, fast)
            .map(|micro| micro as f64 / 1_000_000.0)
    }
}

/// 判断 `candidate` 是否应替换 `current`（永不降级；同版本更高 schema 优先）。
fn should_replace(current: &PriceTable, candidate: &PriceTable) -> bool {
    candidate.version > current.version
        || (candidate.version == current.version && candidate.schema > current.schema)
}

/// 线程安全共享价格表句柄（零拷贝 `Arc<RwLock<PriceTable>>`）。
#[derive(Clone)]
pub struct SharedPriceTable {
    inner: Arc<RwLock<PriceTable>>,
}

impl Default for SharedPriceTable {
    fn default() -> Self {
        Self::bundled()
    }
}

impl SharedPriceTable {
    /// 从编译内嵌快照构造共享价格表。
    pub fn bundled() -> Self {
        let table = PriceTable::from_json(BUNDLED_PRICES_JSON)
            .expect("bundled assets/prices-schema-2.json must be valid");
        Self::new(table)
    }

    pub fn new(table: PriceTable) -> Self {
        Self {
            inner: Arc::new(RwLock::new(table)),
        }
    }

    /// 只读访问当前生效的价格表（无拷贝）。
    pub fn with_table<R>(&self, f: impl FnOnce(&PriceTable) -> R) -> R {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        f(&guard)
    }

    /// 若新表版本更高（或同版本更高 schema）则热切换并返回 `true`。
    pub fn replace_if_newer(&self, candidate: PriceTable) -> bool {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if should_replace(&guard, &candidate) {
            *guard = candidate;
            true
        } else {
            false
        }
    }

    pub fn version(&self) -> i64 {
        self.with_table(|t| t.version())
    }

    pub fn schema(&self) -> i64 {
        self.with_table(|t| t.schema())
    }

    pub fn updated(&self) -> String {
        self.with_table(|t| t.updated().to_string())
    }

    pub fn price_usd(
        &self,
        model: &str,
        uncached_input: u64,
        cached_input: u64,
        output: u64,
    ) -> Option<f64> {
        self.with_table(|t| t.price_usd(model, uncached_input, cached_input, output))
    }

    pub fn price_usd_at(
        &self,
        model: &str,
        uncached_input: u64,
        cached_input: u64,
        output: u64,
        end_ms: Option<i64>,
    ) -> Option<f64> {
        self.with_table(|t| t.price_usd_at(model, uncached_input, cached_input, output, end_ms))
    }

    pub fn price_usd_full(
        &self,
        model: &str,
        provider: Option<&str>,
        tokens: TokenCounts,
        end_ms: Option<i64>,
        fast: bool,
    ) -> Option<f64> {
        self.with_table(|t| t.price_usd_full(model, provider, tokens, end_ms, fast))
    }

    pub fn cost_micro_usd_at(
        &self,
        model: &str,
        uncached_input: u64,
        cached_input: u64,
        output: u64,
        end_ms: Option<i64>,
    ) -> Option<u64> {
        self.with_table(|t| t.cost_micro_usd_at(model, uncached_input, cached_input, output, end_ms))
    }

    pub fn report_model_id(&self, model: &str, provider: Option<&str>) -> String {
        self.with_table(|t| t.report_model_id(model, provider).to_string())
    }
}

/// 缓存同步元数据（`<cache_dir>/prices-sync.json`）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SyncMeta {
    #[serde(default)]
    version: Option<i64>,
    #[serde(default)]
    updated: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    last_success_ms: Option<i64>,
    #[serde(default)]
    last_attempt_ms: Option<i64>,
    #[serde(default)]
    last_error: Option<String>,
    #[serde(default)]
    failures: u32,
}

fn sync_meta_path(cache_path: &Path) -> PathBuf {
    cache_path.with_file_name("prices-sync.json")
}

fn load_sync_meta(cache_path: &Path) -> SyncMeta {
    let Ok(raw) = fs::read_to_string(sync_meta_path(cache_path)) else {
        return SyncMeta::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建价格缓存目录失败: {e}"))?;
    }
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, bytes).map_err(|e| format!("写入临时价格文件失败: {e}"))?;
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(path);
        fs::rename(&tmp, path).map_err(|e2| format!("替换价格缓存失败: {e} / {e2}"))?;
    }
    Ok(())
}

fn save_sync_meta(cache_path: &Path, meta: &SyncMeta) {
    if let Ok(bytes) = serde_json::to_vec_pretty(meta) {
        let _ = atomic_write(&sync_meta_path(cache_path), &bytes);
    }
}

/// 默认价格表本地缓存路径：
/// `%LOCALAPPDATA%\WinShun\agent-speed\prices-schema-2.json`（非 Windows 回退 `$HOME/.cache/...`）。
pub fn default_cache_path() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(local_app_data)
                .join("WinShun")
                .join("agent-speed")
                .join("prices-schema-2.json");
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home)
            .join(".cache")
            .join("winshun")
            .join("agent-speed")
            .join("prices-schema-2.json");
    }
    std::env::temp_dir()
        .join("winshun")
        .join("agent-speed")
        .join("prices-schema-2.json")
}

/// 初始化共享价格表：先加载编译内嵌快照，若本地缓存存在且版本更新则热升级。
pub fn load_shared_with_cache(cache_path: &Path) -> SharedPriceTable {
    let shared = SharedPriceTable::bundled();
    if let Ok(bytes) = fs::read(cache_path) {
        if let Ok(cached) = PriceTable::from_bytes(&bytes) {
            shared.replace_if_newer(cached);
        }
    }
    shared
}

/// 判断是否需要立即执行线上价格表同步（缓存缺失或距离上次成功 >= 24h）。
fn is_sync_due(cache_path: &Path, now_ms: i64) -> bool {
    let meta = load_sync_meta(cache_path);
    if let Some(last_ok) = meta.last_success_ms {
        let elapsed = now_ms.saturating_sub(last_ok);
        return elapsed < 0 || elapsed >= SYNC_INTERVAL_MS as i64;
    }
    if let Ok(file_meta) = fs::metadata(cache_path) {
        if let Ok(modified) = file_meta.modified() {
            let mod_ms = modified
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            let elapsed = now_ms.saturating_sub(mod_ms);
            return elapsed < 0 || elapsed >= SYNC_INTERVAL_MS as i64;
        }
    }
    true
}

/// 执行单次同源价格表同步（主源 GitHub Raw，失败自动回退 jsDelivr CDN）。
/// 返回 `Ok(Some(new_version))` 表示已更新并写入缓存，`Ok(None)` 表示当前已是最新。
pub fn sync_once(
    shared: &SharedPriceTable,
    cache_path: &Path,
    cancel: Option<&HttpCancel>,
) -> Result<Option<i64>, String> {
    let http = WinHttpClient::new()?;
    let now_ms = now_utc_ms();
    let mut meta = load_sync_meta(cache_path);
    meta.last_attempt_ms = Some(now_ms);

    let mut last_err = String::new();
    for url in SYNC_URLS {
        if cancel.is_some_and(|c| c.is_aborted()) {
            return Err("价格表同步已取消".to_string());
        }
        match http.get_text(url, 10_000, cancel) {
            Ok((status, body)) if (200..300).contains(&status) => {
                match PriceTable::from_json(&body) {
                    Ok(table) => {
                        let new_ver = table.version();
                        let updated_date = table.updated().to_string();
                        let replaced = shared.replace_if_newer(table);
                        if replaced {
                            atomic_write(cache_path, body.as_bytes())?;
                        }
                        meta.version = Some(new_ver);
                        meta.updated = Some(updated_date);
                        meta.url = Some(url.to_string());
                        meta.last_success_ms = Some(now_utc_ms());
                        meta.last_error = None;
                        meta.failures = 0;
                        save_sync_meta(cache_path, &meta);
                        return Ok(if replaced { Some(new_ver) } else { None });
                    }
                    Err(e) => {
                        last_err = format!("{url}: 校验失败 ({e})");
                    }
                }
            }
            Ok((status, _)) => {
                last_err = format!("{url}: HTTP {status}");
            }
            Err(e) => {
                last_err = format!("{url}: {e}");
            }
        }
    }

    meta.failures = meta.failures.saturating_add(1);
    meta.last_error = Some(last_err.clone());
    save_sync_meta(cache_path, &meta);
    Err(last_err)
}

/// 启动后台 24h 异步价格同步线程（纯 WinHTTP，绝不阻塞主线程）。
///
/// - 线程启动时立即检查缓存是否超过 24 小时；若是则发起 1 次 HTTPS GET（主源失败自动回退 CDN）。
/// - 离线或超时时静默保留内置快照，1 小时后重试；退出时置 `stop=true` 并调用 `cancel.abort()` 可秒退。
pub fn spawn_background_sync(
    shared: SharedPriceTable,
    cache_path: Option<PathBuf>,
    stop: Arc<AtomicBool>,
    cancel: HttpCancel,
) -> JoinHandle<()> {
    let path = cache_path.unwrap_or_else(default_cache_path);
    thread::Builder::new()
        .name("price-sync".to_string())
        .spawn(move || {
            let mut next_wait_ms: u64 = 0;
            while !stop.load(Ordering::Relaxed) {
                if next_wait_ms > 0 {
                    let mut slept = 0_u64;
                    while slept < next_wait_ms && !stop.load(Ordering::Relaxed) {
                        let step = (next_wait_ms - slept).min(1_000);
                        thread::sleep(Duration::from_millis(step));
                        slept += step;
                    }
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                }

                let now_ms = now_utc_ms();
                if is_sync_due(&path, now_ms) {
                    match sync_once(&shared, &path, Some(&cancel)) {
                        Ok(Some(ver)) => {
                            eprintln!("[agent-speed] price table synced -> v{ver}");
                            next_wait_ms = SYNC_INTERVAL_MS;
                        }
                        Ok(None) => {
                            next_wait_ms = SYNC_INTERVAL_MS;
                        }
                        Err(err) => {
                            if stop.load(Ordering::Relaxed) {
                                break;
                            }
                            eprintln!("[agent-speed] price table sync skipped: {err}");
                            next_wait_ms = SYNC_RETRY_DELAY_MS;
                        }
                    }
                } else {
                    next_wait_ms = SYNC_RETRY_DELAY_MS;
                }
            }
        })
        .expect("spawn price-sync thread")
}

// ============================================================================
// JSON 解析辅助
// ============================================================================

fn parse_string_list(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn parse_normalization(v: Option<&Value>) -> Result<PriceNormalization, String> {
    let Some(obj) = v.and_then(Value::as_object) else {
        return Err("价格表缺少 normalize 对象".to_string());
    };
    let rewrites = obj
        .get("rewrites")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let o = item.as_object()?;
                    Some((
                        o.get("prefix")?.as_str()?.to_string(),
                        o.get("to")?.as_str()?.to_string(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    let modifier_suffixes = obj
        .get("modifierSuffixes")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let o = item.as_object()?;
                    Some((
                        o.get("prefix")?.as_str()?.to_string(),
                        parse_string_list(o.get("suffixes")),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();

    Ok(PriceNormalization {
        free_providers: parse_string_list(obj.get("freeProviders")),
        cloud_suffixes: parse_string_list(obj.get("cloudSuffixes")),
        bedrock_regions: parse_string_list(obj.get("bedrockRegions")),
        bedrock_vendors: parse_string_list(obj.get("bedrockVendors")),
        free_suffixes: parse_string_list(obj.get("freeSuffixes")),
        variant_suffixes: parse_string_list(obj.get("variantSuffixes")),
        fast_suffixes: parse_string_list(obj.get("fastSuffixes")),
        ultrafast_suffixes: parse_string_list(obj.get("ultrafastSuffixes")),
        rewrites,
        date_suffix_prefixes: parse_string_list(obj.get("dateSuffixPrefixes")),
        modifier_suffixes,
        dot_hyphen_prefixes: parse_string_list(obj.get("dotHyphenPrefixes")),
    })
}

fn parse_micro_usd(v: &Value, field: &str) -> Result<i64, String> {
    let f = v
        .as_f64()
        .ok_or_else(|| format!("单价字段 {field} 不是数字"))?;
    if !f.is_finite() || f < 0.0 || f > 10_000.0 {
        return Err(format!("单价字段 {field} 超出合法范围: {f}"));
    }
    Ok((f * 1_000_000.0).round() as i64)
}

fn parse_price_set(obj: &serde_json::Map<String, Value>) -> Result<PriceSet, String> {
    let input = obj
        .get("input")
        .ok_or_else(|| "prices 缺少 input".to_string())
        .and_then(|v| parse_micro_usd(v, "input"))?;
    let output = obj
        .get("output")
        .ok_or_else(|| "prices 缺少 output".to_string())
        .and_then(|v| parse_micro_usd(v, "output"))?;
    let cached_input = match obj.get("cachedInput") {
        Some(v) => parse_micro_usd(v, "cachedInput")?,
        None => input,
    };
    let cache_write = match obj.get("cacheWrite") {
        Some(v) => parse_micro_usd(v, "cacheWrite")?,
        None => input,
    };
    let cache_write_1h = match obj.get("cacheWrite1h") {
        Some(v) => parse_micro_usd(v, "cacheWrite1h")?,
        None => cache_write,
    };
    Ok(PriceSet {
        input,
        cached_input,
        cache_write,
        cache_write_1h,
        output,
    })
}

fn parse_tiers(v: Option<&Value>) -> Result<Vec<PriceTier>, String> {
    let Some(arr) = v.and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut tiers = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = item
            .as_object()
            .ok_or_else(|| "tier 项必须是对象".to_string())?;
        let above = obj
            .get("above")
            .and_then(Value::as_i64)
            .ok_or_else(|| "tier 缺少 above".to_string())?;
        let prices = parse_price_set(obj)?;
        tiers.push(PriceTier { above, prices });
    }
    tiers.sort_by_key(|t| t.above);
    Ok(tiers)
}

fn parse_tiered_prices(obj: &serde_json::Map<String, Value>) -> Result<TieredPrices, String> {
    let prices_obj = obj
        .get("prices")
        .and_then(Value::as_object)
        .ok_or_else(|| "缺少 prices 对象".to_string())?;
    let prices = parse_price_set(prices_obj)?;
    let tiers = parse_tiers(obj.get("tiers"))?;
    Ok(TieredPrices { prices, tiers })
}

fn parse_hhmm(text: &str) -> Option<i32> {
    let b = text.as_bytes();
    if b.len() != 5 || b[2] != b':' {
        return None;
    }
    let h = (b[0].checked_sub(b'0')? as i32) * 10 + (b[1].checked_sub(b'0')? as i32);
    let m = (b[3].checked_sub(b'0')? as i32) * 10 + (b[4].checked_sub(b'0')? as i32);
    if (0..=24).contains(&h) && (0..60).contains(&m) && !(h == 24 && m > 0) {
        Some(h * 60 + m)
    } else {
        None
    }
}

fn parse_off_peak(v: Option<&Value>) -> Result<Option<OffPeakRule>, String> {
    let Some(obj) = v.and_then(Value::as_object) else {
        return Ok(None);
    };
    let mut peak_windows = Vec::new();
    if let Some(arr) = obj.get("peakUtc").and_then(Value::as_array) {
        for item in arr {
            let s = item
                .as_str()
                .ok_or_else(|| "peakUtc 元素必须是字符串".to_string())?;
            let (start_s, end_s) = s
                .split_once('-')
                .ok_or_else(|| format!("无效 peakUtc 区间: {s}"))?;
            let start = parse_hhmm(start_s).ok_or_else(|| format!("无效 peakUtc 开始: {s}"))?;
            let end = parse_hhmm(end_s).ok_or_else(|| format!("无效 peakUtc 结束: {s}"))?;
            peak_windows.push((start, end));
        }
    }
    let peak_weekdays: HashSet<i32> = obj
        .get("peakWeekdays")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_i64)
                .map(|n| n as i32)
                .collect()
        })
        .unwrap_or_default();
    let off_peak_dates: HashSet<String> = obj
        .get("offPeakDates")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let pricing = parse_tiered_prices(obj)?;
    Ok(Some(OffPeakRule {
        peak_windows,
        peak_weekdays,
        off_peak_dates,
        pricing,
    }))
}

fn parse_model_pricing(obj: &serde_json::Map<String, Value>) -> Result<ModelPricing, String> {
    Ok(ModelPricing {
        base: parse_tiered_prices(obj)?,
        off_peak: parse_off_peak(obj.get("offPeak"))?,
    })
}

fn parse_periods(v: Option<&Value>, allow_off_peak: bool) -> Result<Vec<PricePeriod>, String> {
    let Some(arr) = v.and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = item
            .as_object()
            .ok_or_else(|| "period 必须是对象".to_string())?;
        let from_ms = match obj.get("from").and_then(Value::as_str) {
            Some(s) => Some(parse_utc_instant_ms(s).ok_or_else(|| format!("无效 period.from: {s}"))?),
            None => None,
        };
        let to_ms = match obj.get("to").and_then(Value::as_str) {
            Some(s) => Some(parse_utc_instant_ms(s).ok_or_else(|| format!("无效 period.to: {s}"))?),
            None => None,
        };
        let pricing = if allow_off_peak {
            parse_model_pricing(obj)?
        } else {
            ModelPricing {
                base: parse_tiered_prices(obj)?,
                off_peak: None,
            }
        };
        out.push(PricePeriod {
            from_ms,
            to_ms,
            pricing,
        });
    }
    Ok(out)
}

fn parse_mode_pricing(v: Option<&Value>) -> Result<Option<ModePricing>, String> {
    let Some(obj) = v.and_then(Value::as_object) else {
        return Ok(None);
    };
    let base = parse_tiered_prices(obj)?;
    let periods = parse_periods(obj.get("periods"), false)?;
    Ok(Some(ModePricing { base, periods }))
}

fn parse_models(v: Option<&Value>) -> Result<Vec<PriceModel>, String> {
    let arr = v
        .and_then(Value::as_array)
        .ok_or_else(|| "价格表缺少 models 数组".to_string())?;
    let mut models = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = item
            .as_object()
            .ok_or_else(|| "model 项必须是对象".to_string())?;
        let id = obj
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| "model 缺少 id".to_string())?
            .to_string();
        let is_free = obj.get("free").and_then(Value::as_bool).unwrap_or(false);
        let pricing = if is_free {
            None
        } else {
            Some(parse_model_pricing(obj).map_err(|e| format!("模型 {id}: {e}"))?)
        };
        let periods = parse_periods(obj.get("periods"), true)
            .map_err(|e| format!("模型 {id} periods: {e}"))?;
        let fast =
            parse_mode_pricing(obj.get("fast")).map_err(|e| format!("模型 {id} fast: {e}"))?;
        let ultrafast = parse_mode_pricing(obj.get("ultrafast"))
            .map_err(|e| format!("模型 {id} ultrafast: {e}"))?;

        models.push(PriceModel {
            id,
            provider: obj
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            name: obj
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            status: obj
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            is_free,
            pricing,
            periods,
            fast,
            ultrafast,
            aliases: parse_string_list(obj.get("aliases")),
            source: obj
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            checked: obj
                .get("checked")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            note: obj.get("note").and_then(Value::as_str).map(str::to_string),
        });
    }
    Ok(models)
}

fn parse_unknown(v: Option<&Value>) -> Result<Vec<UnknownModelRule>, String> {
    let Some(arr) = v.and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = item
            .as_object()
            .ok_or_else(|| "unknown 规则必须是对象".to_string())?;
        let kind = obj
            .get("match")
            .and_then(Value::as_str)
            .ok_or_else(|| "unknown 规则缺少 match".to_string())?;
        let value = obj
            .get("value")
            .and_then(Value::as_str)
            .ok_or_else(|| "unknown 规则缺少 value".to_string())?
            .to_string();
        let reason = obj
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        out.push(UnknownModelRule {
            is_prefix: kind == "prefix",
            value,
            reason,
        });
    }
    Ok(out)
}

fn parse_tests(v: Option<&Value>) -> Vec<PriceTableTest> {
    v.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let obj = item.as_object()?;
                    Some(PriceTableTest {
                        model: obj.get("model").and_then(Value::as_str).map(str::to_string),
                        provider: obj
                            .get("provider")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        expect: obj.get("expect")?.as_str()?.to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

// ============================================================================
// 单元测试（覆盖内嵌全量 tests + AntigravityPricingTests.cs + 阶梯/谷时/缓存）
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bundled_table_loads_and_passes_all_embedded_tests() {
        let table = PriceTable::bundled();
        assert_eq!(table.schema(), 2);
        assert!(table.version() >= 20);
        assert!(table.tests_count() > 50);
        assert!(table.models().len() > 50);
    }

    #[test]
    fn test_antigravity_pricing_tests_display_name_and_periods() {
        // 对齐 AntigravityPricingTests.cs (At = 1_792_849_200_000)
        // TokenCounts(Input: 1000, CachedInput: 900, Output: 100) => uncached=100, cached=900, out=100
        let table = PriceTable::bundled();
        let at = 1_792_849_200_000_i64;

        assert_eq!(table.report_model_id("Gemini 3.8 Flash", None), "gemini-3.8-flash");
        assert_eq!(table.cost_micro_usd_at("Gemini 3.8 Flash", 100, 900, 100, Some(at)), Some(518));

        assert_eq!(table.report_model_id("Gemini 4 Argon", None), "gemini-4-argon");
        assert_eq!(table.cost_micro_usd_at("Gemini 4 Argon", 100, 900, 100, Some(at)), Some(1290));

        // 历史分时段调价
        let argon_dec = parse_utc_instant_ms("2026-12-01T00:00Z").unwrap();
        assert_eq!(
            table.cost_micro_usd_at("Gemini 4 Argon", 100, 900, 100, Some(argon_dec)),
            Some(2580)
        );
        let flash_jan = parse_utc_instant_ms("2027-01-01T00:00Z").unwrap();
        assert_eq!(
            table.cost_micro_usd_at("Gemini 3.8 Flash", 100, 900, 100, Some(flash_jan)),
            Some(1035)
        );
    }

    #[test]
    fn test_antigravity_unknown_and_internal_models_return_none() {
        let table = PriceTable::bundled();
        for name in [
            "Gemini Unannounced Model",
            "gemini-pro-default",
            "gemini-3.1-flash",
            "neko-model-gemini-4-argon",
            "codex-auto-review",
            "gemini-internal-router",
        ] {
            assert_eq!(table.report_model_id(name, None), "unknown", "{name}");
            assert_eq!(table.price_usd(name, 100, 900, 100), None, "{name}");
        }
    }

    #[test]
    fn test_helium_neon_hydrogen_orchestrator_aliases_and_usd() {
        let table = PriceTable::bundled();
        let before_2027 = parse_utc_instant_ms("2026-12-28T03:00Z").unwrap();

        // gemini-helium: in=1.5, cached=0.075, out=7.5 (USD / 1M)
        assert_eq!(table.report_model_id("gemini-helium-tiered-xhigh", None), "gemini-helium");
        assert_eq!(
            table.price_usd_at("Gemini Helium (XHigh)", 1_000_000, 1_000_000, 1_000_000, Some(before_2027)),
            Some(1.5 + 0.075 + 7.5)
        );

        // gemini-4-neon: in=3, cached=0.15, out=15; alias gemini-pro-orchestrator-neon
        assert_eq!(table.report_model_id("gemini-pro-orchestrator-neon", None), "gemini-4-neon");
        assert_eq!(table.report_model_id("Orchestrator (Neon)", None), "gemini-4-neon");
        assert_eq!(
            table.price_usd_at("gemini-4-neon-xhigh", 1_000_000, 0, 1_000_000, Some(before_2027)),
            Some(18.0)
        );

        // gemini-4-hydrogen: alias gemini-flash-worker-agy
        assert_eq!(table.report_model_id("gemini-flash-worker-agy", None), "gemini-4-hydrogen");
        assert_eq!(
            table.cost_micro_usd_at("Gemini 4 Hydrogen (Orchestrator)", 100_000, 0, 0, Some(before_2027)),
            Some(150_000)
        );
    }

    #[test]
    fn test_long_context_tier_and_local_free_provider() {
        let table = PriceTable::bundled();
        // claude-haiku-5-5: <=100k input -> 0.1/0.01/0.5; >100k input -> 0.5/0.05/2.5
        assert_eq!(table.cost_micro_usd_at("claude-haiku-5-5", 100_000, 0, 0, None), Some(10_000));
        assert_eq!(table.cost_micro_usd_at("claude-haiku-5-5", 100_001, 0, 0, None), Some(50_001));

        // 本地 provider 免费返回 0
        assert_eq!(
            table.price_usd_full(
                "qwen3:8b",
                Some("ollama"),
                TokenCounts::from_split(1000, 0, 500),
                None,
                false,
            ),
            Some(0.0)
        );
        assert_eq!(table.report_model_id("qwen3:8b", Some("ollama")), "local");
        // `:cloud` 后缀不当作本地免费
        assert_ne!(table.report_model_id("qwen3:8b:cloud", Some("ollama")), "local");
    }

    #[test]
    fn test_shared_replace_never_downgrades() {
        let shared = SharedPriceTable::bundled();
        let initial_ver = shared.version();
        assert!(!shared.replace_if_newer(PriceTable::from_json(BUNDLED_PRICES_JSON).unwrap()));

        let bumped = BUNDLED_PRICES_JSON.replace(
            &format!("\"version\": {initial_ver}"),
            &format!("\"version\": {}", initial_ver + 1),
        );
        let newer = PriceTable::from_json(&bumped).unwrap();
        assert!(shared.replace_if_newer(newer));
        assert_eq!(shared.version(), initial_ver + 1);
    }

    #[test]
    fn test_cache_roundtrip_and_utc_instant() {
        let dir = std::env::temp_dir().join(format!("agent_speed_pricing_test_{}", now_utc_ms()));
        let path = dir.join("prices-schema-2.json");
        let bumped = BUNDLED_PRICES_JSON.replace("\"version\": 20", "\"version\": 25");
        atomic_write(&path, bumped.as_bytes()).unwrap();
        let loaded = load_shared_with_cache(&path);
        assert_eq!(loaded.version(), 25);
        assert!(!is_sync_due(&path, now_utc_ms()));
        assert!(is_sync_due(&path, now_utc_ms() + SYNC_INTERVAL_MS as i64 + 1000));
        let _ = fs::remove_dir_all(&dir);

        assert!(parse_utc_instant_ms("2026-02-29").is_none());
        assert!(parse_utc_instant_ms("2024-02-29").is_some());
        assert!(parse_utc_instant_ms("2026-12-28T24:00Z").is_none());
        assert_eq!(
            UtcDay::new(parse_utc_instant_ms("2026-12-28T03:15Z").unwrap()).label(),
            "2026-12-28"
        );
    }
}
