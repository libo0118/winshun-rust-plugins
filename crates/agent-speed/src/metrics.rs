//! 多源聚合引擎：1 秒滚动环形缓冲、5 秒 EMA 平滑、在途估算尾段、Swarm 父子建树、
//! API 等值费用、透明性能评分与 WinShun `speed` 命令查询结果构造器。

use crate::proto::fnv1a_64;
use crate::source::{
    format_local_date, format_local_hhmm, host_display_name, system_tz_offset_secs,
    AgentPerfDetail, AgentPhase, AgentSource, HostConnectionState, HostConnectionStatus,
    HostSummary, LiveAgentNode, PerfMetricItem, SourceSummary, SpeedTier, TodaySummary,
    ToolCallSample, TurnSample, TurnStatus,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

/// 1 秒滚动环形缓冲区保留长度（300 秒 = 5 分钟视图上限，对齐上游 `SpeedEngine.HistorySeconds`）。
pub const RING_BUFFER_SECONDS: usize = 300;
/// 实时速率连续滑动平均窗口长度（3000ms，对齐上游 `SpeedEngine.WindowMs`）。
const LIVE_WINDOW_SECS: usize = 3;
const LIVE_WINDOW_MS: i64 = 3_000;
/// 上游 `SpeedMath.cs` 计时区间规则（`MaxIntervalMs = 15m`，`MinDurationMs = 500ms`）。
const MAX_INTERVAL_MS: i64 = 15 * 60_000;
const MIN_DURATION_MS: i64 = 500;
/// 上游 `SpeedEngine` 在途估算常量：近 10 分钟最近 3 笔 / 兜底近 30 分钟最近 10 笔 / StaleMs = 300s / PeakCooldown = 60s。
const RECENT_WINDOW_MS: i64 = 10 * 60_000;
const RECENT_COUNT: usize = 3;
const FALLBACK_WINDOW_MS: i64 = 30 * 60_000;
const FALLBACK_COUNT: usize = 10;
const RETENTION_MS: i64 = 30 * 60_000;
const STALE_MS: i64 = 300_000;
/// 上游 `SpeedEngine.AgentListWindowMs = 600_000`（10 分钟）：Agent 列表仅展示正在活跃或近 10 分钟有活动的会话及其父级祖先。
pub const AGENT_LIST_WINDOW_MS: i64 = 10 * 60_000;
const PEAK_COOLDOWN_MS: i64 = 60_000;
/// 上游 `PerfFormula.cs` 常量（1000 基准，无上限，`MinSamples = 3`，`SampleSize = 20`，`ProvisionalBelow = 10`，`WindowMs = 30m`）。
pub const PERF_SAMPLE_SIZE: usize = 20;
pub const PERF_MIN_SAMPLES: u32 = 3;
pub const PERF_PROVISIONAL_BELOW: u32 = 10;
pub const PERF_WINDOW_MS: i64 = 30 * 60_000;
const PERF_TOOL_CAP: usize = 64;
const PERF_TOOL_MAX_MS: i64 = 15 * 60_000;
const PERF_REFERENCE: f64 = 1000.0;
const PERF_THROUGHPUT_FLOOR: f64 = 0.01;
const PERF_RATIO_LOW: f64 = 0.05;
const PERF_RATIO_HIGH: f64 = 20.0;
const PERF_TOOL_FLOOR_MS: u64 = 50;

/// 单项性能指标状态（1:1 对齐上游 `PerfAbsence`：`None -> Recorded`、`NotRecorded`、`FewSamples`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PerfItemStatus {
    /// 已计分（`score.is_some()`）
    Recorded,
    /// 数据源不记录此项（不计分、不扣分）
    NotRecorded,
    /// 数据源支持记录，但有效样本不足 `< 3`（不计分、不扣分）
    FewSamples,
}

fn normalize_source_key(source_id: &str) -> String {
    source_id
        .trim()
        .to_ascii_lowercase()
        .replace(['_', ' '], "-")
}

/// 1:1 对齐上游 `PerfSources.RecordsLatency`：判断该来源是否记录首段延迟 `L`。
pub fn perf_source_records_latency(source_id: &str) -> bool {
    matches!(
        normalize_source_key(source_id).as_str(),
        "codex"
            | "claude-code"
            | "claude-desktop"
            | "devin"
            | "workbuddy"
            | "workbuddy-ai"
            | "codebuddy-code"
            | "openbitfun"
            | "qianwen-go"
            | "minimax-code"
    )
}

/// 1:1 对齐上游 `PerfSources.RecordsActions`：判断该来源是否记录工具行动节奏/耗时/成功率 `N/U/S`。
pub fn perf_source_records_actions(source_id: &str) -> bool {
    matches!(
        normalize_source_key(source_id).as_str(),
        "codex"
            | "claude-code"
            | "claude-desktop"
            | "omp"
            | "pi"
            | "openclaw"
            | "droid"
            | "commandcode"
            | "qianwen-go"
            | "minimax-code"
    )
}

/// 1:1 对齐上游 `PerfSources.RecordsReasoning`：判断该来源是否记录独立思考/推理 Token `R`。
pub fn perf_source_records_reasoning(source_id: &str) -> bool {
    !matches!(
        normalize_source_key(source_id).as_str(),
        "deepseek" | "commandcode" | "minimax-code"
    )
}

/// 1:1 对齐上游 `PerfSources.RecordsCache`：判断该来源是否记录缓存读取 `H`。
pub fn perf_source_records_cache(source_id: &str) -> bool {
    !matches!(normalize_source_key(source_id).as_str(), "hermes")
}

/// 识别 [`PerfMetricItem`] 的三态（供悬浮卡渲染 `Recorded | NotRecorded | FewSamples`）。
pub fn perf_item_status(item: &PerfMetricItem) -> PerfItemStatus {
    if item.score.is_some() {
        PerfItemStatus::Recorded
    } else if item.value_text == "不记录" {
        PerfItemStatus::NotRecorded
    } else {
        PerfItemStatus::FewSamples
    }
}

/// 按上游 `PerfFormula.Order`（`[T, L, N, R, H, U, S]`）返回完整 7 项指标切片引用。
pub fn perf_components_in_order(detail: &AgentPerfDetail) -> Vec<&PerfMetricItem> {
    let mut out = Vec::with_capacity(7);
    if let Some(t) = detail.speed_metrics.first() {
        out.push(t);
    }
    if let Some(l) = detail.speed_metrics.get(1) {
        out.push(l);
    }
    if let Some(n) = detail.efficiency_metrics.first() {
        out.push(n);
    }
    if let Some(r) = detail.speed_metrics.get(2) {
        out.push(r);
    }
    if let Some(h) = detail.efficiency_metrics.get(3) {
        out.push(h);
    }
    if let Some(u) = detail.efficiency_metrics.get(1) {
        out.push(u);
    }
    if let Some(s) = detail.efficiency_metrics.get(2) {
        out.push(s);
    }
    out
}

/// `gemini-4-helium` 回退定价策略（对齐 `plugin.json` 的 `heliumFallbackPrice`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeliumFallbackPrice {
    /// 默认不估算，计入 `unpriced_requests`
    None,
    /// 回退按 `gemini-4-hydrogen` 单价估算（$1.5 / $0.075 / $7.5）
    Hydrogen,
}

impl HeliumFallbackPrice {
    pub fn from_setting(val: &str) -> Self {
        if val.eq_ignore_ascii_case("hydrogen") {
            Self::Hydrogen
        } else {
            Self::None
        }
    }
}

/// 聚合引擎配置（与 `plugin.json` settings 项一一对应）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricsConfig {
    pub redline_output: f64,
    pub chart_seconds: usize,
    pub show_vehicle_tier: bool,
    pub show_cost: bool,
    pub show_quota: bool,
    pub helium_fallback_price: HeliumFallbackPrice,
    pub tz_offset_secs: i32,
}

impl Default for MetricsConfig {
    fn default() -> Self {
        Self {
            redline_output: 2000.0,
            chart_seconds: 120,
            show_vehicle_tier: true,
            show_cost: true,
            show_quota: true,
            helium_fallback_price: HeliumFallbackPrice::None,
            tz_offset_secs: system_tz_offset_secs(),
        }
    }
}

impl MetricsConfig {
    /// 从 WinShun `initialize.params.settings` 或 `settingsChanged` JSON 更新配置。
    pub fn apply_settings_json(&mut self, settings: &Value) {
        if let Some(v) = settings.get("redlineOutput").and_then(|v| v.as_f64()) {
            if v.is_finite() && v >= 50.0 {
                self.redline_output = v;
            }
        }
        if let Some(v) = settings.get("chartSeconds") {
            let secs = v
                .as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()));
            if let Some(s) = secs {
                self.chart_seconds = match s {
                    60 => 60,
                    300 => 300,
                    _ => 120,
                };
            }
        }
        if let Some(v) = settings.get("showVehicleTier").and_then(|v| v.as_bool()) {
            self.show_vehicle_tier = v;
        }
        if let Some(v) = settings.get("showCost").and_then(|v| v.as_bool()) {
            self.show_cost = v;
        }
        if let Some(v) = settings.get("showQuota").and_then(|v| v.as_bool()) {
            self.show_quota = v;
        }
        if let Some(v) = settings.get("heliumFallbackPrice").and_then(|v| v.as_str()) {
            self.helium_fallback_price = HeliumFallbackPrice::from_setting(v);
        }
    }
}

/// 模型单价（USD / 1M tokens）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelPrice {
    pub input_per_m: f64,
    pub cached_input_per_m: f64,
    pub cache_write_per_m: f64,
    pub output_per_m: f64,
}

impl ModelPrice {
    pub fn calculate_usd(
        &self,
        uncached_input: u64,
        cache_read: u64,
        cache_write: u64,
        output: u64,
    ) -> f64 {
        (uncached_input as f64 * self.input_per_m
            + cache_read as f64 * self.cached_input_per_m
            + cache_write as f64 * self.cache_write_per_m
            + output as f64 * self.output_per_m)
            / 1_000_000.0
    }
}

/// 根据 `#8` 内置价格表查询模型单价。返回 `None` 表示未定价模型（如 `gemini-4-helium` 且策略为 `None`）。
pub fn lookup_model_price(
    base_model: &str,
    full_model: &str,
    helium_fallback: HeliumFallbackPrice,
) -> Option<ModelPrice> {
    let key = if !base_model.is_empty() && base_model != "unknown" {
        base_model.to_ascii_lowercase()
    } else {
        full_model.to_ascii_lowercase()
    };

    if key.contains("neon") {
        Some(ModelPrice {
            input_per_m: 3.0,
            cached_input_per_m: 0.15,
            cache_write_per_m: 0.0,
            output_per_m: 15.0,
        })
    } else if key.contains("hydrogen") {
        Some(ModelPrice {
            input_per_m: 1.5,
            cached_input_per_m: 0.075,
            cache_write_per_m: 0.0,
            output_per_m: 7.5,
        })
    } else if key.contains("helium") {
        match helium_fallback {
            HeliumFallbackPrice::None => None,
            HeliumFallbackPrice::Hydrogen => Some(ModelPrice {
                input_per_m: 1.5,
                cached_input_per_m: 0.075,
                cache_write_per_m: 0.0,
                output_per_m: 7.5,
            }),
        }
    } else if key.contains("claude-sonnet") {
        Some(ModelPrice {
            input_per_m: 2.0,
            cached_input_per_m: 0.10,
            cache_write_per_m: 2.5,
            output_per_m: 10.0,
        })
    } else if key.contains("claude-opus") {
        Some(ModelPrice {
            input_per_m: 10.0,
            cached_input_per_m: 0.50,
            cache_write_per_m: 12.5,
            output_per_m: 50.0,
        })
    } else {
        None
    }
}

/// 样本中位数（P50）计算，忽略空切片。
pub fn compute_p50_ms(samples: &[u64]) -> Option<u64> {
    if samples.is_empty() {
        return None;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let n = sorted.len();
    if n % 2 == 1 {
        Some(sorted[n / 2])
    } else {
        Some((sorted[n / 2 - 1] + sorted[n / 2]) / 2)
    }
}

/// 上游 `PerfFormula.Round`：远离零的四舍五入。
fn round_half_away(value: f64) -> u32 {
    if !value.is_finite() || value <= 0.0 {
        return 0;
    }
    (value + 0.5).floor() as u32
}

/// 几何平均合成（兼容工具函数：等权几何平均，无样本不扣分）。
pub fn geometric_mean_score(scores: &[u32]) -> Option<u32> {
    let mut ln_sum = 0.0_f64;
    let mut count = 0_usize;
    for &s in scores {
        if s > 0 {
            ln_sum += (s as f64).ln();
            count += 1;
        }
    }
    if count == 0 {
        return None;
    }
    Some(round_half_away((ln_sum / count as f64).exp()).max(1))
}

/// 加权几何平均（1:1 对齐上游 `PerfFormula.cs`：`1000 * exp(Σ w·ln(r) / Σ w)`）。
pub fn weighted_geometric_mean(items: &[(f64 /* weight */, f64 /* clamped_ratio */)]) -> Option<u32> {
    let mut log_sum = 0.0_f64;
    let mut weight_sum = 0.0_f64;
    for &(w, r) in items {
        if w > 0.0 && r > 0.0 && r.is_finite() {
            log_sum += w * r.ln();
            weight_sum += w;
        }
    }
    if weight_sum <= 0.0 {
        return None;
    }
    Some(round_half_away(PERF_REFERENCE * (log_sum / weight_sum).exp()))
}

/// 格式化毫秒时长为紧凑文案（`<1000ms` 显示 `420ms`，否则 `2.10s`）。
fn format_duration_ms(ms: u64) -> String {
    if ms >= 1000 {
        format!("{:.2}s", ms as f64 / 1000.0)
    } else {
        format!("{ms}ms")
    }
}

/// 上游 `PerfFormula.cs` 工具成功率映射：`S = clamp((pct/100) / 0.95, 0.05, 20.0) * 1000`。
pub fn score_tool_success_pct(pct: f64) -> u32 {
    let ratio = ((pct.clamp(0.0, 100.0) / 100.0) / 0.95).clamp(PERF_RATIO_LOW, PERF_RATIO_HIGH);
    round_half_away(PERF_REFERENCE * ratio)
}

/// 上游 `PerfFormula.cs` 缓存命中映射：`H = clamp((pct/100) / 0.95, 0.05, 20.0) * 1000`。
pub fn score_cache_hit_pct(pct: f64) -> u32 {
    let ratio = ((pct.clamp(0.0, 100.0) / 100.0) / 0.95).clamp(PERF_RATIO_LOW, PERF_RATIO_HIGH);
    round_half_away(PERF_REFERENCE * ratio)
}

/// 浮点中位数（P50），对齐上游 `PerfEvaluator.Median`。
fn compute_median_f64(samples: &[u64]) -> Option<f64> {
    if samples.is_empty() {
        return None;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let n = sorted.len();
    if n % 2 == 1 {
        Some(sorted[n / 2] as f64)
    } else {
        Some((sorted[n / 2 - 1] as f64 + sorted[n / 2] as f64) / 2.0)
    }
}

/// 1:1 对齐上游 `PerfEvaluator.UnionLength`：计算若干闭开区间并集总毫秒数。
fn union_length_ms(intervals: &mut [(i64, i64)]) -> u64 {
    intervals.sort_unstable();
    let mut total: i64 = 0;
    let mut cur_start: Option<i64> = None;
    let mut cur_end: i64 = 0;
    for &(s, e) in intervals.iter() {
        if e <= s {
            continue;
        }
        match cur_start {
            Some(open) if s > cur_end => {
                total = total.saturating_add(cur_end - open);
                cur_start = Some(s);
                cur_end = e;
            }
            Some(_) => {
                cur_end = cur_end.max(e);
            }
            None => {
                cur_start = Some(s);
                cur_end = e;
            }
        }
    }
    if let Some(open) = cur_start {
        total = total.saturating_add(cur_end - open);
    }
    total.max(0) as u64
}

/// 统一「1000 = 参考基准，无上限」Agent 性能详情构造输入（1:1 对齐上游 `PerfSources.cs` + `PerfFormula.cs` + `PerfEvaluator.cs`）。
#[derive(Debug, Clone)]
pub struct AgentPerfInput<'a> {
    pub source_id: &'a str,
    pub output_tokens: u64,
    pub thinking_tokens: u64,
    pub thinking_measured_ms: u64,
    pub thinking_samples: u32,
    pub total_input_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_samples: u32,
    pub measured_ms: u64,
    pub active_ms: u64,
    pub timed_requests: u32,
    pub ttft_samples_ms: &'a [u64],
    pub tool_durations_ms: &'a [u64],
    pub total_tools: u32,
    pub tool_failed: u32,
    pub host_name: String,
    pub source_name: String,
    pub base_model: String,
    pub full_model: String,
}

/// 1:1 对齐上游 `PerfSources.cs` + `PerfFormula.cs` + `PerfEvaluator.cs` 加权几何平均 [`AgentPerfDetail`]：
/// - `MinSamples = 3`、`SampleSize = 20`、`ProvisionalBelow = 10`、`WindowMs = 30m`
/// - `PerfFormula.Order`: `T (0.30)`, `L (0.20)`, `N (0.15)`, `R (0.10)`, `H (0.10)`, `U (0.10)`, `S (0.05)`
/// - Antigravity 仅计 `T / R / H`，`L / N / U / S` 严格标记 `NotRecorded`（不计分、不扣分）
/// - 分组输出：`speed_metrics = [输出吞吐(T), 首段延迟 P50(L), 思考速度(R)]`、`efficiency_metrics = [行动节奏(N), 工具耗时(U), 工具成功率(S), 缓存命中(H)]`
pub fn compute_agent_perf_detail(input: AgentPerfInput<'_>) -> AgentPerfDetail {
    let records_latency = perf_source_records_latency(input.source_id);
    let records_actions = perf_source_records_actions(input.source_id);
    let records_reasoning = perf_source_records_reasoning(input.source_id);
    let records_cache = perf_source_records_cache(input.source_id);

    let src_display = if input.source_name.is_empty() {
        if input.source_id.eq_ignore_ascii_case("antigravity") {
            "Antigravity"
        } else {
            "当前来源"
        }
    } else {
        input.source_name.as_str()
    };
    let not_recorded_note = format!("{src_display} 不记录这项数据，所以不计入分数，也不会扣分。");
    let few_samples_note = |cnt: u32| -> String {
        format!("样本不足（当前 {cnt}/{PERF_MIN_SAMPLES} 笔），不计入分数，也不会扣分。")
    };

    let has_min_turns = input.timed_requests >= PERF_MIN_SAMPLES;

    // T (0.30): 输出吞吐 — 50 tok/s = 1,000（下限 0.01，无上限）
    let (output_tok_s, out_ratio, out_item) =
        if has_min_turns && input.measured_ms > 0 && input.output_tokens > 0 {
            let rate = input.output_tokens as f64 / (input.measured_ms as f64 / 1000.0);
            let ratio = (rate / 50.0).max(PERF_THROUGHPUT_FLOOR);
            let score = round_half_away(PERF_REFERENCE * ratio);
            (
                Some(rate),
                Some(ratio),
                PerfMetricItem {
                    label: "输出吞吐".to_string(),
                    value_text: format_speed(rate),
                    raw_value: Some(rate),
                    score: Some(score),
                    note: "参考 50 tok/s = 1,000".to_string(),
                },
            )
        } else {
            (
                None,
                None,
                PerfMetricItem {
                    label: "输出吞吐".to_string(),
                    value_text: "样本不足".to_string(),
                    raw_value: None,
                    score: None,
                    note: few_samples_note(input.timed_requests),
                },
            )
        };

    // L (0.20): 首段延迟 P50 — 5.0s = 1,000（分母下限 250ms，夹紧 [0.05, 20.0]）
    let (ttft_p50_ms, ttft_ratio, ttft_item) = if !records_latency {
        (
            None,
            None,
            PerfMetricItem {
                label: "首段延迟 P50".to_string(),
                value_text: "不记录".to_string(),
                raw_value: None,
                score: None,
                note: not_recorded_note.clone(),
            },
        )
    } else {
        let valid_ttft: Vec<u64> = input
            .ttft_samples_ms
            .iter()
            .copied()
            .filter(|&ms| ms <= PERF_TOOL_MAX_MS as u64)
            .collect();
        if has_min_turns && valid_ttft.len() >= PERF_MIN_SAMPLES as usize {
            let p50 = compute_median_f64(&valid_ttft).unwrap_or(0.0);
            let ratio = (5000.0 / p50.max(250.0)).clamp(PERF_RATIO_LOW, PERF_RATIO_HIGH);
            let score = round_half_away(PERF_REFERENCE * ratio);
            let p50_u64 = p50.round() as u64;
            (
                Some(p50_u64),
                Some(ratio),
                PerfMetricItem {
                    label: "首段延迟 P50".to_string(),
                    value_text: format_duration_ms(p50_u64),
                    raw_value: Some(p50),
                    score: Some(score),
                    note: "参考 5.0s = 1,000".to_string(),
                },
            )
        } else {
            (
                None,
                None,
                PerfMetricItem {
                    label: "首段延迟 P50".to_string(),
                    value_text: "样本不足".to_string(),
                    raw_value: None,
                    score: None,
                    note: few_samples_note(valid_ttft.len() as u32),
                },
            )
        }
    };

    // R (0.10): 思考速度 — 20 tok/s = 1,000（仅计含思考输出的轮次时长，夹紧 [0.05, 20.0]）
    let (thinking_tok_s, think_ratio, think_item) = if !records_reasoning {
        (
            None,
            None,
            PerfMetricItem {
                label: "思考速度".to_string(),
                value_text: "不记录".to_string(),
                raw_value: None,
                score: None,
                note: not_recorded_note.clone(),
            },
        )
    } else if has_min_turns
        && input.thinking_samples >= PERF_MIN_SAMPLES
        && input.thinking_measured_ms > 0
        && input.thinking_tokens > 0
    {
        let rate = input.thinking_tokens as f64 / (input.thinking_measured_ms as f64 / 1000.0);
        let ratio = (rate / 20.0).clamp(PERF_RATIO_LOW, PERF_RATIO_HIGH);
        let score = round_half_away(PERF_REFERENCE * ratio);
        (
            Some(rate),
            Some(ratio),
            PerfMetricItem {
                label: "思考速度".to_string(),
                value_text: format_speed(rate),
                raw_value: Some(rate),
                score: Some(score),
                note: "参考 20 tok/s = 1,000".to_string(),
            },
        )
    } else {
        (
            None,
            None,
            PerfMetricItem {
                label: "思考速度".to_string(),
                value_text: "样本不足".to_string(),
                raw_value: None,
                score: None,
                note: few_samples_note(input.thinking_samples),
            },
        )
    };

    // N (0.15): 行动节奏 — 3.0 次/分 = 1,000（工具调用次数 / 活跃区间并集分钟数，夹紧 [0.05, 20.0]）
    let (action_ratio, action_item) = if !records_actions {
        (
            None,
            PerfMetricItem {
                label: "行动节奏".to_string(),
                value_text: "不记录".to_string(),
                raw_value: None,
                score: None,
                note: not_recorded_note.clone(),
            },
        )
    } else if has_min_turns && input.total_tools >= PERF_MIN_SAMPLES && input.active_ms > 0 {
        let rate_per_min = input.total_tools as f64 / (input.active_ms as f64 / 60_000.0);
        let ratio = (rate_per_min / 3.0).clamp(PERF_RATIO_LOW, PERF_RATIO_HIGH);
        let score = round_half_away(PERF_REFERENCE * ratio);
        (
            Some(ratio),
            PerfMetricItem {
                label: "行动节奏".to_string(),
                value_text: format!("{rate_per_min:.1} 次/分"),
                raw_value: Some(rate_per_min),
                score: Some(score),
                note: "参考 3.0 次/分 = 1,000".to_string(),
            },
        )
    } else {
        (
            None,
            PerfMetricItem {
                label: "行动节奏".to_string(),
                value_text: "样本不足".to_string(),
                raw_value: None,
                score: None,
                note: few_samples_note(input.total_tools),
            },
        )
    };

    // U (0.10): 工具耗时 — 400ms = 1,000（几何平均，单次下限 ToolFloorMs = 50ms，夹紧 [0.05, 20.0]）
    let (tool_p50_ms, tool_dur_ratio, tool_dur_item) = if !records_actions {
        (
            None,
            None,
            PerfMetricItem {
                label: "工具耗时".to_string(),
                value_text: "不记录".to_string(),
                raw_value: None,
                score: None,
                note: not_recorded_note.clone(),
            },
        )
    } else {
        let valid_tool_durs: Vec<u64> = input
            .tool_durations_ms
            .iter()
            .copied()
            .filter(|&ms| ms <= PERF_TOOL_MAX_MS as u64)
            .collect();
        if has_min_turns && valid_tool_durs.len() >= PERF_MIN_SAMPLES as usize {
            let log_sum: f64 = valid_tool_durs
                .iter()
                .map(|&ms| (ms.max(PERF_TOOL_FLOOR_MS) as f64).ln())
                .sum();
            let geom_ms = (log_sum / valid_tool_durs.len() as f64).exp();
            let ratio = (400.0 / geom_ms).clamp(PERF_RATIO_LOW, PERF_RATIO_HIGH);
            let score = round_half_away(PERF_REFERENCE * ratio);
            let geom_u64 = geom_ms.round() as u64;
            (
                Some(geom_u64),
                Some(ratio),
                PerfMetricItem {
                    label: "工具耗时".to_string(),
                    value_text: format_duration_ms(geom_u64),
                    raw_value: Some(geom_ms),
                    score: Some(score),
                    note: "参考 400ms = 1,000".to_string(),
                },
            )
        } else {
            (
                None,
                None,
                PerfMetricItem {
                    label: "工具耗时".to_string(),
                    value_text: "样本不足".to_string(),
                    raw_value: None,
                    score: None,
                    note: few_samples_note(valid_tool_durs.len() as u32),
                },
            )
        }
    };

    // S (0.05): 工具成功率 — 95% = 1,000（夹紧 [0.05, 20.0]）
    let (tool_success_pct, tool_succ_ratio, tool_succ_item) = if !records_actions {
        (
            None,
            None,
            PerfMetricItem {
                label: "工具成功率".to_string(),
                value_text: "不记录".to_string(),
                raw_value: None,
                score: None,
                note: not_recorded_note.clone(),
            },
        )
    } else if has_min_turns && input.total_tools >= PERF_MIN_SAMPLES {
        let ok = input.total_tools.saturating_sub(input.tool_failed);
        let frac = (ok as f64 / input.total_tools as f64).clamp(0.0, 1.0);
        let pct = frac * 100.0;
        let ratio = (frac / 0.95).clamp(PERF_RATIO_LOW, PERF_RATIO_HIGH);
        let score = round_half_away(PERF_REFERENCE * ratio);
        (
            Some(pct),
            Some(ratio),
            PerfMetricItem {
                label: "工具成功率".to_string(),
                value_text: if input.tool_failed == 0 {
                    format!("{pct:.0}%")
                } else {
                    format!("{pct:.1}%")
                },
                raw_value: Some(pct),
                score: Some(score),
                note: format!("参考 95% = 1,000 ({ok}/{} 成功)", input.total_tools),
            },
        )
    } else {
        (
            None,
            None,
            PerfMetricItem {
                label: "工具成功率".to_string(),
                value_text: "样本不足".to_string(),
                raw_value: None,
                score: None,
                note: few_samples_note(input.total_tools),
            },
        )
    };

    // H (0.10): 缓存命中 — 95% = 1,000（夹紧 [0.05, 20.0]）
    let (cache_hit_pct, cache_ratio, cache_item) = if !records_cache {
        (
            None,
            None,
            PerfMetricItem {
                label: "缓存命中".to_string(),
                value_text: "不记录".to_string(),
                raw_value: None,
                score: None,
                note: not_recorded_note,
            },
        )
    } else if has_min_turns && input.cache_samples >= PERF_MIN_SAMPLES && input.total_input_tokens > 0
    {
        let frac = (input.cached_input_tokens as f64 / input.total_input_tokens as f64)
            .clamp(0.0, 1.0);
        let pct = frac * 100.0;
        let ratio = (frac / 0.95).clamp(PERF_RATIO_LOW, PERF_RATIO_HIGH);
        let score = round_half_away(PERF_REFERENCE * ratio);
        (
            Some(pct),
            Some(ratio),
            PerfMetricItem {
                label: "缓存命中".to_string(),
                value_text: format!("{pct:.1}%"),
                raw_value: Some(pct),
                score: Some(score),
                note: "参考 95% = 1,000".to_string(),
            },
        )
    } else {
        (
            None,
            None,
            PerfMetricItem {
                label: "缓存命中".to_string(),
                value_text: "样本不足".to_string(),
                raw_value: None,
                score: None,
                note: few_samples_note(input.cache_samples),
            },
        )
    };

    // UI 分组顺序严格对齐 #153：
    // 速度: [输出吞吐(T), 首段延迟 P50(L), 思考速度(R)]
    // 效率: [行动节奏(N), 工具耗时(U), 工具成功率(S), 缓存命中(H)]
    let speed_metrics = vec![out_item, ttft_item, think_item];
    let efficiency_metrics = vec![action_item, tool_dur_item, tool_succ_item, cache_item];

    let mut speed_weighted = Vec::with_capacity(3);
    if let Some(r) = out_ratio {
        speed_weighted.push((0.30, r));
    }
    if let Some(r) = ttft_ratio {
        speed_weighted.push((0.20, r));
    }
    if let Some(r) = think_ratio {
        speed_weighted.push((0.10, r));
    }

    let mut eff_weighted = Vec::with_capacity(4);
    if let Some(r) = action_ratio {
        eff_weighted.push((0.15, r));
    }
    if let Some(r) = tool_dur_ratio {
        eff_weighted.push((0.10, r));
    }
    if let Some(r) = tool_succ_ratio {
        eff_weighted.push((0.05, r));
    }
    if let Some(r) = cache_ratio {
        eff_weighted.push((0.10, r));
    }

    // 总分按上游 `PerfFormula.Order`（[T, L, N, R, H, U, S]）顺序累加
    let mut all_weighted = Vec::with_capacity(7);
    if let Some(r) = out_ratio {
        all_weighted.push((0.30, r));
    }
    if let Some(r) = ttft_ratio {
        all_weighted.push((0.20, r));
    }
    if let Some(r) = action_ratio {
        all_weighted.push((0.15, r));
    }
    if let Some(r) = think_ratio {
        all_weighted.push((0.10, r));
    }
    if let Some(r) = cache_ratio {
        all_weighted.push((0.10, r));
    }
    if let Some(r) = tool_dur_ratio {
        all_weighted.push((0.10, r));
    }
    if let Some(r) = tool_succ_ratio {
        all_weighted.push((0.05, r));
    }

    let speed_score = weighted_geometric_mean(&speed_weighted);
    let efficiency_score = weighted_geometric_mean(&eff_weighted);
    let total_score = weighted_geometric_mean(&all_weighted).unwrap_or(0);
    let multiplier = total_score as f64 / PERF_REFERENCE;
    let verdict = if total_score == 0 {
        "样本不足"
    } else if total_score >= 1800 {
        "极快"
    } else if total_score >= 1200 {
        "较快"
    } else if total_score >= 800 {
        "稳健"
    } else {
        "偏慢"
    }
    .to_string();

    let slowest_dim = speed_metrics
        .iter()
        .chain(efficiency_metrics.iter())
        .filter_map(|m| m.score.map(|sc| (sc, m.label.as_str())))
        .min_by_key(|(sc, _)| *sc)
        .map(|(_, lbl)| lbl.to_string())
        .unwrap_or_default();

    AgentPerfDetail {
        total_score,
        multiplier,
        preliminary: input.timed_requests < PERF_PROVISIONAL_BELOW,
        vs_usual_pct: None,
        verdict,
        slowest_dim,
        speed_metrics,
        efficiency_metrics,
        speed_score,
        efficiency_score,
        output_tok_s,
        ttft_p50_ms,
        thinking_tok_s,
        tool_p50_ms,
        tool_success_pct,
        cache_hit_pct,
        timed_requests: input.timed_requests,
        total_tools: input.total_tools,
        tool_failed: input.tool_failed,
        host_name: input.host_name,
        source_name: input.source_name,
        base_model: input.base_model,
        full_model: input.full_model,
        window_label: "近 30 分钟最近 20 笔".to_string(),
    }
}

/// 兼容旧签名的便捷 Agent 性能评分封装（直接复用统一 1000 基准几何平均引擎）。
pub fn compute_agent_score(
    avg_output_tok_s: f64,
    output_tokens: u64,
    total_input_tokens: u64,
    cached_input_tokens: u64,
    tool_calls: u64,
    tool_failures: u64,
) -> u32 {
    let measured_ms = if avg_output_tok_s > 0.0 && output_tokens > 0 {
        ((output_tokens as f64 / avg_output_tok_s) * 1000.0).round() as u64
    } else {
        0
    };
    let source_id = if tool_calls > 0 {
        "claude-code"
    } else {
        "antigravity"
    };
    compute_agent_perf_detail(AgentPerfInput {
        source_id,
        output_tokens,
        thinking_tokens: 0,
        thinking_measured_ms: 0,
        thinking_samples: 0,
        total_input_tokens,
        cached_input_tokens,
        cache_samples: if total_input_tokens > 0 { 10 } else { 0 },
        measured_ms,
        active_ms: 0,
        timed_requests: if measured_ms > 0 { 10 } else { 0 },
        ttft_samples_ms: &[],
        tool_durations_ms: &[],
        total_tools: tool_calls.min(u32::MAX as u64) as u32,
        tool_failed: tool_failures.min(u32::MAX as u64) as u32,
        host_name: String::new(),
        source_name: String::new(),
        base_model: String::new(),
        full_model: String::new(),
    })
    .total_score
}

/// 实时曲线单秒采样点（支持实线完成值 + 在途虚线估算尾段）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChartPoint {
    pub epoch_sec: i64,
    /// 已完成请求摊派后的 5s EMA 平滑速率（tok/s）
    pub solid_tok_s: f64,
    /// 叠加在途 `status = 8` 估算后的速率（tok/s）
    pub estimated_tok_s: f64,
    /// 是否属于右侧虚线估算尾段（存在在途估算增量）
    pub is_estimated_tail: bool,
}

/// 闭窗状态专用的极速任务栏胶囊摘要（不建 Agent 树、不跑 PerfDetail、不构建 300 点曲线，耗时 <0.05ms）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CapsuleSummary {
    pub now_ms: i64,
    /// 当前实测平滑速率（tok/s）
    pub live_tok_s: f64,
    /// 含在途估算的即时总速率（tok/s）
    pub estimated_live_tok_s: f64,
    pub redline_output: f64,
    /// 相对 `redline_output` 的归一化比例（`0.0..=1.0`）
    pub redline_ratio: f64,
    pub tier: SpeedTier,
    pub generating_count: u32,
    pub active_tools: u32,
    pub is_estimating: bool,
    pub show_vehicle_tier: bool,
}

/// 供 Direct2D 面板与 WinShun 查询直接消费的完整仪表盘快照。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DashboardSnapshot {
    pub now_ms: i64,
    /// 当前实测平滑速率（tok/s）
    pub live_tok_s: f64,
    /// 含在途 `status=8` 估算的即时总速率（tok/s）
    pub estimated_live_tok_s: f64,
    pub redline_output: f64,
    pub tier: SpeedTier,
    pub generating_count: u32,
    pub active_tools: u32,
    pub chart_seconds: usize,
    pub chart_points: Vec<ChartPoint>,
    /// 仅当活跃来源 ≥ 2 时为 `true`，单源自动隐藏「来源」栏
    pub show_sources_section: bool,
    pub sources: Vec<SourceSummary>,
    pub hosts: Vec<HostSummary>,
    pub agent_tree: Vec<LiveAgentNode>,
    pub today: TodaySummary,
    pub show_vehicle_tier: bool,
    pub show_cost: bool,
    pub show_quota: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota: Option<crate::quota::QuotaSnapshot>,
}

#[derive(Debug, Clone)]
struct SourceMeta {
    display_name: String,
    color_rgb: u32,
}

#[derive(Debug, Clone, Default)]
struct AgentDailyStats {
    source_id: String,
    host: String,
    parent_id: Option<String>,
    root_id: Option<String>,
    display_name: String,
    role: Option<String>,
    base_model: String,
    model: String,
    effort: Option<String>,
    output_tokens: u64,
    measured_output_tokens: u64,
    input_tokens: u64,
    cached_tokens: u64,
    requests: u64,
    measured_ms: u64,
    tool_calls: u64,
    tool_failures: u64,
    last_active_ms: i64,
}

#[derive(Debug, Clone, Default)]
struct HostDailyStats {
    output_tokens: u64,
    input_tokens: u64,
    cached_tokens: u64,
    requests: u64,
    cost_usd: f64,
    unpriced_requests: u64,
}

#[derive(Debug, Clone, Default)]
struct SourceDailyStats {
    output_tokens: u64,
    requests: u64,
    cost_usd: f64,
}

/// 1:1 对齐上游 `SpeedMath.TryGetSpeedInterval`：
/// 超过 15 分钟或负跨度不计入速度；短于 500ms 的有效响应向左拓宽为 `[end - 500, end]`。
fn try_get_speed_interval(start_ms: i64, end_ms: i64) -> Option<(i64, i64)> {
    let span = end_ms.checked_sub(start_ms)?;
    if span < 0 || span > MAX_INTERVAL_MS {
        return None;
    }
    let eff_start = if span >= MIN_DURATION_MS {
        start_ms
    } else {
        end_ms.saturating_sub(MIN_DURATION_MS)
    };
    Some((eff_start, end_ms))
}

/// 保留近 30 分钟内的有效已测量完成请求（1:1 对齐上游 `SpeedEngine.cs` `_responses` / `Stored` + `PerfEvaluator.cs` 评分采样）。
#[derive(Debug, Clone)]
struct StoredMeasuredTurn {
    source_id: String,
    host: String,
    conversation_id: String,
    response_key: String,
    base_model: String,
    full_model: String,
    /// 经 `SpeedMath.TryGetSpeedInterval` 拓宽后的有效起点
    start_ms: i64,
    end_ms: i64,
    duration_ms: u64,
    output_tokens: u64,
    thinking_tokens: u64,
    total_input_tokens: u64,
    cache_read_tokens: u64,
    ttft_ms: Option<u64>,
}

/// 每个 Agent 保留最近 64 条已完成工具调用（1:1 对齐上游 `PerfFormula.ToolCap = 64`）。
#[derive(Debug, Clone)]
struct StoredToolCall {
    at_ms: i64,
    result_ms: i64,
    failed: bool,
}

/// 跨源实时速率与今日汇总聚合引擎（1:1 逐行直译上游 `SpeedEngine.cs`、`SpeedMath.cs`、`TodayLedger.cs`、`AgentList.cs` 与 `PerfFormula.cs`）。
pub struct MetricsEngine {
    config: MetricsConfig,
    price_table: crate::pricing::SharedPriceTable,
    current_date: String,
    /// 跨所有源与主机的全局 Fork 去重集合
    seen_response_ids: HashSet<u64>,
    /// 防止同一 `(host, cid, step_idx)` 工具事件重复计数
    seen_completed_tools: HashSet<(String, String, i64)>,
    /// 注册的源元信息
    source_meta: HashMap<String, SourceMeta>,
    /// 主机连接状态
    host_statuses: HashMap<String, HostConnectionStatus>,
    /// 今日各维度累计
    today: TodaySummary,
    today_measured_output: u64,
    today_decode_output: u64,
    today_decode_ms: u64,
    today_ttft_ms_sum: u64,
    today_ttft_count: u64,
    hosts_daily: HashMap<String, HostDailyStats>,
    sources_daily: HashMap<String, SourceDailyStats>,
    agents_daily: HashMap<String, AgentDailyStats>,
    /// 源最近上报的实时 Agent 节点（承载上游 `AgentPhase`、`InFlightStartMs`、`LastLineMs`）
    live_nodes: HashMap<String, LiveAgentNode>,
    /// 近 30 分钟内已测量的有效完成请求（直接用于精确连续 `3000ms` 滑窗、`BuildHistory`、`RecentSpeeds`、`Fallback` 与 `PerfEvaluator`）
    recent_measured: Vec<StoredMeasuredTurn>,
    /// 每 Agent 最近 64 条已完成工具调用（供支持 `RecordsActions` 的数据源计算 `N / U / S`）
    recent_tools: HashMap<String, Vec<StoredToolCall>>,
    /// 每个 Agent 最近一笔已完成响应的 `end_ms`（用于 `estimateStart = max(inFlightStartMs, latestEndMs)`）
    agent_latest_end_ms: HashMap<String, i64>,
    /// 今日全部活跃秒的 `[start', end]` 摊派汇总（按 3 桶滑动平均计算全天真实 `day_peak`，对齐 `TodayLedger`）
    today_sec_totals: HashMap<i64, f64>,
    /// 实时观测峰值及时间（对齐 `SpeedEngine._liveMaxOutput`）
    live_max_output: f64,
    live_max_output_at_ms: Option<i64>,
    /// 上次刷新实测峰值事件时间（对齐上游 `PeakCooldownMs = 60s`）
    last_peak_event_ms: Option<i64>,
    /// 状态变更版本号（用于 `snapshot_cached` 100ms 防重复构树）
    state_version: u64,
    quota: Option<crate::quota::QuotaSnapshot>,
    cached_snapshot: Option<(i64, u64, DashboardSnapshot)>,
}

impl MetricsEngine {
    pub fn new(config: MetricsConfig) -> Self {
        Self::with_price_table(config, crate::pricing::SharedPriceTable::bundled())
    }

    pub fn with_price_table(
        config: MetricsConfig,
        price_table: crate::pricing::SharedPriceTable,
    ) -> Self {
        Self {
            config,
            price_table,
            current_date: String::new(),
            seen_response_ids: HashSet::new(),
            seen_completed_tools: HashSet::new(),
            source_meta: HashMap::new(),
            host_statuses: HashMap::new(),
            today: TodaySummary::default(),
            today_measured_output: 0,
            today_decode_output: 0,
            today_decode_ms: 0,
            today_ttft_ms_sum: 0,
            today_ttft_count: 0,
            hosts_daily: HashMap::new(),
            sources_daily: HashMap::new(),
            agents_daily: HashMap::new(),
            live_nodes: HashMap::new(),
            recent_measured: Vec::new(),
            recent_tools: HashMap::new(),
            agent_latest_end_ms: HashMap::new(),
            today_sec_totals: HashMap::new(),
            live_max_output: 0.0,
            live_max_output_at_ms: None,
            last_peak_event_ms: None,
            state_version: 0,
            quota: None,
            cached_snapshot: None,
        }
    }

    pub fn config(&self) -> &MetricsConfig {
        &self.config
    }

    pub fn config_mut(&mut self) -> &mut MetricsConfig {
        self.state_version = self.state_version.wrapping_add(1);
        self.cached_snapshot = None;
        &mut self.config
    }

    pub fn set_quota(&mut self, quota: Option<crate::quota::QuotaSnapshot>) -> bool {
        if self.quota != quota {
            self.quota = quota;
            self.state_version = self.state_version.wrapping_add(1);
            self.cached_snapshot = None;
            true
        } else {
            false
        }
    }

    /// 注册数据源元信息（展示名与颜色）。
    pub fn register_source_meta(&mut self, id: &str, display_name: &str, color_rgb: u32) {
        self.source_meta.insert(
            id.to_string(),
            SourceMeta {
                display_name: display_name.to_string(),
                color_rgb,
            },
        );
    }

    /// 轮询并吸收一个 [`AgentSource`] 实例的增量数据。
    pub fn poll_and_ingest(&mut self, source: &mut dyn AgentSource, now_ms: i64) {
        self.register_source_meta(source.id(), source.display_name(), source.color_rgb());
        let turns = source.poll_incremental();
        let tools = source.poll_tool_events();
        let active = source.active_agents();
        let statuses = source.host_statuses();
        self.ingest_batch(source.id(), turns, tools, active, statuses, now_ms);
    }

    /// 纯内存批量吸收接口（便于确定性单元测试与多源合并）。
    pub fn ingest_batch(
        &mut self,
        source_id: &str,
        turns: Vec<TurnSample>,
        tools: Vec<ToolCallSample>,
        active_agents: Vec<LiveAgentNode>,
        statuses: Vec<HostConnectionStatus>,
        now_ms: i64,
    ) {
        self.ensure_today(now_ms);

        for st in statuses {
            self.host_statuses.insert(st.host.clone(), st);
        }

        // 先刷新本源上报的实时节点快照（1:1 承接上游 `AgentInfo`：phase / in_flight_start_ms / last_line_ms）
        let has_live_snapshot = !active_agents.is_empty();
        if has_live_snapshot {
            self.live_nodes.retain(|_, n| n.source_id != source_id);
        }
        for mut node in active_agents {
            // 兼容未显式填写 `phase` / `last_line_ms` 的测试构造
            if node.phase == AgentPhase::Idle {
                if node.is_generating {
                    node.phase = AgentPhase::Generating;
                } else if node.active_tools > 0 {
                    node.phase = AgentPhase::Tools;
                }
            }
            if node.last_line_ms.is_none() && node.last_active_ms > 0 {
                node.last_line_ms = Some(node.last_active_ms);
            }
            let entry = self
                .agents_daily
                .entry(node.id.clone())
                .or_insert_with(|| AgentDailyStats {
                    source_id: node.source_id.clone(),
                    host: node.host.clone(),
                    parent_id: node.parent_id.clone(),
                    root_id: node.root_id.clone(),
                    display_name: node.display_name.clone(),
                    role: node.role.clone(),
                    model: node.model.clone(),
                    effort: node.effort.clone(),
                    last_active_ms: node.last_active_ms,
                    ..Default::default()
                });
            if !node.display_name.is_empty() {
                entry.display_name = node.display_name.clone();
            }
            if node.parent_id.is_some() {
                entry.parent_id = node.parent_id.clone();
            }
            if node.root_id.is_some() {
                entry.root_id = node.root_id.clone();
            }
            if !node.model.is_empty() {
                entry.model = node.model.clone();
            }
            if node.effort.is_some() {
                entry.effort = node.effort.clone();
            }
            entry.last_active_ms = entry.last_active_ms.max(node.last_active_ms);
            self.live_nodes.insert(node.id.clone(), node);
        }

        for turn in turns {
            self.ingest_turn(turn, now_ms);
        }

        for tool in tools {
            self.ingest_tool(tool);
        }

        // 定期清理超出 30 分钟保留窗的历史测量记录（对齐 `SpeedEngine.Evict`）
        let retention_cutoff = now_ms - RETENTION_MS;
        if self.recent_measured.len() > 2048 {
            self.recent_measured.retain(|r| r.end_ms >= retention_cutoff);
        }

        self.state_version = self.state_version.wrapping_add(1);
        self.cached_snapshot = None;
        self.update_peak_from_recent(now_ms);
    }

    fn ensure_today(&mut self, now_ms: i64) {
        let today_str = format_local_date(now_ms, self.config.tz_offset_secs);
        if self.current_date == today_str {
            return;
        }
        self.current_date = today_str.clone();
        self.today = TodaySummary {
            date: today_str,
            ..Default::default()
        };
        self.today_measured_output = 0;
        self.today_decode_output = 0;
        self.today_decode_ms = 0;
        self.today_ttft_ms_sum = 0;
        self.today_ttft_count = 0;
        self.hosts_daily.clear();
        self.sources_daily.clear();
        self.agents_daily.clear();
        self.seen_completed_tools.clear();
        self.today_sec_totals.clear();
        self.live_max_output = 0.0;
        self.live_max_output_at_ms = None;
        self.last_peak_event_ms = None;
        // 注意：保留 `seen_response_ids` 以避免跨午夜重扫旧库导致历史请求重复入账
    }

    fn ingest_turn(&mut self, turn: TurnSample, now_ms: i64) {
        if turn.status == TurnStatus::InFlight {
            // 兼容仅传 `TurnStatus::InFlight` 样本的旧单测/外部数据源：
            // 统一映射为该 Agent 的 `phase = Generating` + `in_flight_start_ms` + `last_line_ms`。
            let entry = self
                .live_nodes
                .entry(turn.conversation_id.clone())
                .or_insert_with(|| LiveAgentNode {
                    id: turn.conversation_id.clone(),
                    parent_id: turn.parent_conversation_id.clone(),
                    root_id: turn.root_conversation_id.clone(),
                    source_id: turn.source_id.clone(),
                    host: turn.host.clone(),
                    display_name: turn
                        .agent_name
                        .clone()
                        .or_else(|| turn.title.clone())
                        .unwrap_or_else(|| short_id(&turn.conversation_id)),
                    role: turn.agent_role.clone(),
                    model: turn.full_model.clone(),
                    effort: turn.effort.clone(),
                    phase: AgentPhase::Generating,
                    in_flight_start_ms: Some(turn.created_ms),
                    last_line_ms: Some(now_ms),
                    is_generating: true,
                    generating_count: 1,
                    active_tools: 0,
                    active_tool_names: Vec::new(),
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
                    last_active_ms: now_ms,
                    children: Vec::new(),
                });
            entry.phase = AgentPhase::Generating;
            entry.is_generating = true;
            entry.generating_count = 1;
            entry.in_flight_start_ms = Some(turn.created_ms);
            entry.last_line_ms = Some(entry.last_line_ms.map_or(now_ms, |prev| prev.max(now_ms)));
            entry.last_active_ms = entry.last_active_ms.max(now_ms);
            if !turn.full_model.is_empty() && turn.full_model != "unknown" {
                entry.model = turn.full_model.clone();
            }
            if turn.effort.is_some() {
                entry.effort = turn.effort.clone();
            }
            if !turn.base_model.is_empty() && turn.base_model != "unknown" {
                let ag = self
                    .agents_daily
                    .entry(turn.conversation_id.clone())
                    .or_insert_with(|| AgentDailyStats {
                        source_id: turn.source_id.clone(),
                        host: turn.host.clone(),
                        parent_id: turn.parent_conversation_id.clone(),
                        root_id: turn.root_conversation_id.clone(),
                        display_name: entry.display_name.clone(),
                        role: turn.agent_role.clone(),
                        base_model: turn.base_model.clone(),
                        model: turn.full_model.clone(),
                        effort: turn.effort.clone(),
                        last_active_ms: now_ms,
                        ..Default::default()
                    });
                ag.base_model = turn.base_model.clone();
            }
            return;
        }

        // 1:1 对齐上游 `AntigravityParser.cs`: 任何非开放态且 `HasTokens` 的轮次（含无 `t7` 或 `IsFailed`）
        // 均照常入账 token 与费用；仅当 `!is_failed && measured_ms > 0` 且通过 `SpeedMath.TryGetSpeedInterval` 时计入速度！
        if !turn.has_tokens() && turn.status != TurnStatus::Completed {
            return;
        }

        // 跨 Fork 去重（message_id -> response_id -> antigravity:{cid}:{idx}）
        let dedup_key = turn.dedup_key.or_else(|| {
            if !turn.response_id.is_empty() {
                Some(fnv1a_64(&turn.response_id))
            } else {
                None
            }
        });
        if let Some(dk) = dedup_key {
            if !self.seen_response_ids.insert(dk) {
                return;
            }
        }

        let end_ms = turn.completed_ms.unwrap_or(turn.created_ms);
        let latest_end = self
            .agent_latest_end_ms
            .entry(turn.conversation_id.clone())
            .or_insert(end_ms);
        if end_ms > *latest_end {
            *latest_end = end_ms;
        }

        // 1:1 `SpeedMath.TryGetSpeedInterval`: 短于 500ms 拓宽为 `[end - 500, end]`，超 15 分钟不计速度
        let speed_interval = if !turn.status.is_failed() && turn.measured_ms > 0 {
            try_get_speed_interval(turn.created_ms, end_ms)
        } else {
            None
        };
        let is_measured = speed_interval.is_some();
        let eff_measured_ms = speed_interval
            .map(|(s, e)| (e - s) as u64)
            .unwrap_or(0);

        if let Some((eff_start_ms, eff_end_ms)) = speed_interval {
            let cutoff = now_ms - RETENTION_MS;
            if eff_end_ms >= cutoff {
                self.recent_measured.push(StoredMeasuredTurn {
                    source_id: turn.source_id.clone(),
                    host: turn.host.clone(),
                    conversation_id: turn.conversation_id.clone(),
                    response_key: turn.response_id.clone(),
                    base_model: turn.base_model.clone(),
                    full_model: turn.full_model.clone(),
                    start_ms: eff_start_ms,
                    end_ms: eff_end_ms,
                    duration_ms: eff_measured_ms,
                    output_tokens: turn.output_tokens,
                    thinking_tokens: turn.thinking_tokens,
                    total_input_tokens: turn.total_input_tokens(),
                    cache_read_tokens: turn.cache_read_tokens,
                    ttft_ms: turn.ttft_ms,
                });
            }
            self.record_today_second_buckets(&turn, eff_start_ms, eff_end_ms, now_ms);
        }

        // 仅将归属今日的轮次计入今日汇总
        let turn_date = if !turn.local_date.is_empty() {
            turn.local_date.clone()
        } else {
            format_local_date(end_ms, self.config.tz_offset_secs)
        };
        if turn_date != self.current_date {
            return;
        }

        let total_in = turn.total_input_tokens();
        self.today.output_tokens = self.today.output_tokens.saturating_add(turn.output_tokens);
        self.today.thinking_tokens = self
            .today
            .thinking_tokens
            .saturating_add(turn.thinking_tokens);
        self.today.answer_tokens = self.today.answer_tokens.saturating_add(turn.answer_tokens);
        self.today.uncached_input_tokens = self
            .today
            .uncached_input_tokens
            .saturating_add(turn.uncached_input_tokens);
        self.today.cached_input_tokens = self
            .today
            .cached_input_tokens
            .saturating_add(turn.cache_read_tokens);
        self.today.input_tokens = self.today.input_tokens.saturating_add(total_in);
        self.today.requests = self.today.requests.saturating_add(1);
        if is_measured {
            self.today_measured_output = self
                .today_measured_output
                .saturating_add(turn.output_tokens);
            self.today.measured_ms = self.today.measured_ms.saturating_add(eff_measured_ms);
            if let Some(dms) = turn.decode_ms {
                if dms > 0 {
                    self.today_decode_output =
                        self.today_decode_output.saturating_add(turn.output_tokens);
                    self.today_decode_ms = self.today_decode_ms.saturating_add(dms);
                }
            }
            if let Some(ttft) = turn.ttft_ms {
                self.today_ttft_ms_sum = self.today_ttft_ms_sum.saturating_add(ttft);
                self.today_ttft_count = self.today_ttft_count.saturating_add(1);
            }
        }

        let model_id = if !turn.full_model.is_empty() && turn.full_model != "unknown" {
            turn.full_model.as_str()
        } else {
            turn.base_model.as_str()
        };
        let cost = self.price_table.price_usd_full(
            model_id,
            None,
            crate::pricing::TokenCounts {
                input: total_in,
                cached_input: turn.cache_read_tokens,
                cache_write_input: turn.cache_write_tokens,
                cache_write_1h_input: 0,
                output: turn.output_tokens,
            },
            Some(end_ms),
            false,
        );
        match cost {
            Some(usd) => self.today.cost_usd += usd,
            None => self.today.unpriced_requests = self.today.unpriced_requests.saturating_add(1),
        }

        // 主机维度累加
        let h = self.hosts_daily.entry(turn.host.clone()).or_default();
        h.output_tokens = h.output_tokens.saturating_add(turn.output_tokens);
        h.input_tokens = h.input_tokens.saturating_add(total_in);
        h.cached_tokens = h.cached_tokens.saturating_add(turn.cache_read_tokens);
        h.requests = h.requests.saturating_add(1);
        match cost {
            Some(usd) => h.cost_usd += usd,
            None => h.unpriced_requests = h.unpriced_requests.saturating_add(1),
        }

        // 来源维度累加
        let s = self
            .sources_daily
            .entry(turn.source_id.clone())
            .or_default();
        s.output_tokens = s.output_tokens.saturating_add(turn.output_tokens);
        s.requests = s.requests.saturating_add(1);
        if let Some(usd) = cost {
            s.cost_usd += usd;
        }

        // Agent 维度累加
        let ag = self
            .agents_daily
            .entry(turn.conversation_id.clone())
            .or_insert_with(|| AgentDailyStats {
                source_id: turn.source_id.clone(),
                host: turn.host.clone(),
                parent_id: turn.parent_conversation_id.clone(),
                root_id: turn.root_conversation_id.clone(),
                display_name: turn
                    .agent_name
                    .clone()
                    .or_else(|| turn.title.clone())
                    .unwrap_or_else(|| short_id(&turn.conversation_id)),
                role: turn.agent_role.clone(),
                base_model: turn.base_model.clone(),
                model: turn.full_model.clone(),
                effort: turn.effort.clone(),
                last_active_ms: turn.completed_ms.unwrap_or(turn.created_ms),
                ..Default::default()
            });
        if let Some(ref name) = turn.agent_name {
            if !name.is_empty() {
                ag.display_name = name.clone();
            }
        } else if let Some(ref title) = turn.title {
            if !title.is_empty() && ag.display_name == short_id(&turn.conversation_id) {
                ag.display_name = title.clone();
            }
        }
        if turn.parent_conversation_id.is_some() {
            ag.parent_id = turn.parent_conversation_id.clone();
        }
        if turn.root_conversation_id.is_some() {
            ag.root_id = turn.root_conversation_id.clone();
        }
        if !turn.base_model.is_empty() && turn.base_model != "unknown" {
            ag.base_model = turn.base_model.clone();
        }
        if !turn.full_model.is_empty() && turn.full_model != "unknown" {
            ag.model = turn.full_model.clone();
        }
        if turn.effort.is_some() {
            ag.effort = turn.effort.clone();
        }
        ag.output_tokens = ag.output_tokens.saturating_add(turn.output_tokens);
        ag.input_tokens = ag.input_tokens.saturating_add(total_in);
        ag.cached_tokens = ag.cached_tokens.saturating_add(turn.cache_read_tokens);
        ag.requests = ag.requests.saturating_add(1);
        if is_measured {
            ag.measured_output_tokens = ag
                .measured_output_tokens
                .saturating_add(turn.output_tokens);
            ag.measured_ms = ag.measured_ms.saturating_add(eff_measured_ms);
        }
        ag.last_active_ms = ag
            .last_active_ms
            .max(turn.completed_ms.unwrap_or(turn.created_ms));
    }

    fn ingest_tool(&mut self, tool: ToolCallSample) {
        if tool.is_active() {
            return;
        }
        let tool_date = if !tool.local_date.is_empty() {
            tool.local_date.clone()
        } else {
            format_local_date(tool.enqueued_ms, self.config.tz_offset_secs)
        };
        if tool_date != self.current_date {
            return;
        }
        let key = (tool.host.clone(), tool.conversation_id.clone(), tool.step_idx);
        if !self.seen_completed_tools.insert(key) {
            return;
        }
        self.today.tool_calls = self.today.tool_calls.saturating_add(1);
        if tool.failed {
            self.today.tool_failures = self.today.tool_failures.saturating_add(1);
        }
        let ag = self
            .agents_daily
            .entry(tool.conversation_id.clone())
            .or_insert_with(|| AgentDailyStats {
                source_id: tool.source_id.clone(),
                host: tool.host.clone(),
                display_name: short_id(&tool.conversation_id),
                last_active_ms: tool.ended_ms.unwrap_or(tool.enqueued_ms),
                ..Default::default()
            });
        ag.tool_calls = ag.tool_calls.saturating_add(1);
        if tool.failed {
            ag.tool_failures = ag.tool_failures.saturating_add(1);
        }
        if let Some(ended_ms) = tool.ended_ms {
            let dur = ended_ms.saturating_sub(tool.enqueued_ms);
            if dur >= 0 && dur <= PERF_TOOL_MAX_MS {
                let list = self
                    .recent_tools
                    .entry(tool.conversation_id.clone())
                    .or_default();
                list.push(StoredToolCall {
                    at_ms: tool.enqueued_ms,
                    result_ms: ended_ms,
                    failed: tool.failed,
                });
                if list.len() > PERF_TOOL_CAP {
                    let excess = list.len() - PERF_TOOL_CAP;
                    list.drain(0..excess);
                }
            }
        }
    }

    /// 1:1 对齐上游 `TodayLedger` / `SecondSeries.AddInterval`：将有效 `[eff_start, eff_end]` 摊派入今日秒桶，
    /// 并以 3 桶滑动平均 `(b[k-2] + b[k-1] + b[k]) / 3` 更新今日历史峰值。
    fn record_today_second_buckets(
        &mut self,
        turn: &TurnSample,
        eff_start_ms: i64,
        eff_end_ms: i64,
        now_ms: i64,
    ) {
        if turn.output_tokens == 0 || eff_end_ms <= eff_start_ms || turn.status.is_failed() {
            return;
        }
        let is_today_turn = {
            let td = if !turn.local_date.is_empty() {
                turn.local_date.as_str()
            } else {
                ""
            };
            td == self.current_date
                || format_local_date(eff_end_ms, self.config.tz_offset_secs) == self.current_date
        };
        if !is_today_turn {
            return;
        }

        let duration = (eff_end_ms - eff_start_ms) as f64;
        let now_sec = now_ms.div_euclid(1000);
        let first_sec = eff_start_ms.div_euclid(1000);
        let last_sec = (eff_end_ms - 1).max(eff_start_ms).div_euclid(1000);

        for sec in first_sec..=last_sec {
            if sec > now_sec + 2 {
                continue;
            }
            if format_local_date(sec * 1000, self.config.tz_offset_secs) != self.current_date {
                continue;
            }
            let overlap = overlap_ms(eff_start_ms, eff_end_ms, sec * 1000, sec * 1000 + 1000);
            if overlap <= 0 {
                continue;
            }
            let tokens = turn.output_tokens as f64 * (overlap as f64) / duration;
            *self.today_sec_totals.entry(sec).or_insert(0.0) += tokens;

            for check_sec in [sec, sec + 1, sec + 2] {
                if check_sec > now_sec + 2 {
                    continue;
                }
                let avg_3s = (self.today_sec_totals.get(&check_sec).copied().unwrap_or(0.0)
                    + self
                        .today_sec_totals
                        .get(&(check_sec - 1))
                        .copied()
                        .unwrap_or(0.0)
                    + self
                        .today_sec_totals
                        .get(&(check_sec - 2))
                        .copied()
                        .unwrap_or(0.0))
                    / (LIVE_WINDOW_SECS as f64);
                if avg_3s > self.today.day_peak_tok_s {
                    self.today.day_peak_tok_s = avg_3s;
                    let at_ms = (check_sec + 1) * 1000;
                    self.today.day_peak_epoch_ms = Some(at_ms);
                    self.today.day_peak_time_hhmm =
                        Some(format_local_hhmm(at_ms, self.config.tz_offset_secs));
                }
            }
        }
    }

    fn update_peak_from_recent(&mut self, now_ms: i64) {
        // 1:1 对齐上游 `SpeedEngine.UpdatePeak` + `PeakCooldownMs = 60s`（走零 HashMap 分配的极速路径）
        let (measured, estimated, _, _) = self.compute_live_totals_lite(now_ms);
        let live_output = measured + estimated;
        if live_output > self.live_max_output {
            self.live_max_output = live_output;
            self.live_max_output_at_ms = Some(now_ms);
        }
        if live_output > self.today.day_peak_tok_s {
            let cooldown_ok = self
                .last_peak_event_ms
                .map(|t| now_ms.saturating_sub(t) >= PEAK_COOLDOWN_MS)
                .unwrap_or(true);
            self.today.day_peak_tok_s = live_output;
            if cooldown_ok || self.today.day_peak_epoch_ms.is_none() {
                self.today.day_peak_epoch_ms = Some(now_ms);
                self.today.day_peak_time_hhmm =
                    Some(format_local_hhmm(now_ms, self.config.tz_offset_secs));
                self.last_peak_event_ms = Some(now_ms);
            }
        }
    }

    /// 闭窗极速路径：仅计算任务栏胶囊所需的 `measured_tok_s / estimated_tok_s / generating_count / active_tools`，
    /// 零主机/来源/Agent HashMap 分配、不构建 300 点曲线与 129 份 PerfDetail，耗时 `<0.05ms`。
    fn compute_live_totals_lite(&self, now_ms: i64) -> (f64, f64, u32, u32) {
        let retention_cutoff = now_ms - RETENTION_MS;
        let window_start = now_ms - LIVE_WINDOW_MS;
        let seconds = LIVE_WINDOW_MS as f64 / 1000.0;

        let mut generating_count: u32 = 0;
        let mut active_tools: u32 = 0;
        let mut any_estimable_gen = false;
        for node in self.live_nodes.values() {
            match node.effective_phase(now_ms) {
                AgentPhase::Generating => {
                    generating_count = generating_count.saturating_add(1);
                    if node.in_flight_start_ms.is_some()
                        && node
                            .last_line_ms
                            .map(|l| now_ms - l <= STALE_MS)
                            .unwrap_or(false)
                    {
                        any_estimable_gen = true;
                    }
                }
                AgentPhase::Tools => {
                    active_tools = active_tools.saturating_add(1);
                }
                AgentPhase::Idle => {}
            }
        }

        let mut measured_total = 0.0_f64;
        if !any_estimable_gen {
            // 无在途生成时无需排序与构建 RecentSpeeds，单遍线性扫完即止（<2µs）
            for r in &self.recent_measured {
                if r.end_ms < window_start || r.duration_ms == 0 {
                    continue;
                }
                let ov = overlap_ms(window_start, now_ms, r.start_ms, r.end_ms);
                if ov > 0 {
                    measured_total += r.output_tokens as f64 * (ov as f64 / r.duration_ms as f64);
                }
            }
            return (measured_total / seconds, 0.0, generating_count, active_tools);
        }

        let mut valid: Vec<&StoredMeasuredTurn> = Vec::with_capacity(self.recent_measured.len());
        for r in &self.recent_measured {
            if r.end_ms < retention_cutoff {
                continue;
            }
            valid.push(r);
            if r.duration_ms > 0 {
                let ov = overlap_ms(window_start, now_ms, r.start_ms, r.end_ms);
                if ov > 0 {
                    measured_total += r.output_tokens as f64 * (ov as f64 / r.duration_ms as f64);
                }
            }
        }

        valid.sort_by(|a, b| {
            b.end_ms
                .cmp(&a.end_ms)
                .then_with(|| a.response_key.cmp(&b.response_key))
        });
        let recent = Self::compute_recent_speeds(&valid, now_ms);

        let mut estimated_total = 0.0_f64;
        for agent in self.live_nodes.values() {
            if agent.effective_phase(now_ms) != AgentPhase::Generating {
                continue;
            }
            let Some(start) = agent.in_flight_start_ms else {
                continue;
            };
            let Some(last) = agent.last_line_ms else {
                continue;
            };
            if now_ms - last > STALE_MS {
                continue;
            }
            let daily_base = self
                .agents_daily
                .get(&agent.id)
                .map(|d| d.base_model.as_str());
            let speed = recent
                .get(&agent.id)
                .copied()
                .or_else(|| Self::compute_fallback_speed(&valid, now_ms, agent, daily_base));
            let Some(est_rate) = speed else {
                continue;
            };
            let est_start = self
                .agent_latest_end_ms
                .get(&agent.id)
                .map(|&own_end| start.max(own_end))
                .unwrap_or(start);
            if now_ms <= est_start {
                continue;
            }
            let ov = overlap_ms(window_start, now_ms, est_start, now_ms);
            if ov > 0 {
                estimated_total += est_rate * (ov as f64 / 1000.0);
            }
        }

        (
            measured_total / seconds,
            estimated_total / seconds,
            generating_count,
            active_tools,
        )
    }

    /// 闭窗极速胶囊摘要（供 `!panel_open` 路径直接驱动任务栏胶囊，不建树、不算 PerfDetail、不构 300 点曲线）。
    pub fn capsule_summary(&mut self, now_ms: i64) -> CapsuleSummary {
        self.ensure_today(now_ms);
        let (measured, estimated, generating_count, active_tools) =
            self.compute_live_totals_lite(now_ms);
        let live_tok_s = measured;
        let estimated_live_tok_s = measured + estimated;
        let tier_speed = estimated_live_tok_s.max(live_tok_s);

        // 同步维护今日实时峰值，确保开窗瞬间峰值准确无遗漏
        if tier_speed > self.live_max_output {
            self.live_max_output = tier_speed;
            self.live_max_output_at_ms = Some(now_ms);
        }
        if tier_speed > self.today.day_peak_tok_s {
            let cooldown_ok = self
                .last_peak_event_ms
                .map(|t| now_ms.saturating_sub(t) >= PEAK_COOLDOWN_MS)
                .unwrap_or(true);
            self.today.day_peak_tok_s = tier_speed;
            if cooldown_ok || self.today.day_peak_epoch_ms.is_none() {
                self.today.day_peak_epoch_ms = Some(now_ms);
                self.today.day_peak_time_hhmm =
                    Some(format_local_hhmm(now_ms, self.config.tz_offset_secs));
                self.last_peak_event_ms = Some(now_ms);
            }
        }

        let redline = self.config.redline_output.max(50.0);
        let redline_ratio = (tier_speed / redline).clamp(0.0, 1.0);
        let tier = SpeedTier::from_speed(tier_speed, self.config.redline_output);
        CapsuleSummary {
            now_ms,
            live_tok_s,
            estimated_live_tok_s,
            redline_output: self.config.redline_output,
            redline_ratio,
            tier,
            generating_count,
            active_tools,
            is_estimating: estimated > 1e-6 || generating_count > 0,
            show_vehicle_tier: self.config.show_vehicle_tier,
        }
    }

    /// 带 100ms 防抖缓存的完整仪表盘快照（用于 `panel_open == true` 或 RPC `query()`，避免同一 100ms 窗口重复构树）。
    pub fn snapshot_cached(&mut self, now_ms: i64) -> DashboardSnapshot {
        if let Some((cached_ms, cached_ver, ref snap)) = self.cached_snapshot {
            if cached_ver == self.state_version && now_ms.saturating_sub(cached_ms).abs() < 100 {
                return snap.clone();
            }
        }
        let snap = self.snapshot(now_ms);
        self.cached_snapshot = Some((now_ms, self.state_version, snap.clone()));
        snap
    }

    /// 1:1 逐行直译上游 `SpeedEngine.RecentSpeeds`（近 10 分钟每 Agent 最新 3 笔 `Σout / Σdur`）。
    fn compute_recent_speeds(
        valid_newest_first: &[&StoredMeasuredTurn],
        now_ms: i64,
    ) -> HashMap<String, f64> {
        let cutoff = now_ms - RECENT_WINDOW_MS;
        let mut sums: HashMap<&str, (usize, u64, u64)> = HashMap::new();
        for &r in valid_newest_first {
            if r.end_ms < cutoff {
                break;
            }
            let e = sums.entry(r.conversation_id.as_str()).or_insert((0, 0, 0));
            if e.0 >= RECENT_COUNT {
                continue;
            }
            e.0 += 1;
            e.1 = e.1.saturating_add(r.output_tokens);
            e.2 = e.2.saturating_add(r.duration_ms);
        }
        let mut result = HashMap::with_capacity(sums.len());
        for (aid, (_cnt, out_sum, dur_sum)) in sums {
            if dur_sum > 0 && out_sum > 0 {
                result.insert(aid.to_string(), out_sum as f64 / (dur_sum as f64 / 1000.0));
            }
        }
        result
    }

    /// 1:1 逐行直译上游 `SpeedEngine.Fallback`（近 30 分钟最新 10 笔，优先同完整模型 -> 同基模型 -> 同来源）。
    fn compute_fallback_speed(
        valid_newest_first: &[&StoredMeasuredTurn],
        now_ms: i64,
        agent: &LiveAgentNode,
        daily_base_model: Option<&str>,
    ) -> Option<f64> {
        let cutoff = now_ms - FALLBACK_WINDOW_MS;
        let sum_matching = |pred: &dyn Fn(&StoredMeasuredTurn) -> bool| -> Option<f64> {
            let mut cnt = 0_usize;
            let mut out_sum: u64 = 0;
            let mut dur_sum: u64 = 0;
            for &r in valid_newest_first {
                if r.end_ms < cutoff {
                    break;
                }
                if !pred(r) {
                    continue;
                }
                out_sum = out_sum.saturating_add(r.output_tokens);
                dur_sum = dur_sum.saturating_add(r.duration_ms);
                cnt += 1;
                if cnt >= FALLBACK_COUNT {
                    break;
                }
            }
            if cnt > 0 && dur_sum > 0 && out_sum > 0 {
                Some(out_sum as f64 / (dur_sum as f64 / 1000.0))
            } else {
                None
            }
        };

        if !agent.model.is_empty() && agent.model != "unknown" {
            if let Some(v) = sum_matching(&|r| r.full_model == agent.model) {
                return Some(v);
            }
        }
        let base_key = daily_base_model
            .filter(|s| !s.is_empty() && *s != "unknown")
            .map(str::to_string)
            .unwrap_or_else(|| infer_base_model_key(&agent.model));
        if !base_key.is_empty() && base_key != "unknown" {
            if let Some(v) = sum_matching(&|r| r.base_model == base_key) {
                return Some(v);
            }
        }
        sum_matching(&|r| r.source_id == agent.source_id)
    }

    /// 1:1 逐行直译上游 `SpeedEngine.Compute` 核心实时窗口计算（精确连续 `[nowMs - 3000, nowMs]` + Agent 粒度在途估算）。
    fn compute_live_frame<'a>(&'a self, now_ms: i64) -> LiveComputedFrame<'a> {
        let retention_cutoff = now_ms - RETENTION_MS;
        let window_start = now_ms - LIVE_WINDOW_MS;
        let seconds = LIVE_WINDOW_MS as f64 / 1000.0;

        let mut valid: Vec<&'a StoredMeasuredTurn> = Vec::with_capacity(self.recent_measured.len());
        let mut measured_total = 0.0_f64;
        let mut measured_per_host: HashMap<String, f64> = HashMap::new();
        let mut measured_per_source: HashMap<String, f64> = HashMap::new();
        let mut measured_per_agent: HashMap<String, f64> = HashMap::new();

        for r in &self.recent_measured {
            if r.end_ms < retention_cutoff {
                continue;
            }
            valid.push(r);
            let ov = overlap_ms(window_start, now_ms, r.start_ms, r.end_ms);
            if ov > 0 && r.duration_ms > 0 {
                let frac = ov as f64 / r.duration_ms as f64;
                let out = r.output_tokens as f64 * frac;
                measured_total += out;
                *measured_per_host.entry(r.host.clone()).or_insert(0.0) += out;
                *measured_per_source.entry(r.source_id.clone()).or_insert(0.0) += out;
                *measured_per_agent
                    .entry(r.conversation_id.clone())
                    .or_insert(0.0) += out;
            }
        }

        // 对齐 `SpeedEngine.cs:389-391`：按 `EndMs` 降序，`Key` 升序
        valid.sort_by(|a, b| {
            b.end_ms
                .cmp(&a.end_ms)
                .then_with(|| a.response_key.cmp(&b.response_key))
        });

        let recent = Self::compute_recent_speeds(&valid, now_ms);
        let mut estimated_total = 0.0_f64;
        let mut estimated_per_host: HashMap<String, f64> = HashMap::new();
        let mut estimated_per_source: HashMap<String, f64> = HashMap::new();
        let mut estimated_per_agent: HashMap<String, f64> = HashMap::new();
        let mut estimates: Vec<(i64, i64, f64)> = Vec::new();

        // 1:1 逐行直译 `SpeedEngine.cs:436-455`：每个 Agent 最多 1 条在途估算，按 `LastLineMs <= 300s` 判活！
        for agent in self.live_nodes.values() {
            if agent.effective_phase(now_ms) != AgentPhase::Generating {
                continue;
            }
            let Some(start) = agent.in_flight_start_ms else {
                continue;
            };
            let Some(last) = agent.last_line_ms else {
                continue;
            };
            if now_ms - last > STALE_MS {
                continue;
            }

            let daily_base = self
                .agents_daily
                .get(&agent.id)
                .map(|d| d.base_model.as_str());
            let speed = recent
                .get(&agent.id)
                .copied()
                .or_else(|| Self::compute_fallback_speed(&valid, now_ms, agent, daily_base));
            let Some(est_rate) = speed else {
                continue;
            };

            // Never estimate over the agent's own responses: `estimateStart = max(start, ownEnd)`
            let est_start = self
                .agent_latest_end_ms
                .get(&agent.id)
                .map(|&own_end| start.max(own_end))
                .unwrap_or(start);
            if now_ms <= est_start {
                continue;
            }

            estimates.push((est_start, now_ms, est_rate));
            let ov = overlap_ms(window_start, now_ms, est_start, now_ms);
            if ov > 0 {
                let out = est_rate * (ov as f64 / 1000.0);
                estimated_total += out;
                *estimated_per_host.entry(agent.host.clone()).or_insert(0.0) += out;
                *estimated_per_source
                    .entry(agent.source_id.clone())
                    .or_insert(0.0) += out;
                *estimated_per_agent.entry(agent.id.clone()).or_insert(0.0) += out;
            }
        }

        // 全部除以 `WindowMs / 1000.0` (`3.0`)
        let mut host_live: HashMap<String, f64> = HashMap::new();
        for (k, v) in measured_per_host {
            *host_live.entry(k).or_insert(0.0) += v / seconds;
        }
        for (k, v) in estimated_per_host {
            *host_live.entry(k).or_insert(0.0) += v / seconds;
        }

        let mut source_live: HashMap<String, f64> = HashMap::new();
        for (k, v) in measured_per_source {
            *source_live.entry(k).or_insert(0.0) += v / seconds;
        }
        for (k, v) in estimated_per_source {
            *source_live.entry(k).or_insert(0.0) += v / seconds;
        }

        let mut agent_live: HashMap<String, f64> = HashMap::new();
        for (k, v) in measured_per_agent {
            *agent_live.entry(k).or_insert(0.0) += v / seconds;
        }
        for (k, v) in estimated_per_agent {
            *agent_live.entry(k).or_insert(0.0) += v / seconds;
        }

        LiveComputedFrame {
            valid,
            estimates,
            measured_output: measured_total / seconds,
            estimated_output: estimated_total / seconds,
            host_live,
            source_live,
            agent_live,
        }
    }

    /// 构造给定时刻的完整仪表盘快照（1:1 对齐上游 `SpeedEngine.Compute` + `BuildHistory` + `AgentList.Build`）。
    pub fn snapshot(&self, now_ms: i64) -> DashboardSnapshot {
        let chart_secs = self.config.chart_seconds.clamp(10, RING_BUFFER_SECONDS);
        let frame = self.compute_live_frame(now_ms);

        // 1:1 逐行直译上游 `SpeedEngine.BuildHistory`（整秒实测 + 在途估算双层序列）
        let last_sec = (now_ms - 1).div_euclid(1000);
        let first_sec = last_sec - (chart_secs as i64) + 1;
        let mut measured_series = vec![0.0_f64; chart_secs];
        let mut estimated_series = vec![0.0_f64; chart_secs];

        for &r in &frame.valid {
            if r.duration_ms == 0 || r.output_tokens == 0 {
                continue;
            }
            let dur = r.duration_ms as f64;
            let from = first_sec.max(r.start_ms.div_euclid(1000));
            let to = last_sec.min(r.end_ms.div_euclid(1000));
            for sec in from..=to {
                let ov = overlap_ms(r.start_ms, r.end_ms, sec * 1000, sec * 1000 + 1000);
                if ov <= 0 {
                    continue;
                }
                let idx = (sec - first_sec) as usize;
                measured_series[idx] += r.output_tokens as f64 * (ov as f64) / dur;
            }
        }

        for &(est_start, est_end, rate) in &frame.estimates {
            let from = first_sec.max(est_start.div_euclid(1000));
            let to = last_sec.min(est_end.div_euclid(1000));
            for sec in from..=to {
                let ov = overlap_ms(est_start, est_end, sec * 1000, sec * 1000 + 1000);
                if ov <= 0 {
                    continue;
                }
                let idx = (sec - first_sec) as usize;
                estimated_series[idx] += rate * (ov as f64) / 1000.0;
            }
        }

        let mut chart_points = Vec::with_capacity(chart_secs);
        for i in 0..chart_secs {
            let solid = measured_series[i];
            let est_add = estimated_series[i];
            chart_points.push(ChartPoint {
                epoch_sec: first_sec + i as i64,
                solid_tok_s: solid,
                estimated_tok_s: solid + est_add,
                is_estimated_tail: est_add > 1e-6,
            });
        }

        let live_tok_s = frame.measured_output;
        let estimated_live_tok_s = frame.measured_output + frame.estimated_output;

        // 1:1 对齐 `AgentList.PhaseAt(agent, nowMs)` 统计生成中与工具运行中的 Agent 数
        let mut generating_count: u32 = 0;
        let mut active_tools: u32 = 0;
        let mut host_gen: HashMap<String, u32> = HashMap::new();
        let mut host_tools: HashMap<String, u32> = HashMap::new();
        let mut source_active_agents: HashMap<String, u32> = HashMap::new();

        for node in self.live_nodes.values() {
            match node.effective_phase(now_ms) {
                AgentPhase::Generating => {
                    generating_count = generating_count.saturating_add(1);
                    *host_gen.entry(node.host.clone()).or_insert(0) += 1;
                    *source_active_agents
                        .entry(node.source_id.clone())
                        .or_insert(0) += 1;
                }
                AgentPhase::Tools => {
                    active_tools = active_tools.saturating_add(1);
                    *host_tools.entry(node.host.clone()).or_insert(0) += 1;
                    *source_active_agents
                        .entry(node.source_id.clone())
                        .or_insert(0) += 1;
                }
                AgentPhase::Idle => {}
            }
        }

        // 组装来源汇总；仅当存在 ≥2 个活跃来源时显示「来源」栏
        let mut source_ids: HashSet<String> = self.source_meta.keys().cloned().collect();
        source_ids.extend(self.sources_daily.keys().cloned());
        source_ids.extend(self.live_nodes.values().map(|n| n.source_id.clone()));

        let mut sources: Vec<SourceSummary> = source_ids
            .into_iter()
            .map(|sid| {
                let meta = self.source_meta.get(&sid);
                let daily = self.sources_daily.get(&sid);
                let live = frame.source_live.get(&sid).copied().unwrap_or(0.0);
                SourceSummary {
                    source_id: sid.clone(),
                    display_name: meta
                        .map(|m| m.display_name.clone())
                        .unwrap_or_else(|| sid.clone()),
                    color_rgb: meta.map(|m| m.color_rgb).unwrap_or(0x38BDF8),
                    live_tok_s: live,
                    today_output_tokens: daily.map(|d| d.output_tokens).unwrap_or(0),
                    today_requests: daily.map(|d| d.requests).unwrap_or(0),
                    today_cost_usd: daily.map(|d| d.cost_usd).unwrap_or(0.0),
                    active_agents: source_active_agents.get(&sid).copied().unwrap_or(0),
                }
            })
            .collect();
        sources.sort_by(|a, b| {
            b.today_output_tokens
                .cmp(&a.today_output_tokens)
                .then_with(|| a.source_id.cmp(&b.source_id))
        });
        let show_sources_section = sources.len() >= 2;

        // 组装主机拆分
        let mut host_keys: HashSet<String> = self.host_statuses.keys().cloned().collect();
        host_keys.extend(self.hosts_daily.keys().cloned());
        host_keys.extend(self.live_nodes.values().map(|n| n.host.clone()));

        let mut hosts: Vec<HostSummary> = host_keys
            .into_iter()
            .map(|host| {
                let daily = self.hosts_daily.get(&host);
                let status = self
                    .host_statuses
                    .get(&host)
                    .map(|s| s.state.clone())
                    .unwrap_or(HostConnectionState::Connected);
                let live = frame.host_live.get(&host).copied().unwrap_or(0.0);
                HostSummary {
                    display_name: host_display_name(&host),
                    host: host.clone(),
                    live_tok_s: live,
                    today_output_tokens: daily.map(|d| d.output_tokens).unwrap_or(0),
                    today_input_tokens: daily.map(|d| d.input_tokens).unwrap_or(0),
                    today_cached_tokens: daily.map(|d| d.cached_tokens).unwrap_or(0),
                    today_requests: daily.map(|d| d.requests).unwrap_or(0),
                    today_cost_usd: daily.map(|d| d.cost_usd).unwrap_or(0.0),
                    unpriced_requests: daily.map(|d| d.unpriced_requests).unwrap_or(0),
                    generating_count: host_gen.get(&host).copied().unwrap_or(0),
                    active_tools: host_tools.get(&host).copied().unwrap_or(0),
                    status,
                }
            })
            .collect();
        // 本机置顶，其余按今日输出降序
        hosts.sort_by(|a, b| {
            let a_local = a.host == "local";
            let b_local = b.host == "local";
            b_local
                .cmp(&a_local)
                .then_with(|| b.today_output_tokens.cmp(&a.today_output_tokens))
                .then_with(|| a.host.cmp(&b.host))
        });

        // 构建父→子 Agent 树
        let agent_tree = self.build_agent_tree(now_ms, &frame.agent_live);

        // 完善今日派生均值
        let mut today = self.today.clone();
        today.cache_hit_rate = if today.input_tokens > 0 {
            (today.cached_input_tokens as f64 / today.input_tokens as f64).clamp(0.0, 1.0)
        } else {
            0.0
        };
        today.avg_tok_s = if today.measured_ms > 0 {
            self.today_measured_output as f64 / (today.measured_ms as f64 / 1000.0)
        } else {
            0.0
        };
        today.avg_decode_tok_s = if self.today_decode_ms > 0 {
            self.today_decode_output as f64 / (self.today_decode_ms as f64 / 1000.0)
        } else {
            0.0
        };
        today.avg_ttft_ms = if self.today_ttft_count > 0 {
            self.today_ttft_ms_sum as f64 / self.today_ttft_count as f64
        } else {
            0.0
        };

        let tier_speed = estimated_live_tok_s.max(live_tok_s);
        // 一致性硬约束：`day_peak_tok_s` 必须始终 >= 当前实时显示速率
        if tier_speed > today.day_peak_tok_s {
            today.day_peak_tok_s = tier_speed;
            today.day_peak_epoch_ms = Some(now_ms);
            today.day_peak_time_hhmm = Some(format_local_hhmm(now_ms, self.config.tz_offset_secs));
        }
        let tier = SpeedTier::from_speed(tier_speed, self.config.redline_output);

        DashboardSnapshot {
            now_ms,
            live_tok_s,
            estimated_live_tok_s,
            redline_output: self.config.redline_output,
            tier,
            generating_count,
            active_tools,
            chart_seconds: chart_secs,
            chart_points,
            show_sources_section,
            sources,
            hosts,
            agent_tree,
            today,
            show_vehicle_tier: self.config.show_vehicle_tier,
            show_cost: self.config.show_cost,
            show_quota: self.config.show_quota,
            quota: self.quota.clone(),
        }
    }

    fn build_agent_tree(
        &self,
        now_ms: i64,
        agent_live: &HashMap<String, f64>,
    ) -> Vec<LiveAgentNode> {
        let mut flat: HashMap<String, LiveAgentNode> = HashMap::new();

        // 1:1 对齐上游 `PerfEvaluator.Sample`：按 Agent 聚合近 30 分钟内有效计时样本（随后截断最新 20 笔）
        let perf_cutoff = now_ms - PERF_WINDOW_MS;
        let mut perf_turns_by_agent: HashMap<&str, Vec<&StoredMeasuredTurn>> = HashMap::new();
        for r in &self.recent_measured {
            if r.end_ms >= perf_cutoff && r.end_ms <= now_ms && r.duration_ms > 0 {
                perf_turns_by_agent
                    .entry(r.conversation_id.as_str())
                    .or_default()
                    .push(r);
            }
        }

        // 1:1 对齐上游 `AgentList.Build`（METRICS 6.7）：
        // 仅收录正在活跃（Generating / Tools / live > 0.05）或近 10 分钟内有活动的 Agent（`AGENT_LIST_WINDOW_MS`），
        // 再沿 `parent_id` 向上回溯补齐其祖先节点以保留 Swarm 父子层级；今日汇总 `today` 仍统计全天全部会话。
        let mut candidate_ids: HashSet<String> = self.agents_daily.keys().cloned().collect();
        candidate_ids.extend(self.live_nodes.keys().cloned());
        candidate_ids.extend(agent_live.keys().cloned());

        let mut kept_ids: HashSet<String> = HashSet::new();
        for cid in &candidate_ids {
            let daily = self.agents_daily.get(cid);
            let live = self.live_nodes.get(cid);

            let eff_phase = live
                .map(|l| l.effective_phase(now_ms))
                .unwrap_or(AgentPhase::Idle);
            let has_today = daily
                .map(|d| d.requests > 0 || d.output_tokens > 0)
                .unwrap_or(false);
            let is_live = eff_phase != AgentPhase::Idle;
            let recent_speed = agent_live.get(cid).copied().unwrap_or(0.0);
            if !has_today && !is_live && recent_speed <= 0.0 {
                continue;
            }

            let live_last = live
                .and_then(|l| l.last_line_ms)
                .or_else(|| live.map(|l| l.last_active_ms).filter(|&t| t > 0));
            let daily_last = daily.map(|d| d.last_active_ms).filter(|&t| t > 0);
            let last_activity_ms = match (live_last, daily_last) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
            let is_recent = last_activity_ms
                .is_some_and(|last| now_ms.saturating_sub(last) <= AGENT_LIST_WINDOW_MS);

            if is_live || recent_speed > 0.05 || is_recent {
                kept_ids.insert(cid.clone());
            }
        }

        // 回溯父级祖先（带 64 层防环保护），确保活跃子代理保留在父会话树下
        let seeds: Vec<String> = kept_ids.iter().cloned().collect();
        for seed in seeds {
            let mut cur = seed;
            let mut depth = 0usize;
            while depth < 64 {
                depth += 1;
                let parent = self
                    .live_nodes
                    .get(&cur)
                    .and_then(|l| l.parent_id.as_deref())
                    .or_else(|| self.agents_daily.get(&cur).and_then(|d| d.parent_id.as_deref()))
                    .map(str::to_string);
                let Some(pid) = parent else {
                    break;
                };
                if pid == cur || kept_ids.contains(&pid) {
                    break;
                }
                if !self.live_nodes.contains_key(&pid) && !self.agents_daily.contains_key(&pid) {
                    break;
                }
                kept_ids.insert(pid.clone());
                cur = pid;
            }
        }

        for cid in kept_ids {
            let daily = self.agents_daily.get(&cid);
            let live = self.live_nodes.get(&cid);

            let eff_phase = live
                .map(|l| l.effective_phase(now_ms))
                .unwrap_or(AgentPhase::Idle);
            let recent_speed = agent_live.get(&cid).copied().unwrap_or(0.0);

            let out_toks = daily.map(|d| d.output_tokens).unwrap_or(0);
            let meas_out_toks = daily.map(|d| d.measured_output_tokens).unwrap_or(0);
            let in_toks = daily.map(|d| d.input_tokens).unwrap_or(0);
            let cache_toks = daily.map(|d| d.cached_tokens).unwrap_or(0);
            let reqs = daily.map(|d| d.requests).unwrap_or(0);
            let m_ms = daily.map(|d| d.measured_ms).unwrap_or(0);
            let t_calls = daily.map(|d| d.tool_calls).unwrap_or(0);
            let t_fails = daily.map(|d| d.tool_failures).unwrap_or(0);
            let avg_tok_s = if m_ms > 0 {
                meas_out_toks as f64 / (m_ms as f64 / 1000.0)
            } else {
                0.0
            };

            let source_id = live
                .map(|l| l.source_id.clone())
                .or_else(|| daily.map(|d| d.source_id.clone()))
                .unwrap_or_else(|| "antigravity".to_string());
            let source_name = self
                .source_meta
                .get(&source_id)
                .map(|m| m.display_name.clone())
                .unwrap_or_else(|| {
                    if source_id.eq_ignore_ascii_case("antigravity") {
                        "Antigravity".to_string()
                    } else {
                        source_id.clone()
                    }
                });
            let host = live
                .map(|l| l.host.clone())
                .or_else(|| daily.map(|d| d.host.clone()))
                .unwrap_or_else(|| "local".to_string());
            let full_model = live
                .map(|l| l.model.clone())
                .filter(|m| !m.is_empty())
                .or_else(|| daily.map(|d| d.model.clone()))
                .unwrap_or_default();
            let base_model = daily
                .map(|d| d.base_model.clone())
                .filter(|m| !m.is_empty() && m != "unknown")
                .unwrap_or_else(|| infer_base_model_key(&full_model));

            // 严格对齐上游 `PerfEvaluator.cs`：
            // 仅取近 30 分钟最近 20 笔有效计时样本；`< 3` 笔（`MinSamples = 3`）时总分为 `None`（`score = 0`，列表显示 `–`）
            let perf_detail = perf_turns_by_agent
                .get(cid.as_str())
                .filter(|turns| turns.len() >= PERF_MIN_SAMPLES as usize)
                .and_then(|turns| {
                    let mut sample = turns.clone();
                    sample.sort_by(|a, b| {
                        b.end_ms
                            .cmp(&a.end_ms)
                            .then_with(|| a.response_key.cmp(&b.response_key))
                    });
                    if sample.len() > PERF_SAMPLE_SIZE {
                        sample.truncate(PERF_SAMPLE_SIZE);
                    }

                    let mut s_output: u64 = 0;
                    let mut s_dur_ms: u64 = 0;
                    let mut s_thinking: u64 = 0;
                    let mut s_thinking_ms: u64 = 0;
                    let mut s_thinking_cnt: u32 = 0;
                    let mut s_input: u64 = 0;
                    let mut s_cached: u64 = 0;
                    let mut s_cache_cnt: u32 = 0;
                    let mut s_ttft: Vec<u64> = Vec::new();
                    let mut intervals: Vec<(i64, i64)> = Vec::with_capacity(sample.len() + 8);
                    let mut span_start: Option<i64> = None;

                    for &r in &sample {
                        s_output = s_output.saturating_add(r.output_tokens);
                        s_dur_ms = s_dur_ms.saturating_add(r.duration_ms);
                        intervals.push((r.start_ms, r.end_ms));
                        span_start = Some(match span_start {
                            Some(prev) => prev.min(r.start_ms),
                            None => r.start_ms,
                        });
                        if let Some(ttft) = r.ttft_ms {
                            s_ttft.push(ttft);
                        }
                        let reasoning = r.thinking_tokens.min(r.output_tokens);
                        if reasoning > 0 {
                            s_thinking_cnt = s_thinking_cnt.saturating_add(1);
                            s_thinking = s_thinking.saturating_add(reasoning);
                            s_thinking_ms = s_thinking_ms.saturating_add(r.duration_ms);
                        }
                        if r.total_input_tokens > 0 {
                            s_cache_cnt = s_cache_cnt.saturating_add(1);
                            s_cached = s_cached.saturating_add(r.cache_read_tokens);
                            s_input = s_input.saturating_add(r.total_input_tokens);
                        }
                    }

                    let mut s_tool_durs: Vec<u64> = Vec::new();
                    let mut s_tool_total: u32 = 0;
                    let mut s_tool_failed: u32 = 0;
                    if let (Some(span), Some(actions)) = (span_start, self.recent_tools.get(&cid)) {
                        for act in actions {
                            if act.at_ms >= span
                                && act.result_ms <= now_ms
                                && act.result_ms >= act.at_ms
                                && act.result_ms - act.at_ms <= PERF_TOOL_MAX_MS
                            {
                                intervals.push((act.at_ms, act.result_ms));
                                s_tool_durs.push((act.result_ms - act.at_ms) as u64);
                                s_tool_total = s_tool_total.saturating_add(1);
                                if act.failed {
                                    s_tool_failed = s_tool_failed.saturating_add(1);
                                }
                            }
                        }
                    }
                    let active_ms = union_length_ms(&mut intervals);

                    let detail = compute_agent_perf_detail(AgentPerfInput {
                        source_id: &source_id,
                        output_tokens: s_output,
                        thinking_tokens: s_thinking,
                        thinking_measured_ms: s_thinking_ms,
                        thinking_samples: s_thinking_cnt,
                        total_input_tokens: s_input,
                        cached_input_tokens: s_cached,
                        cache_samples: s_cache_cnt,
                        measured_ms: s_dur_ms,
                        active_ms,
                        timed_requests: sample.len() as u32,
                        ttft_samples_ms: &s_ttft,
                        tool_durations_ms: &s_tool_durs,
                        total_tools: s_tool_total,
                        tool_failed: s_tool_failed,
                        host_name: host_display_name(&host),
                        source_name: source_name.clone(),
                        base_model: base_model.clone(),
                        full_model: full_model.clone(),
                    });
                    (detail.total_score > 0).then_some(detail)
                });
            let score = perf_detail.as_ref().map(|p| p.total_score).unwrap_or(0);

            let display_name = live
                .map(|l| l.display_name.clone())
                .filter(|s| !s.is_empty())
                .or_else(|| daily.map(|d| d.display_name.clone()).filter(|s| !s.is_empty()))
                .unwrap_or_else(|| short_id(&cid));

            let parent_id = live
                .and_then(|l| l.parent_id.clone())
                .or_else(|| daily.and_then(|d| d.parent_id.clone()))
                .filter(|p| p != &cid);

            let node = LiveAgentNode {
                id: cid.clone(),
                parent_id,
                root_id: live
                    .and_then(|l| l.root_id.clone())
                    .or_else(|| daily.and_then(|d| d.root_id.clone())),
                source_id,
                host,
                display_name,
                role: live
                    .and_then(|l| l.role.clone())
                    .or_else(|| daily.and_then(|d| d.role.clone())),
                model: full_model,
                effort: live
                    .and_then(|l| l.effort.clone())
                    .or_else(|| daily.and_then(|d| d.effort.clone())),
                phase: eff_phase,
                in_flight_start_ms: if eff_phase == AgentPhase::Generating {
                    live.and_then(|l| l.in_flight_start_ms)
                } else {
                    None
                },
                last_line_ms: live.and_then(|l| l.last_line_ms),
                is_generating: eff_phase == AgentPhase::Generating,
                generating_count: u32::from(eff_phase == AgentPhase::Generating),
                active_tools: u32::from(eff_phase == AgentPhase::Tools),
                active_tool_names: if eff_phase == AgentPhase::Tools {
                    live.map(|l| l.active_tool_names.clone())
                        .unwrap_or_default()
                } else {
                    Vec::new()
                },
                live_tok_s: recent_speed,
                avg_tok_s,
                today_output_tokens: out_toks,
                today_input_tokens: in_toks,
                today_cached_tokens: cache_toks,
                today_requests: reqs,
                today_tool_calls: t_calls,
                today_tool_failures: t_fails,
                score,
                perf_detail,
                last_active_ms: live
                    .map(|l| l.last_active_ms)
                    .unwrap_or(0)
                    .max(daily.map(|d| d.last_active_ms).unwrap_or(0)),
                children: Vec::new(),
            };
            flat.insert(cid, node);
        }

        // 按 `(source_id, base_model)` 计算同口径基准线（Antigravity 同用 3 项公式），回填 `vs_usual_pct`
        let mut model_score_acc: HashMap<(String, String), (f64, usize)> = HashMap::new();
        for node in flat.values() {
            if let Some(ref pd) = node.perf_detail {
                if pd.total_score > 0 && !pd.base_model.is_empty() {
                    let e = model_score_acc
                        .entry((node.source_id.clone(), pd.base_model.clone()))
                        .or_insert((0.0, 0));
                    e.0 += pd.total_score as f64;
                    e.1 += 1;
                }
            }
        }
        for node in flat.values_mut() {
            if let Some(ref mut pd) = node.perf_detail {
                if pd.total_score > 0 {
                    if let Some(&(sum, cnt)) =
                        model_score_acc.get(&(node.source_id.clone(), pd.base_model.clone()))
                    {
                        if cnt >= 2 && sum > 0.0 {
                            let avg = sum / cnt as f64;
                            let pct = (((pd.total_score as f64 - avg) / avg) * 100.0).round() as i32;
                            pd.vs_usual_pct = Some(pct);
                        }
                    }
                }
            }
        }

        // 建立父子索引（带环检测，防止异常数据造成无限递归）
        let mut children_map: HashMap<String, Vec<String>> = HashMap::new();
        let mut root_ids: Vec<String> = Vec::new();
        let all_present: HashSet<String> = flat.keys().cloned().collect();

        for (cid, node) in &flat {
            if let Some(ref pid) = node.parent_id {
                if all_present.contains(pid) && !would_create_cycle(cid, pid, &flat) {
                    children_map
                        .entry(pid.clone())
                        .or_default()
                        .push(cid.clone());
                    continue;
                }
            }
            root_ids.push(cid.clone());
        }

        let mut visited = HashSet::new();
        let mut roots: Vec<LiveAgentNode> = root_ids
            .into_iter()
            .filter_map(|rid| assemble_subtree(&rid, &mut flat, &children_map, &mut visited))
            .collect();

        // 若因环保护有残留节点，全部作为顶层节点兜底
        for (cid, node) in flat {
            if !visited.contains(&cid) {
                roots.push(node);
            }
        }

        sort_agent_nodes(&mut roots);
        roots
    }
}

struct LiveComputedFrame<'a> {
    valid: Vec<&'a StoredMeasuredTurn>,
    estimates: Vec<(i64, i64, f64)>,
    measured_output: f64,
    estimated_output: f64,
    host_live: HashMap<String, f64>,
    source_live: HashMap<String, f64>,
    agent_live: HashMap<String, f64>,
}

fn would_create_cycle(child: &str, parent: &str, flat: &HashMap<String, LiveAgentNode>) -> bool {
    let mut cur = Some(parent);
    let mut depth = 0;
    while let Some(id) = cur {
        if id == child {
            return true;
        }
        depth += 1;
        if depth > 64 {
            return true;
        }
        cur = flat.get(id).and_then(|n| n.parent_id.as_deref());
    }
    false
}

fn assemble_subtree(
    id: &str,
    flat: &mut HashMap<String, LiveAgentNode>,
    children_map: &HashMap<String, Vec<String>>,
    visited: &mut HashSet<String>,
) -> Option<LiveAgentNode> {
    if !visited.insert(id.to_string()) {
        return None;
    }
    let mut node = flat.remove(id)?;
    if let Some(child_ids) = children_map.get(id) {
        for cid in child_ids {
            if let Some(child) = assemble_subtree(cid, flat, children_map, visited) {
                node.children.push(child);
            }
        }
    }
    sort_agent_nodes(&mut node.children);
    Some(node)
}

fn subtree_live_tok_s(node: &LiveAgentNode) -> f64 {
    node.live_tok_s
        + node
            .children
            .iter()
            .map(subtree_live_tok_s)
            .sum::<f64>()
}

fn subtree_last_active_ms(node: &LiveAgentNode) -> i64 {
    node.children
        .iter()
        .map(subtree_last_active_ms)
        .fold(node.last_active_ms, i64::max)
}

fn sort_agent_nodes(nodes: &mut [LiveAgentNode]) {
    nodes.sort_by(|a, b| {
        b.subtree_is_generating()
            .cmp(&a.subtree_is_generating())
            .then_with(|| {
                subtree_live_tok_s(b)
                    .partial_cmp(&subtree_live_tok_s(a))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| b.is_generating.cmp(&a.is_generating))
            .then_with(|| {
                b.live_tok_s
                    .partial_cmp(&a.live_tok_s)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| subtree_last_active_ms(b).cmp(&subtree_last_active_ms(a)))
            .then_with(|| b.score.cmp(&a.score))
            .then_with(|| a.id.cmp(&b.id))
    });
}

fn overlap_ms(a_start: i64, a_end: i64, b_start: i64, b_end: i64) -> i64 {
    (a_end.min(b_end) - a_start.max(b_start)).max(0)
}

fn short_id(id: &str) -> String {
    if id.len() > 8 {
        id[..8].to_string()
    } else {
        id.to_string()
    }
}

fn infer_base_model_key(full_model: &str) -> String {
    let low = full_model.to_ascii_lowercase();
    if low.contains("neon") {
        "gemini-4-neon".to_string()
    } else if low.contains("helium") {
        "gemini-4-helium".to_string()
    } else if low.contains("hydrogen") {
        "gemini-4-hydrogen".to_string()
    } else if low.contains("claude-sonnet") {
        "claude-sonnet-5-5".to_string()
    } else if low.contains("claude-opus") {
        "claude-opus-5-5".to_string()
    } else {
        full_model.to_string()
    }
}

/// 紧凑 Token 数量格式化（如 `1.46k`、`82.3M`）。
pub fn format_compact_tokens(n: u64) -> String {
    if n >= 1_000_000_000 {
        format!("{:.2}B", n as f64 / 1_000_000_000.0)
    } else if n >= 1_000_000 {
        format!("{:.2}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.2}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

/// 速率格式化（如 `1.46k tok/s` 或 `328 tok/s`）。
pub fn format_speed(tok_s: f64) -> String {
    if tok_s >= 1000.0 {
        format!("{:.2}k tok/s", tok_s / 1000.0)
    } else if tok_s >= 10.0 {
        format!("{:.0} tok/s", tok_s)
    } else if tok_s > 0.0 {
        format!("{:.1} tok/s", tok_s)
    } else {
        "0 tok/s".to_string()
    }
}

/// 生成供剪贴板复制的一行汇总文本。
pub fn format_copy_summary(snap: &DashboardSnapshot) -> String {
    let speed = format_speed(snap.estimated_live_tok_s.max(snap.live_tok_s));
    let tier_part = if snap.show_vehicle_tier {
        format!(" ({})", snap.tier.label_zh)
    } else {
        String::new()
    };
    let peak_part = match &snap.today.day_peak_time_hhmm {
        Some(t) => format!("峰值 {} @ {}", format_speed(snap.today.day_peak_tok_s), t),
        None => format!("峰值 {}", format_speed(snap.today.day_peak_tok_s)),
    };
    let cost_part = if snap.show_cost {
        format!(" | 费用 ${:.2}", snap.today.cost_usd)
    } else {
        String::new()
    };
    format!(
        "Agent 速率 {}{} | 生成中 {} · 工具 {} | 今日输出 {} · 输入 {} (缓存 {:.0}%) · {} 次请求 · 均速 {} · {}{}",
        speed,
        tier_part,
        snap.generating_count,
        snap.active_tools,
        format_compact_tokens(snap.today.output_tokens),
        format_compact_tokens(snap.today.input_tokens),
        snap.today.cache_hit_rate * 100.0,
        snap.today.requests,
        format_speed(snap.today.avg_tok_s),
        peak_part,
        cost_part
    )
}

/// 构造 WinShun `speed` 命令 `query` 响应的 `items` JSON 数组（严格遵循 `#6` `winshun.h` 字段契约）。
pub fn build_query_items(snap: &DashboardSnapshot, query_text: &str) -> Vec<Value> {
    let filter = query_text.trim().to_ascii_lowercase();
    let matches_filter = |haystack: &str| -> bool {
        filter.is_empty() || haystack.to_ascii_lowercase().contains(&filter)
    };

    let standard_actions = json!([
        { "id": "default", "title": "复制摘要", "key": "Enter" },
        { "id": "open-panel", "title": "打开面板", "key": "Shift+Enter" },
        { "id": "refresh", "title": "立即刷新", "key": "Ctrl+Enter" }
    ]);

    let mut items = Vec::new();
    let copy_all = format_copy_summary(snap);

    // 1. 顶部实时速率总览
    let live_speed = snap.estimated_live_tok_s.max(snap.live_tok_s);
    let tier_suffix = if snap.show_vehicle_tier {
        format!(" · {}", snap.tier.label_zh)
    } else {
        String::new()
    };
    let headline_title = format!(
        "{}{} | 生成中 {} · 工具 {}",
        format_speed(live_speed),
        tier_suffix,
        snap.generating_count,
        snap.active_tools
    );
    let peak_txt = match &snap.today.day_peak_time_hhmm {
        Some(hhmm) => format!("峰值 {} ({})", format_speed(snap.today.day_peak_tok_s), hhmm),
        None => format!("峰值 {}", format_speed(snap.today.day_peak_tok_s)),
    };
    let cost_txt = if snap.show_cost {
        format!(" · ${:.2}", snap.today.cost_usd)
    } else {
        String::new()
    };
    let headline_sub = format!(
        "今日输出 {} · 缓存 {:.0}% · {} 次请求 · {}{}",
        format_compact_tokens(snap.today.output_tokens),
        snap.today.cache_hit_rate * 100.0,
        snap.today.requests,
        peak_txt,
        cost_txt
    );

    if matches_filter(&format!("{headline_title} {headline_sub}")) {
        items.push(json!({
            "id": "speed:overview",
            "title": headline_title,
            "subtitle": headline_sub,
            "icon": "glyph:U+E945",
            "score": 100,
            "copy": copy_all,
            "actions": standard_actions,
            "data": { "kind": "overview" }
        }));
    }

    // 1.5 共享账号额度（有数据时展示）
    if snap.show_quota {
        if let Some(ref quota) = snap.quota {
            if !quota.groups.is_empty() {
                let mut parts = Vec::new();
                for g in &quota.groups {
                    let b_str: Vec<String> = g
                        .buckets
                        .iter()
                        .map(|b| {
                            let w = if b.window == "weekly" { "7d" } else { b.window.as_str() };
                            format!(
                                "{w} {}%({})",
                                b.remaining_pct.round() as i32,
                                crate::quota::format_reset_countdown(b.reset_at_ms, snap.now_ms, b.remaining_pct)
                            )
                        })
                        .collect();
                    parts.push(format!("{}: {}", g.label, b_str.join(" / ")));
                }
                let q_title = format!("[额度] {}", parts.join(" · "));
                let q_sub = format!(
                    "共享账号 · 来源 {} · {}",
                    quota.source,
                    crate::quota::format_quota_age(quota.fetched_at_ms, snap.now_ms)
                );
                if matches_filter(&format!("quota 额度 {q_title} {q_sub}")) {
                    items.push(json!({
                        "id": "speed:quota",
                        "title": q_title,
                        "subtitle": q_sub,
                        "icon": "glyph:U+E945",
                        "score": 94,
                        "copy": format!("{q_title} | {q_sub}"),
                        "actions": standard_actions,
                        "data": { "kind": "quota", "source": quota.source }
                    }));
                }
            }
        }
    }

    // 2. 主机拆分
    for (idx, h) in snap.hosts.iter().enumerate() {
        let state_label = match &h.status {
            HostConnectionState::Connected => "在线".to_string(),
            HostConnectionState::Reconnecting { backoff_secs, .. } => {
                format!("重连中({backoff_secs}s)")
            }
            HostConnectionState::Offline { .. } => "离线".to_string(),
        };
        let title = format!(
            "[主机] {} · {} · {}",
            h.display_name,
            format_speed(h.live_tok_s),
            state_label
        );
        let cost_part = if snap.show_cost {
            format!(" · ${:.2}", h.today_cost_usd)
        } else {
            String::new()
        };
        let sub = format!(
            "输出 {} · {} 次请求 · 生成中 {} · 工具 {}{}",
            format_compact_tokens(h.today_output_tokens),
            h.today_requests,
            h.generating_count,
            h.active_tools,
            cost_part
        );
        if matches_filter(&format!("{} {} {title} {sub}", h.host, h.display_name)) {
            items.push(json!({
                "id": format!("speed:host:{}", h.host),
                "title": title,
                "subtitle": sub,
                "icon": "glyph:U+E977",
                "score": 90_i64.saturating_sub(idx as i64),
                "copy": format!("{title} | {sub}"),
                "actions": standard_actions,
                "data": { "kind": "host", "host": h.host }
            }));
        }
    }

    // 3. 来源拆分（仅当 ≥2 个活跃源时展示）
    if snap.show_sources_section {
        for (idx, s) in snap.sources.iter().enumerate() {
            let title = format!("[来源] {} · {}", s.display_name, format_speed(s.live_tok_s));
            let sub = format!(
                "输出 {} · {} 次请求 · ${:.2} · 活跃 Agent {}",
                format_compact_tokens(s.today_output_tokens),
                s.today_requests,
                s.today_cost_usd,
                s.active_agents
            );
            if matches_filter(&format!("{} {} {title} {sub}", s.source_id, s.display_name)) {
                items.push(json!({
                    "id": format!("speed:source:{}", s.source_id),
                    "title": title,
                    "subtitle": sub,
                    "icon": format!("color:#{:06X}", s.color_rgb & 0x00FF_FFFF),
                    "score": 82_i64.saturating_sub(idx as i64),
                    "copy": format!("{title} | {sub}"),
                    "actions": standard_actions,
                    "data": { "kind": "source", "sourceId": s.source_id }
                }));
            }
        }
    }

    // 4. Swarm Agent 树展开（最多展示前 10 个最活跃节点）
    let mut flat_agents: Vec<(usize, &LiveAgentNode)> = Vec::new();
    fn flatten_tree<'a>(nodes: &'a [LiveAgentNode], depth: usize, out: &mut Vec<(usize, &'a LiveAgentNode)>) {
        for n in nodes {
            out.push((depth, n));
            flatten_tree(&n.children, depth + 1, out);
        }
    }
    flatten_tree(&snap.agent_tree, 0, &mut flat_agents);

    for (idx, (depth, ag)) in flat_agents.into_iter().take(10).enumerate() {
        let indent = if depth == 0 {
            ""
        } else {
            "└─ "
        };
        let gen_dot = if ag.is_generating { "● " } else { "" };
        let effort_tag = ag
            .effort
            .as_deref()
            .map(|e| format!(" [{e}]"))
            .unwrap_or_default();
        let title = format!(
            "{}{}{}{} · {}",
            indent,
            gen_dot,
            ag.display_name,
            effort_tag,
            format_speed(ag.live_tok_s)
        );
        let score_txt = if ag.score > 0 {
            ag.score.to_string()
        } else {
            "–".to_string()
        };
        let sub = format!(
            "{} · {} · 评分 {} · 输出 {} · {} 次请求",
            host_display_name(&ag.host),
            if ag.model.is_empty() { "-" } else { &ag.model },
            score_txt,
            format_compact_tokens(ag.today_output_tokens),
            ag.today_requests
        );
        if matches_filter(&format!("{} {} {} {title} {sub}", ag.host, ag.model, ag.display_name)) {
            items.push(json!({
                "id": format!("speed:agent:{}", ag.id),
                "title": title,
                "subtitle": sub,
                "icon": if ag.is_generating { "color:#EC4899" } else { "glyph:U+E77B" },
                "score": 75_i64.saturating_sub(idx as i64),
                "copy": format!("{title} | {sub}"),
                "actions": standard_actions,
                "data": { "kind": "agent", "agentId": ag.id, "host": ag.host }
            }));
        }
    }

    // 5. 今日汇总明细项
    let today_title = format!(
        "今日汇总 ({}) · 输出 {} · 均速 {}",
        snap.today.date,
        format_compact_tokens(snap.today.output_tokens),
        format_speed(snap.today.avg_tok_s)
    );
    let today_sub = format!(
        "输入 {} (缓存 {} / {:.1}%) · 思考 {} · 工具 {}(失败 {}) · 均 TTFT {:.0}ms",
        format_compact_tokens(snap.today.input_tokens),
        format_compact_tokens(snap.today.cached_input_tokens),
        snap.today.cache_hit_rate * 100.0,
        format_compact_tokens(snap.today.thinking_tokens),
        snap.today.tool_calls,
        snap.today.tool_failures,
        snap.today.avg_ttft_ms
    );
    if matches_filter(&format!("today 今日 {today_title} {today_sub}")) {
        items.push(json!({
            "id": "speed:today",
            "title": today_title,
            "subtitle": today_sub,
            "icon": "glyph:U+E9D9",
            "score": 60,
            "copy": copy_all,
            "actions": standard_actions,
            "data": { "kind": "today" }
        }));
    }

    items
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_turn(
        source: &str,
        host: &str,
        cid: &str,
        parent: Option<&str>,
        agent_name: Option<&str>,
        rid: &str,
        base_model: &str,
        out_toks: u64,
        t1_ms: i64,
        t6_ms: i64,
        t7_ms: i64,
    ) -> TurnSample {
        TurnSample {
            source_id: source.to_string(),
            host: host.to_string(),
            conversation_id: cid.to_string(),
            parent_conversation_id: parent.map(|s| s.to_string()),
            root_conversation_id: parent.map(|s| s.to_string()),
            agent_name: agent_name.map(|s| s.to_string()),
            agent_role: parent.map(|_| "worker".to_string()),
            title: None,
            step_idx: 1,
            response_id: rid.to_string(),
            dedup_key: if rid.is_empty() {
                None
            } else {
                Some(fnv1a_64(rid))
            },
            status: TurnStatus::Completed,
            model_enum: 1532,
            base_model: base_model.to_string(),
            full_model: format!("{base_model}-high"),
            effort: Some("high".to_string()),
            uncached_input_tokens: 100_000,
            cache_read_tokens: 900_000,
            cache_write_tokens: 0,
            output_tokens: out_toks,
            thinking_tokens: out_toks / 3,
            answer_tokens: out_toks - out_toks / 3,
            created_ms: t1_ms,
            stream_start_ms: Some(t6_ms),
            completed_ms: Some(t7_ms),
            ttft_ms: Some((t6_ms - t1_ms).max(0) as u64),
            measured_ms: (t7_ms - t1_ms).max(0) as u64,
            decode_ms: Some((t7_ms - t6_ms).max(0) as u64),
            payload_bytes: 0,
            local_date: format_local_date(t1_ms, 8 * 3600),
        }
    }

    #[test]
    fn fork_dedup_prevents_double_counting_across_conversations() {
        let mut engine = MetricsEngine::new(MetricsConfig {
            tz_offset_secs: 8 * 3600,
            ..Default::default()
        });
        engine.register_source_meta("antigravity", "Antigravity", 0x38BDF8);

        let now_ms = 1_798_420_900_000_i64;
        let t_orig = make_turn(
            "antigravity",
            "local",
            "conv-a",
            None,
            Some("coord"),
            "resp-shared-1",
            "gemini-4-neon",
            1000,
            now_ms - 5000,
            now_ms - 4000,
            now_ms - 2000,
        );
        let t_fork_dup = make_turn(
            "antigravity",
            "local",
            "conv-b",
            Some("conv-a"),
            Some("forked"),
            "resp-shared-1",
            "gemini-4-neon",
            1000,
            now_ms - 5000,
            now_ms - 4000,
            now_ms - 2000,
        );
        let t_fork_unique = make_turn(
            "antigravity",
            "local",
            "conv-b",
            Some("conv-a"),
            Some("forked"),
            "resp-unique-2",
            "gemini-4-neon",
            500,
            now_ms - 2000,
            now_ms - 1500,
            now_ms - 500,
        );

        engine.ingest_batch(
            "antigravity",
            vec![t_orig, t_fork_dup, t_fork_unique],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            now_ms,
        );

        let snap = engine.snapshot(now_ms);
        assert_eq!(snap.today.requests, 2);
        assert_eq!(snap.today.output_tokens, 1500);
        // 2 * (100k uncached + 900k cached) = 2M total input, 90% cache hit
        assert_eq!(snap.today.input_tokens, 2_000_000);
        assert!((snap.today.cache_hit_rate - 0.90).abs() < 1e-6);
    }

    #[test]
    fn pricing_table_and_helium_fallback_work_accurately() {
        // gemini-4-neon: in=3, cached=0.15, out=15 USD/M
        let neon = lookup_model_price("gemini-4-neon", "gemini-4-neon-high", HeliumFallbackPrice::None)
            .unwrap();
        let usd = neon.calculate_usd(1_000_000, 2_000_000, 0, 100_000);
        assert!((usd - (3.0 + 0.30 + 1.50)).abs() < 1e-9);

        // gemini-4-helium: None -> unpriced, Hydrogen -> $1.5 / $0.075 / $7.5
        assert!(lookup_model_price(
            "gemini-4-helium",
            "gemini-helium-high",
            HeliumFallbackPrice::None
        )
        .is_none());
        let helium_h = lookup_model_price(
            "gemini-4-helium",
            "gemini-helium-high",
            HeliumFallbackPrice::Hydrogen,
        )
        .unwrap();
        assert!((helium_h.calculate_usd(1_000_000, 1_000_000, 0, 1_000_000) - 9.075).abs() < 1e-9);

        // claude-sonnet-5-5 with cache write
        let sonnet =
            lookup_model_price("claude-sonnet-5-5", "claude-sonnet-5-5-high", HeliumFallbackPrice::None)
                .unwrap();
        assert!((sonnet.calculate_usd(0, 0, 1_000_000, 0) - 2.5).abs() < 1e-9);
    }

    #[test]
    fn swarm_parent_child_tree_and_transparent_score() {
        let mut engine = MetricsEngine::new(MetricsConfig {
            tz_offset_secs: 8 * 3600,
            ..Default::default()
        });
        engine.register_source_meta("antigravity", "Antigravity", 0x38BDF8);

        let now_ms = 1_798_420_900_000_i64;
        // root-1 仅 1 笔样本（< MinSamples=3）-> score = 0, perf_detail = None（消除冷启动失真）
        let t_parent = make_turn(
            "antigravity",
            "local",
            "root-1",
            None,
            Some("coordinator"),
            "r-p",
            "gemini-4-neon",
            1000,
            now_ms - 10_000,
            now_ms - 9_000,
            now_ms - 5_000,
        );
        // worker-1 与 worker-2 各有 3 笔有效计时样本（>= MinSamples=3，且 < 10 -> preliminary=true）
        let mut turns = vec![t_parent];
        for i in 0..3 {
            let mut c1 = make_turn(
                "antigravity",
                "local",
                "worker-1",
                Some("root-1"),
                Some("proto-researcher"),
                &format!("r-c1-{i}"),
                "gemini-4-neon",
                2000,
                now_ms - 40_000 + i * 10_000,
                now_ms - 39_000 + i * 10_000,
                now_ms - 35_000 + i * 10_000,
            );
            c1.step_idx = i + 1;
            turns.push(c1);

            let mut c2 = make_turn(
                "antigravity",
                "linux-dev",
                "worker-2",
                Some("root-1"),
                Some("agent-speed-core-author"),
                &format!("r-c2-{i}"),
                "gemini-4-helium",
                3000,
                now_ms - 26_000 + i * 10_000,
                now_ms - 25_000 + i * 10_000,
                now_ms - 21_000 + i * 10_000,
            );
            c2.step_idx = i + 1;
            turns.push(c2);
        }

        engine.ingest_batch(
            "antigravity",
            turns,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            now_ms,
        );

        let snap = engine.snapshot(now_ms);
        assert_eq!(snap.agent_tree.len(), 1);
        assert_eq!(snap.agent_tree[0].id, "root-1");
        assert_eq!(snap.agent_tree[0].score, 0);
        assert!(snap.agent_tree[0].perf_detail.is_none());
        assert_eq!(snap.agent_tree[0].children.len(), 2);
        // worker-2 has higher live speed & output -> sorted first
        assert_eq!(snap.agent_tree[0].children[0].id, "worker-2");
        assert_eq!(snap.agent_tree[0].children[1].id, "worker-1");
        assert!(snap.agent_tree[0].children[0].score > 1000);
        // Single source -> hide sources section
        assert!(!snap.show_sources_section);
        // 3 unpriced helium requests
        assert_eq!(snap.today.unpriced_requests, 3);

        // Verify upstream PerfFormula.cs weighted geometric mean:
        // T(0.30)=100/50=2.0, H(0.10)=0.90/0.95, S(0.05)=0.90/0.95 -> ~1559
        let unified_score = compute_agent_score(100.0, 9999, 100_000, 90_000, 10, 1);
        assert!(unified_score >= 1550 && unified_score <= 1570, "score={unified_score}");
        // Verify node.score strictly equals perf_detail.total_score and Antigravity marks L/N/U/S NotRecorded
        for child in &snap.agent_tree[0].children {
            let pd = child.perf_detail.as_ref().expect("perf_detail populated");
            assert_eq!(child.score, pd.total_score);
            assert!(pd.preliminary); // 3 timed requests (3..=9)
            assert_eq!(pd.speed_metrics.len(), 3);
            assert_eq!(pd.efficiency_metrics.len(), 4);
            assert_eq!(perf_item_status(&pd.speed_metrics[1]), PerfItemStatus::NotRecorded);
            assert_eq!(perf_item_status(&pd.efficiency_metrics[0]), PerfItemStatus::NotRecorded);
            assert_eq!(perf_item_status(&pd.efficiency_metrics[1]), PerfItemStatus::NotRecorded);
            assert_eq!(perf_item_status(&pd.efficiency_metrics[2]), PerfItemStatus::NotRecorded);
        }
    }

    #[test]
    fn multi_source_enables_sources_section_and_inflight_dashed_tail() {
        let mut engine = MetricsEngine::new(MetricsConfig {
            chart_seconds: 60,
            tz_offset_secs: 8 * 3600,
            ..Default::default()
        });
        engine.register_source_meta("antigravity", "Antigravity", 0x38BDF8);
        engine.register_source_meta("claude-code", "Claude Code", 0xF97316);

        let now_ms = 1_798_420_900_000_i64;
        let t_agy = make_turn(
            "antigravity",
            "local",
            "a1",
            None,
            Some("agy-main"),
            "r-agy",
            "gemini-4-neon",
            1200,
            now_ms - 4_000,
            now_ms - 3_000,
            now_ms - 1_000,
        );
        let mut t_inflight = make_turn(
            "antigravity",
            "local",
            "a1",
            None,
            Some("agy-main"),
            "",
            "gemini-4-neon",
            0,
            now_ms - 2_000,
            now_ms - 1_000,
            now_ms - 1_000,
        );
        t_inflight.step_idx = 2;
        t_inflight.status = TurnStatus::InFlight;

        let t_cc = make_turn(
            "claude-code",
            "linux-dev",
            "cc-1",
            None,
            Some("claude-cli"),
            "r-cc",
            "claude-sonnet-5-5",
            800,
            now_ms - 5_000,
            now_ms - 4_000,
            now_ms - 2_000,
        );

        engine.ingest_batch(
            "antigravity",
            vec![t_agy, t_inflight],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            now_ms,
        );
        engine.ingest_batch(
            "claude-code",
            vec![t_cc],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            now_ms,
        );

        let snap = engine.snapshot(now_ms);
        assert!(snap.show_sources_section);
        assert_eq!(snap.sources.len(), 2);
        assert_eq!(snap.chart_points.len(), 60);
        let last = snap.chart_points.last().unwrap();
        assert!(last.is_estimated_tail);
        assert!(last.estimated_tok_s > last.solid_tok_s);
        assert!(snap.today.day_peak_tok_s > 0.0);
        assert!(snap.today.day_peak_time_hhmm.is_some());

        // WinShun query list builder
        let all_items = build_query_items(&snap, "");
        assert!(all_items.len() >= 5);
        assert_eq!(all_items[0]["id"], "speed:overview");
        let filtered = build_query_items(&snap, "claude");
        assert!(!filtered.is_empty());
        assert!(filtered.len() < all_items.len());
    }

    #[test]
    fn short_decode_ms_outlier_never_inflates_ema_or_ring() {
        let mut engine = MetricsEngine::new(MetricsConfig {
            chart_seconds: 60,
            tz_offset_secs: 8 * 3600,
            ..Default::default()
        });
        engine.register_source_meta("antigravity", "Antigravity", 0x38BDF8);

        let now_ms = 1_798_420_900_000_i64;
        // 真实复现：t7 - t1 = 10s (1000 tok -> 真实 100 tok/s)，但 t7 - t6 仅 50ms（伪 decode = 20,000 tok/s）
        let t_outlier = make_turn(
            "antigravity",
            "local",
            "c-outlier",
            None,
            Some("tester"),
            "r-outlier-1",
            "gemini-4-neon",
            1000,
            now_ms - 10_000,
            now_ms - 50,
            now_ms,
        );
        let mut t_inflight = make_turn(
            "antigravity",
            "local",
            "c-outlier",
            None,
            Some("tester"),
            "",
            "gemini-4-neon",
            0,
            now_ms - 2_000,
            now_ms - 1_000,
            now_ms - 1_000,
        );
        t_inflight.step_idx = 2;
        t_inflight.status = TurnStatus::InFlight;

        engine.ingest_batch(
            "antigravity",
            vec![t_outlier, t_inflight],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            now_ms,
        );
        let snap = engine.snapshot(now_ms);
        // 绝不能飙到 841 或 20,000 tok/s；solid ~100 + inflight ~100 -> 合理 ~200 tok/s
        assert!(snap.live_tok_s < 150.0, "solid live_tok_s={}", snap.live_tok_s);
        assert!(
            snap.estimated_live_tok_s < 260.0,
            "estimated_live_tok_s={}",
            snap.estimated_live_tok_s
        );
        assert!(snap.today.day_peak_tok_s >= snap.estimated_live_tok_s);
    }

    #[test]
    fn host_live_speeds_are_independent_and_sum_to_total() {
        let mut engine = MetricsEngine::new(MetricsConfig {
            chart_seconds: 60,
            tz_offset_secs: 8 * 3600,
            ..Default::default()
        });
        engine.register_source_meta("antigravity", "Antigravity", 0x38BDF8);

        let now_ms = 1_798_420_900_000_i64;
        // 本机完成一轮 80 tok/s，linux-dev 完成一轮 180 tok/s（同一个 gemini-4-neon 模型）
        let t_local = make_turn(
            "antigravity",
            "local",
            "local-c1",
            None,
            Some("local-agent"),
            "r-loc-1",
            "gemini-4-neon",
            800,
            now_ms - 12_000,
            now_ms - 11_000,
            now_ms - 2_000,
        );
        let t_remote = make_turn(
            "antigravity",
            "linux-dev",
            "remote-c1",
            None,
            Some("remote-agent"),
            "r-rem-1",
            "gemini-4-neon",
            1800,
            now_ms - 12_000,
            now_ms - 11_000,
            now_ms - 2_000,
        );
        let mut inf_local = make_turn(
            "antigravity",
            "local",
            "local-c1",
            None,
            Some("local-agent"),
            "",
            "gemini-4-neon",
            0,
            now_ms - 1_000,
            now_ms - 500,
            now_ms - 500,
        );
        inf_local.step_idx = 2;
        inf_local.status = TurnStatus::InFlight;

        let mut inf_remote = make_turn(
            "antigravity",
            "linux-dev",
            "remote-c1",
            None,
            Some("remote-agent"),
            "",
            "gemini-4-neon",
            0,
            now_ms - 1_000,
            now_ms - 500,
            now_ms - 500,
        );
        inf_remote.step_idx = 2;
        inf_remote.status = TurnStatus::InFlight;

        engine.ingest_batch(
            "antigravity",
            vec![t_local, t_remote, inf_local, inf_remote],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            now_ms,
        );

        let snap = engine.snapshot(now_ms);
        let h_local = snap.hosts.iter().find(|h| h.host == "local").unwrap();
        let h_remote = snap.hosts.iter().find(|h| h.host == "linux-dev").unwrap();
        // 两台主机速率必须独立不同，且 linux-dev 明显高于本机
        assert!(h_remote.live_tok_s > h_local.live_tok_s + 50.0);
        // 数学线性一致性：各主机实时速率之和 == 全局 estimated_live_tok_s
        let sum_hosts = h_local.live_tok_s + h_remote.live_tok_s;
        assert!(
            (sum_hosts - snap.estimated_live_tok_s).abs() < 1e-6,
            "sum_hosts={sum_hosts} vs total={}",
            snap.estimated_live_tok_s
        );
    }

    #[test]
    fn day_peak_captures_earlier_today_and_never_below_live() {
        let mut engine = MetricsEngine::new(MetricsConfig {
            chart_seconds: 60,
            tz_offset_secs: 8 * 3600,
            ..Default::default()
        });
        engine.register_source_meta("antigravity", "Antigravity", 0x38BDF8);

        let now_ms = 1_798_420_900_000_i64;
        // 15 分钟前（超出 300s 环形缓冲！）发生过 300 tok/s 并发峰值
        let t_early1 = make_turn(
            "antigravity",
            "local",
            "early-1",
            None,
            Some("a1"),
            "r-early-1",
            "gemini-4-neon",
            1500,
            now_ms - 900_000,
            now_ms - 898_000,
            now_ms - 890_000,
        );
        let t_early2 = make_turn(
            "antigravity",
            "linux-dev",
            "early-2",
            None,
            Some("a2"),
            "r-early-2",
            "gemini-4-neon",
            1500,
            now_ms - 900_000,
            now_ms - 898_000,
            now_ms - 890_000,
        );
        engine.ingest_batch(
            "antigravity",
            vec![t_early1, t_early2],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            now_ms,
        );

        let snap1 = engine.snapshot(now_ms);
        assert!(snap1.today.day_peak_tok_s >= 299.0);
        assert!(snap1.today.day_peak_time_hhmm.is_some());

        // 若随后实时叠加（含在途估算）超过历史峰值，day_peak 必须同步 >= live
        let mut infs = Vec::new();
        for i in 0..5 {
            let mut t = make_turn(
                "antigravity",
                "linux-dev",
                &format!("burst-{i}"),
                None,
                Some("burst"),
                "",
                "gemini-4-neon",
                0,
                now_ms - 1_000,
                now_ms - 500,
                now_ms - 500,
            );
            t.step_idx = i + 1;
            t.status = TurnStatus::InFlight;
            infs.push(t);
        }
        engine.ingest_batch("antigravity", infs, Vec::new(), Vec::new(), Vec::new(), now_ms);
        let snap2 = engine.snapshot(now_ms);
        assert!(
            snap2.today.day_peak_tok_s >= snap2.estimated_live_tok_s.max(snap2.live_tok_s),
            "peak={} < live={}",
            snap2.today.day_peak_tok_s,
            snap2.estimated_live_tok_s
        );
    }

    #[test]
    fn stale_inflight_pruned_when_live_node_stops_generating() {
        let mut engine = MetricsEngine::new(MetricsConfig {
            chart_seconds: 60,
            tz_offset_secs: 8 * 3600,
            ..Default::default()
        });
        engine.register_source_meta("antigravity", "Antigravity", 0x38BDF8);

        let now_ms = 1_798_420_900_000_i64;
        // 先喂 1 笔完成历史建立同模型基准，使在途请求有 Fallback 参考
        let seed_turn = make_turn(
            "antigravity",
            "local",
            "ghost-1",
            None,
            Some("ghost"),
            "r-ghost-seed",
            "gemini-4-neon",
            1000,
            now_ms - 60_000,
            now_ms - 59_000,
            now_ms - 50_000,
        );
        let mut inf = make_turn(
            "antigravity",
            "local",
            "ghost-1",
            None,
            Some("ghost"),
            "",
            "gemini-4-neon",
            0,
            now_ms - 2_000,
            now_ms - 1_500,
            now_ms - 1_500,
        );
        inf.step_idx = 2;
        inf.status = TurnStatus::InFlight;
        let node_gen = LiveAgentNode {
            id: "ghost-1".into(),
            parent_id: None,
            root_id: None,
            source_id: "antigravity".into(),
            host: "local".into(),
            display_name: "ghost".into(),
            role: None,
            model: "gemini-4-neon-high".into(),
            effort: Some("high".into()),
            phase: AgentPhase::Generating,
            in_flight_start_ms: Some(now_ms - 2_000),
            last_line_ms: Some(now_ms),
            is_generating: true,
            generating_count: 1,
            active_tools: 0,
            active_tool_names: Vec::new(),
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
            last_active_ms: now_ms,
            children: Vec::new(),
        };
        engine.ingest_batch(
            "antigravity",
            vec![seed_turn, inf],
            Vec::new(),
            vec![node_gen.clone()],
            Vec::new(),
            now_ms,
        );
        assert!(engine.snapshot(now_ms).estimated_live_tok_s > 0.0);

        // 下一次快照该节点已不再生成 -> 立即剪除幽灵在途估算
        let mut node_idle = node_gen;
        node_idle.phase = AgentPhase::Idle;
        node_idle.in_flight_start_ms = None;
        node_idle.is_generating = false;
        node_idle.generating_count = 0;
        engine.ingest_batch(
            "antigravity",
            Vec::new(),
            Vec::new(),
            vec![node_idle],
            Vec::new(),
            now_ms + 2_000,
        );
        assert_eq!(engine.snapshot(now_ms + 2_000).estimated_live_tok_s, 0.0);
    }

    #[test]
    fn parent_and_child_agents_have_independent_rates_without_double_counting() {
        let mut engine = MetricsEngine::new(MetricsConfig {
            chart_seconds: 60,
            tz_offset_secs: 8 * 3600,
            ..Default::default()
        });
        engine.register_source_meta("antigravity", "Antigravity", 0x38BDF8);

        let now_ms = 1_798_420_900_000_i64;
        // 父对话（[t1,t7] = 60 tok/s）与子代理（[t1,t7] = 150 tok/s）同在本机且同用 gemini-4-neon
        let t_parent = make_turn(
            "antigravity",
            "local",
            "parent-c",
            None,
            Some("coordinator"),
            "r-par-1",
            "gemini-4-neon",
            600,
            now_ms - 40_000,
            now_ms - 38_000,
            now_ms - 30_000,
        );
        let t_child = make_turn(
            "antigravity",
            "local",
            "child-c",
            Some("parent-c"),
            Some("worker"),
            "r-chi-1",
            "gemini-4-neon",
            1500,
            now_ms - 40_000,
            now_ms - 38_000,
            now_ms - 30_000,
        );
        // 仅子代理进入在途生成态（已运行 3s 达到满幅），父对话保持静默等待
        let mut inf_child = make_turn(
            "antigravity",
            "local",
            "child-c",
            Some("parent-c"),
            Some("worker"),
            "",
            "gemini-4-neon",
            0,
            now_ms - 3_000,
            now_ms - 2_500,
            now_ms - 2_500,
        );
        inf_child.step_idx = 2;
        inf_child.status = TurnStatus::InFlight;

        engine.ingest_batch(
            "antigravity",
            vec![t_parent, t_child, inf_child],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            now_ms,
        );
        let snap = engine.snapshot(now_ms);
        assert_eq!(snap.agent_tree.len(), 1);
        let parent_node = &snap.agent_tree[0];
        let child_node = &parent_node.children[0];
        // 等待态父节点 live_tok_s 必须接近 0，子代理严格按近 10m 最近 3 笔 [t1,t7] = 150 tok/s
        assert!(parent_node.live_tok_s < 1.0, "parent={}", parent_node.live_tok_s);
        assert!(
            (child_node.live_tok_s - 150.0).abs() < 2.0,
            "child={}",
            child_node.live_tok_s
        );
        let h_local = snap.hosts.iter().find(|h| h.host == "local").unwrap();
        assert!((h_local.live_tok_s - child_node.live_tok_s).abs() < 1.0);
    }

    #[test]
    fn three_second_window_linear_ramp_and_clean_decay() {
        let mut engine = MetricsEngine::new(MetricsConfig {
            chart_seconds: 60,
            tz_offset_secs: 8 * 3600,
            ..Default::default()
        });
        engine.register_source_meta("antigravity", "Antigravity", 0x38BDF8);

        // 完成一轮 [t1, t7] = 10s, 1200 tok -> 120 tok/s
        let t0 = 1_798_420_900_000_i64;
        let t_steady = make_turn(
            "antigravity",
            "local",
            "c-win",
            None,
            Some("win-agent"),
            "r-win-1",
            "gemini-4-neon",
            1200,
            t0 - 10_000,
            t0 - 9_000,
            t0,
        );
        engine.ingest_batch("antigravity", vec![t_steady], Vec::new(), Vec::new(), Vec::new(), t0);

        assert!((engine.snapshot(t0).live_tok_s - 120.0).abs() < 1.0);
        assert!((engine.snapshot(t0 + 1_000).live_tok_s - 80.0).abs() < 1.0);
        assert!((engine.snapshot(t0 + 2_000).live_tok_s - 40.0).abs() < 1.0);
        assert!(engine.snapshot(t0 + 3_000).live_tok_s < 1e-6);

        // t0 + 5s 启动新在途轮次（近 10m 最近 3 笔 = 120 tok/s），验证 3s 线性爬升 40 -> 80 -> 120
        let mut inf = make_turn(
            "antigravity",
            "local",
            "c-win",
            None,
            Some("win-agent"),
            "",
            "gemini-4-neon",
            0,
            t0 + 5_000,
            t0 + 5_000,
            t0 + 5_000,
        );
        inf.step_idx = 2;
        inf.status = TurnStatus::InFlight;
        engine.ingest_batch("antigravity", vec![inf], Vec::new(), Vec::new(), Vec::new(), t0 + 6_000);
        assert!((engine.snapshot(t0 + 6_000).estimated_live_tok_s - 40.0).abs() < 1.0);
        assert!((engine.snapshot(t0 + 7_000).estimated_live_tok_s - 80.0).abs() < 1.0);
        assert!((engine.snapshot(t0 + 8_000).estimated_live_tok_s - 120.0).abs() < 1.0);
    }

    #[test]
    fn perf_formula_weighted_geometric_mean_matches_upstream() {
        // 1:1 校验上游 PerfSources.cs + PerfFormula.cs：
        // Antigravity 仅计 T(0.30), R(0.10), H(0.10)；即使传入 TTFT 与工具耗时也必须严格标记 NotRecorded 不计入分数！
        // T(0.30)=140/50=2.8, R(0.10)=51/20=2.55, H(0.10)=0.80/0.95=0.842105...
        let expected_weighted = (1000.0
            * ((0.30 * (2.8_f64).ln()
                + 0.10 * (2.55_f64).ln()
                + 0.10 * (0.80_f64 / 0.95).ln())
                / 0.50)
                .exp()
            + 0.5)
            .floor() as u32;

        let pd = compute_agent_perf_detail(AgentPerfInput {
            source_id: "antigravity",
            output_tokens: 14_000,
            thinking_tokens: 5_100,
            thinking_measured_ms: 100_000,
            thinking_samples: 5,
            total_input_tokens: 100_000,
            cached_input_tokens: 80_000,
            cache_samples: 5,
            measured_ms: 100_000,
            active_ms: 100_000,
            timed_requests: 5,
            ttft_samples_ms: &[800, 900, 1000, 1100, 1200],
            tool_durations_ms: &[5000, 6000, 7000, 8000],
            total_tools: 4,
            tool_failed: 2,
            host_name: "本机".into(),
            source_name: "Antigravity".into(),
            base_model: "gemini-4-neon".into(),
            full_model: "gemini-4-neon-high".into(),
        });

        assert!(pd.preliminary);
        assert_eq!(pd.speed_metrics.len(), 3);
        assert_eq!(pd.efficiency_metrics.len(), 4);
        assert_eq!(pd.speed_metrics[0].score, Some(2800));
        assert_eq!(pd.speed_metrics[1].score, None);
        assert_eq!(pd.speed_metrics[1].value_text, "不记录");
        assert_eq!(
            pd.speed_metrics[1].note,
            "Antigravity 不记录这项数据，所以不计入分数，也不会扣分。"
        );
        assert_eq!(perf_item_status(&pd.speed_metrics[1]), PerfItemStatus::NotRecorded);
        assert_eq!(pd.speed_metrics[2].score, Some(2550));
        assert_eq!(perf_item_status(&pd.efficiency_metrics[0]), PerfItemStatus::NotRecorded);
        assert_eq!(perf_item_status(&pd.efficiency_metrics[1]), PerfItemStatus::NotRecorded);
        assert_eq!(perf_item_status(&pd.efficiency_metrics[2]), PerfItemStatus::NotRecorded);
        assert_eq!(pd.efficiency_metrics[3].score, Some(842)); // 0.80 / 0.95 * 1000 = 842.1 -> 842
        assert_eq!(pd.total_score, expected_weighted);
        assert_eq!(pd.verdict, "极快");
        assert_eq!(pd.slowest_dim, "缓存命中");

        // 校验 PerfFormula.Order 7 项精确顺序：[T, L, N, R, H, U, S]
        let ordered = perf_components_in_order(&pd);
        let labels: Vec<&str> = ordered.iter().map(|m| m.label.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "输出吞吐",
                "首段延迟 P50",
                "行动节奏",
                "思考速度",
                "缓存命中",
                "工具耗时",
                "工具成功率"
            ]
        );

        // Claude Code 完整记录全部 7 项，全部命中上游参考基准（50 tok/s, 5.0s, 3.0 次/分, 20 tok/s, 95%, 400ms 几何均值, 95%）-> 总分精准 1000！
        let pd_ref = compute_agent_perf_detail(AgentPerfInput {
            source_id: "claude-code",
            output_tokens: 5_000,
            thinking_tokens: 2_000,
            thinking_measured_ms: 100_000,
            thinking_samples: 12,
            total_input_tokens: 100_000,
            cached_input_tokens: 95_000,
            cache_samples: 12,
            measured_ms: 100_000,
            active_ms: 400_000, // 20 tools / (400s / 60s) = 3.0 次/分 -> 1000
            timed_requests: 12,
            ttft_samples_ms: &[2500, 5000, 7500], // P50 = 5000ms -> 1000
            tool_durations_ms: &[200, 400, 800],  // geom_mean(200, 400, 800) = 400ms -> 1000
            total_tools: 20,
            tool_failed: 1, // 95% -> 1000
            host_name: "linux-dev".into(),
            source_name: "Claude Code".into(),
            base_model: "claude-sonnet-5-5".into(),
            full_model: "claude-sonnet-5-5-high".into(),
        });
        assert!(!pd_ref.preliminary);
        assert_eq!(pd_ref.ttft_p50_ms, Some(5000));
        assert_eq!(pd_ref.tool_p50_ms, Some(400));
        assert_eq!(pd_ref.total_score, 1000);
        assert_eq!(pd_ref.verdict, "稳健");
        for item in perf_components_in_order(&pd_ref) {
            assert_eq!(perf_item_status(item), PerfItemStatus::Recorded);
            assert_eq!(item.score, Some(1000), "component={}", item.label);
        }

        // T 无上限（如 1500 tok/s -> ratio = 30.0 -> 30,000），其余夹紧 [0.05, 20.0]
        let pd_uncapped = compute_agent_perf_detail(AgentPerfInput {
            source_id: "antigravity",
            output_tokens: 15_000,
            thinking_tokens: 0,
            thinking_measured_ms: 0,
            thinking_samples: 0,
            total_input_tokens: 0,
            cached_input_tokens: 0,
            cache_samples: 0,
            measured_ms: 10_000, // 1500 tok/s
            active_ms: 10_000,
            timed_requests: 10,
            ttft_samples_ms: &[],
            tool_durations_ms: &[],
            total_tools: 0,
            tool_failed: 0,
            host_name: "local".into(),
            source_name: "Antigravity".into(),
            base_model: "gemini-4-helium".into(),
            full_model: "gemini-helium-high".into(),
        });
        assert_eq!(pd_uncapped.total_score, 30_000);
        assert_eq!(perf_item_status(&pd_uncapped.speed_metrics[2]), PerfItemStatus::FewSamples);
        assert_eq!(perf_item_status(&pd_uncapped.efficiency_metrics[3]), PerfItemStatus::FewSamples);
    }

    #[test]
    fn perf_min_samples_3_and_sample_size_20_and_baseline_consistency() {
        let mut engine = MetricsEngine::new(MetricsConfig {
            tz_offset_secs: 8 * 3600,
            ..Default::default()
        });
        engine.register_source_meta("antigravity", "Antigravity", 0x38BDF8);
        let now_ms = 1_798_420_900_000_i64;

        // 1. 冷启动会话（仅 1 笔 0% 缓存样本）：必须无总分（score=0, perf_detail=None），绝不打出「797 偏慢」！
        let mut cold_turn = make_turn(
            "antigravity",
            "local",
            "cold-agent",
            None,
            Some("cold-start"),
            "r-cold-1",
            "gemini-4-neon",
            1000,
            now_ms - 20_000,
            now_ms - 18_000,
            now_ms - 10_000,
        );
        cold_turn.cache_read_tokens = 0;
        cold_turn.uncached_input_tokens = 100_000;

        // 2. 长会话（25 笔：前 5 笔慢速 10 tok/s，后 20 笔快速 200 tok/s）-> 仅取最新 20 笔（SampleSize=20）！
        let mut turns = vec![cold_turn];
        for i in 0..25_i64 {
            let is_fast = i >= 5;
            let out_toks = if is_fast { 2000 } else { 100 };
            let end_ms = now_ms - (25 - i) * 20_000;
            let mut tr = make_turn(
                "antigravity",
                "linux-dev",
                "steady-fast",
                None,
                Some("steady-fast"),
                &format!("r-fast-{i:02}"),
                "gemini-4-neon",
                out_toks,
                end_ms - 10_000,
                end_ms - 9_000,
                end_ms,
            );
            tr.step_idx = i + 1;
            turns.push(tr);
        }

        // 3. 另一同模型 Agent（4 笔 100 tok/s）-> 验证 vs_usual_pct 同 3 项口径基准对比且 3..=9 笔标 preliminary
        for i in 0..4_i64 {
            let end_ms = now_ms - (10 - i) * 20_000;
            let mut tr = make_turn(
                "antigravity",
                "linux-dev",
                "steady-mid",
                None,
                Some("steady-mid"),
                &format!("r-mid-{i:02}"),
                "gemini-4-neon",
                1000,
                end_ms - 10_000,
                end_ms - 9_000,
                end_ms,
            );
            tr.step_idx = i + 1;
            turns.push(tr);
        }

        engine.ingest_batch("antigravity", turns, Vec::new(), Vec::new(), Vec::new(), now_ms);
        let snap = engine.snapshot(now_ms);

        let cold = snap.agent_tree.iter().find(|n| n.id == "cold-agent").unwrap();
        assert_eq!(cold.score, 0);
        assert!(cold.perf_detail.is_none());

        let fast = snap.agent_tree.iter().find(|n| n.id == "steady-fast").unwrap();
        let fast_pd = fast.perf_detail.as_ref().expect("steady-fast scored");
        assert_eq!(fast_pd.timed_requests, 20); // SampleSize = 20 严格截断
        assert!(!fast_pd.preliminary); // >= 10 笔摘掉「初步」
        assert!((fast_pd.output_tok_s.unwrap() - 200.0).abs() < 1e-6); // 完全不受最早 5 笔慢速拖累
        assert!(fast_pd.vs_usual_pct.unwrap() > 0);

        let mid = snap.agent_tree.iter().find(|n| n.id == "steady-mid").unwrap();
        let mid_pd = mid.perf_detail.as_ref().expect("steady-mid scored");
        assert_eq!(mid_pd.timed_requests, 4);
        assert!(mid_pd.preliminary); // 3..=9 笔标「初步」
        assert!(mid_pd.vs_usual_pct.unwrap() < 0);
    }

    #[test]
    fn failed_and_unmeasured_turns_count_tokens_and_cost_without_polluting_speed() {
        let mut engine = MetricsEngine::new(MetricsConfig {
            tz_offset_secs: 8 * 3600,
            ..Default::default()
        });
        engine.register_source_meta("antigravity", "Antigravity", 0x38BDF8);
        let now_ms = 1_798_420_900_000_i64;

        // 1. 正常完成轮次：1000 tok / 10s = 100 tok/s
        let ok_turn = make_turn(
            "antigravity",
            "linux-dev",
            "c-fail",
            None,
            Some("worker-f"),
            "r-ok-1",
            "gemini-4-neon",
            1000,
            now_ms - 20_000,
            now_ms - 18_000,
            now_ms - 10_000,
        );
        // 2. 失败/取消但带 HasTokens 的轮次（unmeasured: measured_ms = 0）：200 tok 必须入账总输出与费用，但不污染 100 tok/s 均速
        let mut failed_turn = make_turn(
            "antigravity",
            "linux-dev",
            "c-fail",
            None,
            Some("worker-f"),
            "r-fail-2",
            "gemini-4-neon",
            200,
            now_ms - 8_000,
            now_ms - 7_000,
            now_ms - 5_000,
        );
        failed_turn.step_idx = 2;
        failed_turn.status = TurnStatus::Cancelled;
        failed_turn.measured_ms = 0;

        engine.ingest_batch(
            "antigravity",
            vec![ok_turn, failed_turn],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            now_ms,
        );
        let snap = engine.snapshot(now_ms);
        assert_eq!(snap.today.requests, 2);
        assert_eq!(snap.today.output_tokens, 1200);
        // 均速只按 measured_output / measured_ms = 1000 / 10s = 100 tok/s，不受失败轮次污染！
        assert!((snap.today.avg_tok_s - 100.0).abs() < 1e-6);
        // 两笔费用均已入账
        assert!(snap.today.cost_usd > 0.5);
    }

    #[test]
    fn upstream_recent_speeds_fallback_and_estimate_start_clamping() {
        let mut engine = MetricsEngine::new(MetricsConfig {
            chart_seconds: 60,
            tz_offset_secs: 8 * 3600,
            ..Default::default()
        });
        engine.register_source_meta("antigravity", "Antigravity", 0x38BDF8);
        let t0 = 1_798_420_900_000_i64;

        // Agent A 在近 10 分钟内有 4 笔（验证只取最新 3 笔 Σout/Σdur，且无 350 上限截断！）
        // 旧第 1 笔 50 tok/s，新 3 笔均为 500 tok/s（5000 tok / 10s）
        let t_old = make_turn(
            "antigravity",
            "linux-dev",
            "ag-a",
            None,
            Some("agent-a"),
            "r-a0",
            "gemini-4-helium",
            500,
            t0 - 120_000,
            t0 - 119_000,
            t0 - 110_000,
        );
        let mut turns = vec![t_old];
        for i in 0..3 {
            let mut tr = make_turn(
                "antigravity",
                "linux-dev",
                "ag-a",
                None,
                Some("agent-a"),
                &format!("r-a{}", i + 1),
                "gemini-4-helium",
                5000,
                t0 - 60_000 + i * 12_000,
                t0 - 59_000 + i * 12_000,
                t0 - 50_000 + i * 12_000,
            );
            tr.step_idx = i + 2;
            turns.push(tr);
        }

        // Agent B 无自有历史，回退同模型近 30m 均速；Agent A 在途估算从 max(start, latestEnd) 起算
        let mut inf_a = make_turn(
            "antigravity",
            "linux-dev",
            "ag-a",
            None,
            Some("agent-a"),
            "",
            "gemini-4-helium",
            0,
            t0 - 5_000,
            t0 - 5_000,
            t0 - 5_000,
        );
        inf_a.step_idx = 10;
        inf_a.status = TurnStatus::InFlight;
        turns.push(inf_a);

        let mut inf_b = make_turn(
            "antigravity",
            "local",
            "ag-b",
            None,
            Some("agent-b"),
            "",
            "gemini-4-helium",
            0,
            t0 - 5_000,
            t0 - 5_000,
            t0 - 5_000,
        );
        inf_b.step_idx = 1;
        inf_b.status = TurnStatus::InFlight;
        turns.push(inf_b);

        engine.ingest_batch("antigravity", turns, Vec::new(), Vec::new(), Vec::new(), t0);
        let snap = engine.snapshot(t0);
        let na = snap.agent_tree.iter().find(|n| n.id == "ag-a").unwrap();
        let nb = snap.agent_tree.iter().find(|n| n.id == "ag-b").unwrap();
        // Agent A 仅取最新 3 笔 -> 精准 500 tok/s（无 350 截断！）
        assert!((na.live_tok_s - 500.0).abs() < 2.0, "na={}", na.live_tok_s);
        // Agent B 回退同模型 4 笔 Σout/Σdur = (500 + 15000) / 40s = 387.5 tok/s
        assert!((nb.live_tok_s - 387.5).abs() < 2.0, "nb={}", nb.live_tok_s);
    }

    #[test]
    fn speed_engine_uses_last_line_ms_staleness_and_min_duration_500ms() {
        let mut engine = MetricsEngine::new(MetricsConfig {
            chart_seconds: 60,
            tz_offset_secs: 8 * 3600,
            ..Default::default()
        });
        engine.register_source_meta("antigravity", "Antigravity", 0x38BDF8);
        let t0 = 1_798_420_900_000_i64;

        // 1. 极短 50ms 响应（100 tok）：SpeedMath 拓宽至 500ms -> 200 tok/s（绝非 2000 tok/s 尖峰！）
        let t_fast = make_turn(
            "antigravity",
            "linux-dev",
            "ag-long",
            None,
            Some("long-gen"),
            "r-fast-1",
            "gemini-4-neon",
            100,
            t0 - 10_050,
            t0 - 10_040,
            t0 - 10_000,
        );
        // 2. 长生成（in_flight_start_ms 在 6 分钟前，但 last_line_ms 仅 5 秒前）仍应保持 Generating 与估算！
        let node_long = LiveAgentNode {
            id: "ag-long".into(),
            parent_id: None,
            root_id: None,
            source_id: "antigravity".into(),
            host: "linux-dev".into(),
            display_name: "long-gen".into(),
            role: None,
            model: "gemini-4-neon-high".into(),
            effort: Some("high".into()),
            phase: AgentPhase::Generating,
            in_flight_start_ms: Some(t0 - 360_000),
            last_line_ms: Some(t0 - 5_000),
            is_generating: true,
            generating_count: 1,
            active_tools: 0,
            active_tool_names: Vec::new(),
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
            last_active_ms: t0 - 5_000,
            children: Vec::new(),
        };
        engine.ingest_batch(
            "antigravity",
            vec![t_fast],
            Vec::new(),
            vec![node_long],
            Vec::new(),
            t0,
        );

        let snap_live = engine.snapshot(t0);
        assert_eq!(snap_live.generating_count, 1);
        assert!((snap_live.today.avg_tok_s - 200.0).abs() < 1e-6);
        assert!((snap_live.estimated_live_tok_s - 200.0).abs() < 1.0);

        // 3. 推进到 last_line_ms + 301s 后，按 StaleMs(300s) 自动回落为 Idle 且估速归零！
        let snap_stale = engine.snapshot(t0 + 296_000);
        assert_eq!(snap_stale.generating_count, 0);
        assert!(snap_stale.estimated_live_tok_s < 1e-6);
    }

    #[test]
    fn capsule_summary_matches_full_snapshot_and_caches_within_100ms() {
        let mut engine = MetricsEngine::new(MetricsConfig {
            redline_output: 2000.0,
            chart_seconds: 60,
            tz_offset_secs: 8 * 3600,
            ..Default::default()
        });
        engine.register_source_meta("antigravity", "Antigravity", 0x38BDF8);
        let t0 = 1_798_420_900_000_i64;

        let t1 = make_turn(
            "antigravity",
            "linux-dev",
            "ag-cap",
            None,
            Some("cap-worker"),
            "r-cap-1",
            "gemini-4-neon",
            1000,
            t0 - 10_000,
            t0 - 9_000,
            t0 - 2_000, // 1000 / 8s = 125 tok/s, overlaps 1s of [t0-3000, t0] -> 41.67 tok/s measured
        );
        let node = LiveAgentNode {
            id: "ag-cap".into(),
            parent_id: None,
            root_id: None,
            source_id: "antigravity".into(),
            host: "linux-dev".into(),
            display_name: "cap-worker".into(),
            role: None,
            model: "gemini-4-neon-high".into(),
            effort: Some("high".into()),
            phase: AgentPhase::Generating,
            in_flight_start_ms: Some(t0 - 2_000),
            last_line_ms: Some(t0 - 1_000),
            is_generating: true,
            generating_count: 1,
            active_tools: 0,
            active_tool_names: Vec::new(),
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
            last_active_ms: t0 - 1_000,
            children: Vec::new(),
        };
        engine.ingest_batch("antigravity", vec![t1], Vec::new(), vec![node], Vec::new(), t0);

        let cap = engine.capsule_summary(t0);
        let full = engine.snapshot_cached(t0);
        assert!((cap.live_tok_s - full.live_tok_s).abs() < 1e-6);
        assert!((cap.estimated_live_tok_s - full.estimated_live_tok_s).abs() < 1e-6);
        assert_eq!(cap.generating_count, full.generating_count);
        assert_eq!(cap.active_tools, full.active_tools);
        assert_eq!(cap.tier.index, full.tier.index);
        assert!(cap.is_estimating);

        // Within 100ms with no new data -> returns cached snapshot at t0
        let cached = engine.snapshot_cached(t0 + 50);
        assert_eq!(cached.now_ms, t0);
        // After 100ms -> recomputes at t0 + 150
        let fresh = engine.snapshot_cached(t0 + 150);
        assert_eq!(fresh.now_ms, t0 + 150);
    }

    #[test]
    fn agent_tree_filters_to_active_window_and_preserves_ancestors_and_today_totals() {
        let mut engine = MetricsEngine::new(MetricsConfig {
            chart_seconds: 60,
            tz_offset_secs: 8 * 3600,
            ..Default::default()
        });
        engine.register_source_meta("antigravity", "Antigravity", 0x38BDF8);
        let now_ms = 1_798_448_000_000_i64;

        // 1. 25 分钟前已结束的旧会话：应从 Agent 列表隐藏，但仍计入今日汇总
        let old_idle = make_turn(
            "antigravity",
            "local",
            "old-idle",
            None,
            Some("Old Finished Session"),
            "r-old-1",
            "gemini-4-neon",
            5000,
            now_ms - 25 * 60_000 - 10_000,
            now_ms - 25 * 60_000 - 9_000,
            now_ms - 25 * 60_000,
        );

        // 2. 4 分钟前刚结束的近期会话（<= 10m 窗口）：应保留展示
        let recent_idle = make_turn(
            "antigravity",
            "local",
            "recent-idle",
            None,
            Some("Recent Session"),
            "r-rec-1",
            "gemini-4-helium",
            1000,
            now_ms - 4 * 60_000 - 10_000,
            now_ms - 4 * 60_000 - 9_000,
            now_ms - 4 * 60_000,
        );

        // 3. 40 分钟前最后活动的父会话 + 30 分钟前结束的旧子代理 + 当前正在生成的活跃子代理
        let stale_parent = make_turn(
            "antigravity",
            "linux-dev",
            "stale-parent",
            None,
            Some("Swarm Coordinator"),
            "r-par-1",
            "gemini-4-neon",
            2000,
            now_ms - 40 * 60_000 - 10_000,
            now_ms - 40 * 60_000 - 9_000,
            now_ms - 40 * 60_000,
        );
        let stale_child = make_turn(
            "antigravity",
            "linux-dev",
            "stale-child",
            Some("stale-parent"),
            Some("Finished Worker"),
            "r-sc-1",
            "gemini-4-helium",
            1500,
            now_ms - 30 * 60_000 - 10_000,
            now_ms - 30 * 60_000 - 9_000,
            now_ms - 30 * 60_000,
        );
        let active_child_node = LiveAgentNode {
            id: "active-child".to_string(),
            parent_id: Some("stale-parent".to_string()),
            root_id: Some("stale-parent".to_string()),
            source_id: "antigravity".to_string(),
            host: "linux-dev".to_string(),
            display_name: "Active Worker".to_string(),
            role: Some("worker".to_string()),
            model: "gemini-4-neon".to_string(),
            effort: Some("high".to_string()),
            phase: AgentPhase::Generating,
            in_flight_start_ms: Some(now_ms - 3_000),
            last_line_ms: Some(now_ms - 1_000),
            is_generating: true,
            generating_count: 1,
            active_tools: 0,
            active_tool_names: Vec::new(),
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
            last_active_ms: now_ms - 1_000,
            children: Vec::new(),
        };

        engine.ingest_batch(
            "antigravity",
            vec![old_idle, recent_idle, stale_parent, stale_child],
            Vec::new(),
            vec![active_child_node],
            Vec::new(),
            now_ms,
        );

        let snap = engine.snapshot(now_ms);
        // 顶层仅剩 2 棵树：stale-parent（因有活跃子代理被回溯保留，排首位）+ recent-idle
        assert_eq!(snap.agent_tree.len(), 2);
        assert_eq!(snap.agent_tree[0].id, "stale-parent");
        assert_eq!(snap.agent_tree[0].children.len(), 1);
        assert_eq!(snap.agent_tree[0].children[0].id, "active-child");
        assert_eq!(snap.agent_tree[1].id, "recent-idle");
        // 旧会话 old-idle 与 stale-child 仍完整计入今日统计（5000 + 1000 + 2000 + 1500 = 9500）
        assert_eq!(snap.today.output_tokens, 9500);
        assert_eq!(snap.today.requests, 4);
    }
}
