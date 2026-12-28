//! 跨源统一数据模型与 [`AgentSource`] 可扩展采集接口。
//!
//! 严格隐私约束：所有结构只承载元数据、模型名称、Token 计数与耗时指标，
//! 绝不承载或暴露任何用户对话正文、提示词或密钥。

use serde::{Deserialize, Serialize};
use std::time::{SystemTime, UNIX_EPOCH};

/// 跨源 AI Agent 增量数据源抽象。
///
/// 首版内置 [`crate::sources::antigravity::AntigravitySource`]；
/// 后续扩展 Claude Code / Codex / DeepSeek 等只需实现此 trait。
pub trait AgentSource: Send {
    /// 源唯一标识（如 `"antigravity"`、`"claude-code"`、`"codex"`）。
    fn id(&self) -> &'static str;

    /// 源展示名称（如 `"Antigravity"`）。
    fn display_name(&self) -> &'static str;

    /// 源主题色（0xRRGGBB）。
    fn color_rgb(&self) -> u32;

    /// 增量拉取自上次轮询以来新完成或状态变更的请求样本。
    fn poll_incremental(&mut self) -> Vec<TurnSample>;

    /// 返回当前已知的活跃/近期 Agent 节点快照（含在途生成态与工具调用计数）。
    fn active_agents(&self) -> Vec<LiveAgentNode>;

    /// 可选：增量拉取工具调用事件（用于工具耗时与失败率统计）。
    fn poll_tool_events(&mut self) -> Vec<ToolCallSample> {
        Vec::new()
    }

    /// 可选：返回各监控主机（本机/远程 SSH）的连接状态。
    fn host_statuses(&self) -> Vec<HostConnectionStatus> {
        Vec::new()
    }
}

/// 单轮 LLM 响应状态（1:1 对齐上游 `AntigravityRecords.cs` `StepCodes` 语义）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    /// 完成（Antigravity `status = 3`）
    Completed,
    /// 开放/在途态（`IsOpen`: `status ∈ {1, 2, 8, 9, 11}` — PENDING/RUNNING/GENERATING/WAITING/QUEUED）
    InFlight,
    /// 取消 / 中断（`IsFailed` 子集：`status = 6`）
    Cancelled,
    /// 失败 / 错误 / 中断（`IsFailed`: `status ∈ {6, 7, 12}`，有 token 时仍计入总量与费用，不入均速分母）
    Failed,
    /// 其他终态状态码
    Other(u32),
}

impl TurnStatus {
    /// 上游 `StepCodes.IsOpen`: `status ∈ {1, 2, 8, 9, 11}`。
    pub fn is_agy_open(code: u32) -> bool {
        matches!(code, 1 | 2 | 8 | 9 | 11)
    }

    /// 上游 `StepCodes.IsFailed`: `status ∈ {6, 7, 12}`。
    pub fn is_agy_failed(code: u32) -> bool {
        matches!(code, 6 | 7 | 12)
    }

    pub fn from_agy_status(code: u32) -> Self {
        match code {
            3 => Self::Completed,
            1 | 2 | 8 | 9 | 11 => Self::InFlight,
            6 => Self::Cancelled,
            7 | 12 => Self::Failed,
            other => Self::Other(other),
        }
    }

    /// 是否属于上游 `IsFailed`（`Cancelled | Failed`）。
    pub fn is_failed(self) -> bool {
        matches!(self, Self::Cancelled | Self::Failed)
    }
}

/// 单轮模型请求采样（跨源统一结构）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnSample {
    /// 来源 ID（如 `"antigravity"`）
    pub source_id: String,
    /// 主机标识（`"local"` 或远程 SSH 主机名如 `"linux-dev"`）
    pub host: String,
    /// 会话 / Agent 唯一 ID
    pub conversation_id: String,
    /// 父会话 ID（Swarm worker 指向 coordinator / 父代理）
    pub parent_conversation_id: Option<String>,
    /// 根会话 ID
    pub root_conversation_id: Option<String>,
    /// Swarm worker 名称（来自 `trajectory_metadata_blob.f4.f1`）
    pub agent_name: Option<String>,
    /// 角色标记（如 `"worker"` / `"coordinator"`）
    pub agent_role: Option<String>,
    /// 主对话标题（来自 `conversation_summaries.db`）
    pub title: Option<String>,
    /// 步骤序号
    pub step_idx: i64,
    /// 响应唯一 ID（Antigravity `f9.f7`，用于跨 Fork 去重）
    pub response_id: String,
    /// 预计算的 64 位去重键（FNV-1a 哈希 `response_id`）
    pub dedup_key: Option<u64>,
    /// 状态
    pub status: TurnStatus,
    /// 原始模型枚举（Antigravity `steps.metadata.f11` / `f9.f1`）
    pub model_enum: u32,
    /// 基模型名（如 `"gemini-4-neon"`、`"gemini-4-helium"`）
    pub base_model: String,
    /// 含努力度变体的完整模型名（如 `"gemini-4-neon-high"`、`"gemini-helium-xhigh"`）
    pub full_model: String,
    /// 努力度徽章（`"low"` / `"medium"` / `"high"` / `"xhigh"`）
    pub effort: Option<String>,
    /// 未缓存输入 token（`f9.f2`）
    pub uncached_input_tokens: u64,
    /// 缓存命中读取 token（`f9.f5`）
    pub cache_read_tokens: u64,
    /// 缓存写入 token（如 Anthropic/Claude 源使用，Antigravity 为 0）
    pub cache_write_tokens: u64,
    /// 总输出 token（`f9.f3`，实测等于 `thinking + answer`）
    pub output_tokens: u64,
    /// 思考 / 推理输出 token（`f9.f9`）
    pub thinking_tokens: u64,
    /// 最终回答输出 token（`f9.f10`）
    pub answer_tokens: u64,
    /// 创建时间戳（UTC epoch 毫秒，`t1`）
    pub created_ms: i64,
    /// 首字 / 开始流式时间戳（UTC epoch 毫秒，`t6`）
    pub stream_start_ms: Option<i64>,
    /// 完成时间戳（UTC epoch 毫秒，`t7` 优先，缺省回退 `t8`）
    pub completed_ms: Option<i64>,
    /// 首字延迟 TTFT（`t6 - t1`，毫秒）
    pub ttft_ms: Option<u64>,
    /// 端到端测量耗时（`t7 - t1`，毫秒，与 AgentSpeed 口径一致）
    pub measured_ms: u64,
    /// 纯流式解码耗时（`t7 - t6`，毫秒）
    pub decode_ms: Option<u64>,
    /// 仅用于 `status=8` 在途流式速率测算的 `LENGTH(step_payload)` 字节长度（严禁读取正文）
    #[serde(default)]
    pub payload_bytes: u64,
    /// 本地时区日期归属（`YYYY-MM-DD`，按 `t1` 计算）
    pub local_date: String,
}

impl TurnSample {
    /// 是否包含任何有效 Token（对齐上游 `AntigravityUsage.HasTokens`）。
    pub fn has_tokens(&self) -> bool {
        self.uncached_input_tokens > 0
            || self.cache_read_tokens > 0
            || self.cache_write_tokens > 0
            || self.output_tokens > 0
            || self.thinking_tokens > 0
            || self.answer_tokens > 0
    }

    /// 总输入 token（含缓存命中与缓存写入，与 `#8` 口径 `f9.f2 + f9.f5` 一致）。
    pub fn total_input_tokens(&self) -> u64 {
        self.uncached_input_tokens
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_write_tokens)
    }

    /// 端到端平均输出速度（tok/s）。
    pub fn end_to_end_tok_s(&self) -> f64 {
        if self.measured_ms == 0 || self.output_tokens == 0 {
            return 0.0;
        }
        self.output_tokens as f64 / (self.measured_ms as f64 / 1000.0)
    }

    /// 纯解码阶段输出速度（tok/s）。
    pub fn decode_tok_s(&self) -> Option<f64> {
        let d = self.decode_ms?;
        if d == 0 || self.output_tokens == 0 {
            return None;
        }
        Some(self.output_tokens as f64 / (d as f64 / 1000.0))
    }
}

/// 单次工具调用事件采样（对齐 Antigravity `step_type = 132`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallSample {
    pub source_id: String,
    pub host: String,
    pub conversation_id: String,
    pub step_idx: i64,
    pub call_id: String,
    pub tool_name: String,
    /// 1/2 = 运行中，3 = 成功，4/7 = 失败
    pub status: u32,
    pub failed: bool,
    pub enqueued_ms: i64,
    pub started_ms: Option<i64>,
    pub ended_ms: Option<i64>,
    /// 执行耗时（`t8 - t6`，毫秒）
    pub duration_ms: Option<u64>,
    pub local_date: String,
}

impl ToolCallSample {
    pub fn is_active(&self) -> bool {
        self.status == 1 || self.status == 2
    }
}

/// Agent 性能详情中的单项子指标（1000 = 参考基准，无上限）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PerfMetricItem {
    /// 维度名（如 `"输出吞吐"`、`"首段延迟 P50"`、`"思考速度"`、`"工具耗时 P50"`、`"工具成功率"`、`"缓存命中"`）
    pub label: String,
    /// 原始指标展示文案（如 `"140 tok/s"`、`"2.10s"`、`"420ms"`、`"98.5%"`；无样本为 `"暂无"`）
    pub value_text: String,
    /// 原始指标数值（无样本时为 `None`）
    pub raw_value: Option<f64>,
    /// 基准化子分（1000 = 参考基准；无样本时为 `None`，不计入总分也不扣分）
    pub score: Option<u32>,
    /// 维度说明文案
    pub note: String,
}

/// 单个 Agent 的结构化性能详情（供悬停悬浮卡直接渲染，总分与 `LiveAgentNode.score` 严格一致）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentPerfDetail {
    /// 几何平均合成总分（1000 = 参考基准，无上限）
    pub total_score: u32,
    /// 相对 1000 基准的倍率（`total_score as f64 / 1000.0`）
    pub multiplier: f64,
    /// 有效计时请求 `< 10` 时为 `true`（界面显示「初步」胶囊与虚线下划线）
    pub preliminary: bool,
    /// 与同基模型当日平均分相比的百分比偏差（如 `+4` / `-12`；无同模型对比基线时为 `None`）
    pub vs_usual_pct: Option<i32>,
    /// 综合评价（`>=1800` 极快 / `>=1200` 较快 / `>=800` 稳健 / `<800` 偏慢）
    pub verdict: String,
    /// 分值最低的已记录维度名（如 `"缓存命中"` / `"首段延迟 P50"` / `"工具耗时 P50"`）
    pub slowest_dim: String,
    /// 「速度」分组子项（输出吞吐、首段延迟 P50、思考速度）
    pub speed_metrics: Vec<PerfMetricItem>,
    /// 「效率」分组子项（工具耗时 P50、工具成功率、缓存命中）
    pub efficiency_metrics: Vec<PerfMetricItem>,
    /// 「速度」分组几何平均子分
    pub speed_score: Option<u32>,
    /// 「效率」分组几何平均子分
    pub efficiency_score: Option<u32>,
    /// 便捷原始数值字段
    pub output_tok_s: Option<f64>,
    pub ttft_p50_ms: Option<u64>,
    pub thinking_tok_s: Option<f64>,
    pub tool_p50_ms: Option<u64>,
    pub tool_success_pct: Option<f64>,
    pub cache_hit_pct: Option<f64>,
    /// 有效计时请求数
    pub timed_requests: u32,
    /// 今日工具调用总数与失败数
    pub total_tools: u32,
    pub tool_failed: u32,
    /// 所属主机显示名（如 `"本机"` / `"linux-dev"`）
    pub host_name: String,
    /// 所属来源显示名（如 `"Antigravity"`）
    pub source_name: String,
    /// 基模型名（如 `"gemini-4-neon"`）
    pub base_model: String,
    /// 完整模型变体名（如 `"gemini-4-neon-xhigh"`）
    pub full_model: String,
    /// 统计窗口标签（如 `"今日有效样本"`）
    pub window_label: String,
}

/// 上游 `AgentPhase`（1:1 对齐 `AntigravityParser.UpdatePhase` 与 `AgentList.PhaseAt`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentPhase {
    #[default]
    Idle,
    Generating,
    Tools,
}

/// 实时 Agent 树节点（支持父→子嵌套）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LiveAgentNode {
    /// 节点唯一 ID（会话 UUID）
    pub id: String,
    /// 父节点 ID（Swarm worker 指向父会话 UUID）
    pub parent_id: Option<String>,
    /// 根会话 ID
    pub root_id: Option<String>,
    /// 来源 ID（如 `"antigravity"`）
    pub source_id: String,
    /// 所属主机（`"local"` / `"linux-dev"`）
    pub host: String,
    /// 展示名（优先 worker `agent_name`，否则主对话标题或短 ID）
    pub display_name: String,
    /// 角色（`"worker"` / `"coordinator"` 等）
    pub role: Option<String>,
    /// 当前或最近使用的模型名
    pub model: String,
    /// 努力度徽章（`low` / `medium` / `high` / `xhigh`）
    pub effort: Option<String>,
    /// 上游 1:1 实时阶段（`Idle` / `Generating` / `Tools`）
    #[serde(default)]
    pub phase: AgentPhase,
    /// 在途生成起始时间戳（UTC 毫秒，供 `SpeedEngine` 计算 `estimateStart = max(inFlightStartMs, latestEndMs)`）
    #[serde(default)]
    pub in_flight_start_ms: Option<i64>,
    /// 最近一步有效日志时间戳（UTC 毫秒，严格对应上游 `AgentInfo.LastLineMs`，用于 `300s` 陈旧判定）
    #[serde(default)]
    pub last_line_ms: Option<i64>,
    /// 是否正在流式生成（与 `phase == Generating` 同步）
    pub is_generating: bool,
    /// 当前正在生成的请求数（0 或 1，严格按 Agent 粒度）
    pub generating_count: u32,
    /// 当前运行中的工具数（0 或 1，严格按 Agent 粒度）
    pub active_tools: u32,
    /// 当前运行中的工具名称列表
    pub active_tool_names: Vec<String>,
    /// 实时输出速率（tok/s，含近期滚动窗口与在途估算）
    pub live_tok_s: f64,
    /// 今日平均输出速率（tok/s）
    pub avg_tok_s: f64,
    /// 今日输出 token
    pub today_output_tokens: u64,
    /// 今日总输入 token（含缓存）
    pub today_input_tokens: u64,
    /// 今日缓存命中 token
    pub today_cached_tokens: u64,
    /// 今日已完成请求数
    pub today_requests: u64,
    /// 今日工具调用总数
    pub today_tool_calls: u64,
    /// 今日工具失败次数
    pub today_tool_failures: u64,
    /// 透明性能评分（与 `perf_detail.total_score` 严格一致）
    pub score: u32,
    /// 结构化性能详情（供悬停悬浮卡直接渲染）
    #[serde(default)]
    pub perf_detail: Option<AgentPerfDetail>,
    /// 最近活跃时间（UTC 毫秒）
    pub last_active_ms: i64,
    /// 子 Agent 列表（由聚合引擎建树填充）
    pub children: Vec<LiveAgentNode>,
}

impl LiveAgentNode {
    /// 1:1 对齐上游 `AgentList.PhaseAt(agent, nowMs)`：`LastLineMs` 超过 `300s` 即回落为 `Idle`。
    pub fn effective_phase(&self, now_ms: i64) -> AgentPhase {
        let base_phase = match self.phase {
            AgentPhase::Idle if self.is_generating => AgentPhase::Generating,
            AgentPhase::Idle if self.active_tools > 0 => AgentPhase::Tools,
            other => other,
        };
        if let Some(last) = self.last_line_ms {
            if now_ms - last > 300_000 {
                return AgentPhase::Idle;
            }
        }
        base_phase
    }

    /// 子树（含自身）是否处于生成中状态。
    pub fn subtree_is_generating(&self) -> bool {
        self.is_generating || self.children.iter().any(|c| c.subtree_is_generating())
    }
}

/// 远程/本地主机连接状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum HostConnectionState {
    Connected,
    Reconnecting {
        backoff_secs: u64,
        last_error: String,
    },
    Offline {
        last_error: String,
    },
}

/// 主机连接状态报告。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostConnectionStatus {
    pub host: String,
    pub display_name: String,
    pub state: HostConnectionState,
    pub last_sync_ms: Option<i64>,
}

/// 主机维度汇总（用于面板「主机拆分」模块）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostSummary {
    pub host: String,
    pub display_name: String,
    pub live_tok_s: f64,
    pub today_output_tokens: u64,
    pub today_input_tokens: u64,
    pub today_cached_tokens: u64,
    pub today_requests: u64,
    pub today_cost_usd: f64,
    pub unpriced_requests: u64,
    pub generating_count: u32,
    pub active_tools: u32,
    pub status: HostConnectionState,
}

/// 来源维度汇总（当存在 ≥2 个活跃 `AgentSource` 时在面板显示「来源」栏）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceSummary {
    pub source_id: String,
    pub display_name: String,
    pub color_rgb: u32,
    pub live_tok_s: f64,
    pub today_output_tokens: u64,
    pub today_requests: u64,
    pub today_cost_usd: f64,
    pub active_agents: u32,
}

/// 今日全量汇总（与 `#8` 校验口径 100% 对齐）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TodaySummary {
    /// 本地时区日期 `YYYY-MM-DD`
    pub date: String,
    /// 总输出 token（`sum(f9.f3)`）
    pub output_tokens: u64,
    /// 思考/推理 token（`sum(f9.f9)`）
    pub thinking_tokens: u64,
    /// 回答 token（`sum(f9.f10)`）
    pub answer_tokens: u64,
    /// 总输入 token（含缓存：`sum(f9.f2 + f9.f5 + cache_write)`）
    pub input_tokens: u64,
    /// 未缓存输入 token（`sum(f9.f2)`）
    pub uncached_input_tokens: u64,
    /// 缓存命中 token（`sum(f9.f5)`）
    pub cached_input_tokens: u64,
    /// 缓存命中率（`0.0..=1.0`）
    pub cache_hit_rate: f64,
    /// 去重后已完成请求数
    pub requests: u64,
    /// 端到端总耗时（`sum(t7 - t1)`，毫秒）
    pub measured_ms: u64,
    /// 平均输出速度（`output / (measured_ms / 1000.0)`，tok/s）
    pub avg_tok_s: f64,
    /// 平均纯解码速度（`output / (sum(t7 - t6) / 1000.0)`，tok/s）
    pub avg_decode_tok_s: f64,
    /// 平均首字延迟 TTFT（毫秒）
    pub avg_ttft_ms: f64,
    /// 今日瞬时峰值速率（tok/s）
    pub day_peak_tok_s: f64,
    /// 今日峰值触发本地时间 `HH:MM`
    pub day_peak_time_hhmm: Option<String>,
    /// 今日峰值触发 UTC 毫秒时间戳
    pub day_peak_epoch_ms: Option<i64>,
    /// API 等值费用（USD）
    pub cost_usd: f64,
    /// 未定价请求数（例如 `gemini-4-helium` 且回退单价设为 `none`）
    pub unpriced_requests: u64,
    /// 今日工具调用次数
    pub tool_calls: u64,
    /// 今日工具调用失败次数
    pub tool_failures: u64,
}

impl Default for TodaySummary {
    fn default() -> Self {
        Self {
            date: String::new(),
            output_tokens: 0,
            thinking_tokens: 0,
            answer_tokens: 0,
            input_tokens: 0,
            uncached_input_tokens: 0,
            cached_input_tokens: 0,
            cache_hit_rate: 0.0,
            requests: 0,
            measured_ms: 0,
            avg_tok_s: 0.0,
            avg_decode_tok_s: 0.0,
            avg_ttft_ms: 0.0,
            day_peak_tok_s: 0.0,
            day_peak_time_hhmm: None,
            day_peak_epoch_ms: None,
            cost_usd: 0.0,
            unpriced_requests: 0,
            tool_calls: 0,
            tool_failures: 0,
        }
    }
}

/// 14 档 `vehicles` 车辆速率档位（1:1 对齐上游 `spec/assets/vehicles.json` + `SpeedTitle.cs`，
/// 全部按 `redline_output` 等比例归一化，默认红线 `2000 tok/s`）。
///
/// 14 个车标 `id` 与 `crates/agent-speed/assets/vehicles/<id>.svg` 文件名 100% 一致：
/// - `0`: `"idle"` 静止 (`0`, `#6B7280`)
/// - `1`: `"walk"` 步行 (`>0 .. <0.02`, `#64748B`)
/// - `2`: `"bicycle"` 自行车 (`0.02`, `#059669`)
/// - `3`: `"ebike"` 电动车 (`0.03`, `#0D9488`)
/// - `4`: `"motorcycle"` 摩托车 (`0.04`, `#0891B2`)
/// - `5`: `"car"` 汽车 (`0.06`, `#0284C7`)
/// - `6`: `"sportsCar"` 跑车 (`0.08`, `#0369A1`)
/// - `7`: `"bulletTrain"` 高铁 (`0.12`, `#0284C7`)
/// - `8`: `"raceCar"` 赛车 (`0.17`, `#2563EB`)
/// - `9`: `"maglev"` 磁悬浮列车 (`0.24`, `#4F46E5`)
/// - `10`: `"jetliner"` 喷气客机 (`0.34`, `#7C3AED`)
/// - `11`: `"fighterJet"` 战斗机 (`0.50`, `#A855F7`)
/// - `12`: `"hypersonic"` 高超音速飞机 (`0.70`, `#DC2626`)
/// - `13`: `"rocket"` 火箭 (`1.00`, `#D97706` — 达到红线)
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpeedTier {
    pub index: u8,
    pub id: String,
    pub label_zh: String,
    pub label_en: String,
    /// 当前档位颜色（0xRRGGBB）
    pub color_rgb: u32,
    /// 档位起始归一化比率（`tok_s / redline_output`）
    pub min_ratio: f64,
    /// 当前速率归一化进度（`0.0..=1.0`）
    pub normalized_progress: f64,
    /// 是否达到或超过红线速率
    pub is_redline: bool,
}

impl SpeedTier {
    /// 根据当前速率 `tok_s` 与红线阈值 `redline_output` 计算车辆档位与颜色（`>= ratio * redline` 命中）。
    pub fn from_speed(tok_s: f64, redline_output: f64) -> Self {
        let redline = if redline_output.is_finite() && redline_output > 0.0 {
            redline_output
        } else {
            2000.0
        };
        let speed = if tok_s.is_finite() && tok_s > 0.0 {
            tok_s
        } else {
            0.0
        };
        let ratio = speed / redline;
        let r = ratio + 1e-9; // 防止 IEEE-754 边界误差（如 1400/2000）
        let normalized_progress = ratio.clamp(0.0, 1.0);
        let is_redline = r >= 1.0;

        let (index, id, label_zh, label_en, color_rgb, min_ratio) = if speed <= 1e-6 {
            (0, "idle", "静止", "Idle", 0x6B7280, 0.0)
        } else if r < 0.02 {
            (1, "walk", "步行", "Walk", 0x64748B, 0.0)
        } else if r < 0.03 {
            (2, "bicycle", "自行车", "Bicycle", 0x059669, 0.02)
        } else if r < 0.04 {
            (3, "ebike", "电动车", "E-Bike", 0x0D9488, 0.03)
        } else if r < 0.06 {
            (4, "motorcycle", "摩托车", "Motorcycle", 0x0891B2, 0.04)
        } else if r < 0.08 {
            (5, "car", "汽车", "Car", 0x0284C7, 0.06)
        } else if r < 0.12 {
            (6, "sportsCar", "跑车", "Sports Car", 0x0369A1, 0.08)
        } else if r < 0.17 {
            (7, "bulletTrain", "高铁", "Bullet Train", 0x0284C7, 0.12)
        } else if r < 0.24 {
            (8, "raceCar", "赛车", "Race Car", 0x2563EB, 0.17)
        } else if r < 0.34 {
            (9, "maglev", "磁悬浮列车", "Maglev", 0x4F46E5, 0.24)
        } else if r < 0.50 {
            (10, "jetliner", "喷气客机", "Jetliner", 0x7C3AED, 0.34)
        } else if r < 0.70 {
            (11, "fighterJet", "战斗机", "Fighter Jet", 0xA855F7, 0.50)
        } else if r < 1.00 {
            (12, "hypersonic", "高超音速飞机", "Hypersonic", 0xDC2626, 0.70)
        } else {
            (13, "rocket", "火箭", "Rocket", 0xD97706, 1.00)
        };

        Self {
            index,
            id: id.to_string(),
            label_zh: label_zh.to_string(),
            label_en: label_en.to_string(),
            color_rgb,
            min_ratio,
            normalized_progress,
            is_redline,
        }
    }

    pub fn color_hex(&self) -> String {
        format!("#{:06X}", self.color_rgb & 0x00FF_FFFF)
    }

    pub fn rgb_tuple(&self) -> (u8, u8, u8) {
        (
            ((self.color_rgb >> 16) & 0xFF) as u8,
            ((self.color_rgb >> 8) & 0xFF) as u8,
            (self.color_rgb & 0xFF) as u8,
        )
    }
}

/// 当前 UTC epoch 毫秒。
pub fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 获取系统本地时区相对 UTC 的偏移秒数（中国默认 `+28800`，即 `Asia/Shanghai`）。
pub fn system_tz_offset_secs() -> i32 {
    #[cfg(windows)]
    {
        use windows::Win32::System::Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION};
        let mut tzi = TIME_ZONE_INFORMATION::default();
        // SAFETY: `GetTimeZoneInformation` writes to a valid stack struct.
        let id = unsafe { GetTimeZoneInformation(&mut tzi) };
        let extra = match id {
            2 => tzi.DaylightBias,
            1 => tzi.StandardBias,
            _ => 0,
        };
        let total_bias_mins = tzi.Bias.saturating_add(extra);
        -(total_bias_mins.saturating_mul(60))
    }
    #[cfg(not(windows))]
    {
        8 * 3600
    }
}

/// Howard Hinnant 公历转换：自 1970-01-01 起的天数 -> `(year, month, day)`。
pub fn civil_from_days(days_since_epoch: i64) -> (i32, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year as i32, m as u32, d as u32)
}

/// 将 UTC 毫秒时间戳按指定时区偏移格式化为本地日期 `YYYY-MM-DD`。
pub fn format_local_date(epoch_ms: i64, tz_offset_secs: i32) -> String {
    let local_secs = epoch_ms.div_euclid(1000) + tz_offset_secs as i64;
    let days = local_secs.div_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

/// 将 UTC 毫秒时间戳按指定时区偏移格式化为本地时间 `HH:MM`。
pub fn format_local_hhmm(epoch_ms: i64, tz_offset_secs: i32) -> String {
    let local_secs = epoch_ms.div_euclid(1000) + tz_offset_secs as i64;
    let sec_of_day = local_secs.rem_euclid(86_400);
    let hour = sec_of_day / 3600;
    let minute = (sec_of_day % 3600) / 60;
    format!("{hour:02}:{minute:02}")
}

/// 计算给定时间戳所属本地自然日 00:00:00 对应的 UTC 秒数。
pub fn local_day_start_epoch_secs(epoch_ms: i64, tz_offset_secs: i32) -> i64 {
    let local_secs = epoch_ms.div_euclid(1000) + tz_offset_secs as i64;
    let days = local_secs.div_euclid(86_400);
    days * 86_400 - tz_offset_secs as i64
}

/// 主机显示名映射（`"local"` -> `"本机"`）。
pub fn host_display_name(host: &str) -> String {
    if host == "local" {
        "本机".to_string()
    } else {
        host.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_date_conversion_handles_epoch_leap_and_tz() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(format_local_date(0, 0), "1970-01-01");
        assert_eq!(format_local_hhmm(0, 8 * 3600), "08:00");
        // 2024-02-29 16:30:00 UTC => 2024-03-01 00:30 UTC+8
        let leap_utc_ms = 1_709_224_200_000_i64;
        assert_eq!(format_local_date(leap_utc_ms, 0), "2024-02-29");
        assert_eq!(format_local_date(leap_utc_ms, 8 * 3600), "2024-03-01");
        assert_eq!(format_local_hhmm(leap_utc_ms, 8 * 3600), "00:30");
    }

    #[test]
    fn speed_tier_all_fourteen_levels_and_redline_scaling() {
        let redline = 2000.0;
        let cases: &[(f64, u8, &str, &str, u32, bool)] = &[
            (0.0, 0, "idle", "静止", 0x6B7280, false),
            (20.0, 1, "walk", "步行", 0x64748B, false),
            (40.0, 2, "bicycle", "自行车", 0x059669, false),
            (60.0, 3, "ebike", "电动车", 0x0D9488, false),
            (99.0, 4, "motorcycle", "摩托车", 0x0891B2, false),
            (120.0, 5, "car", "汽车", 0x0284C7, false),
            (160.0, 6, "sportsCar", "跑车", 0x0369A1, false),
            (321.0, 7, "bulletTrain", "高铁", 0x0284C7, false),
            (427.0, 8, "raceCar", "赛车", 0x2563EB, false),
            (571.0, 9, "maglev", "磁悬浮列车", 0x4F46E5, false),
            (680.0, 10, "jetliner", "喷气客机", 0x7C3AED, false),
            (1000.0, 11, "fighterJet", "战斗机", 0xA855F7, false),
            (1400.0, 12, "hypersonic", "高超音速飞机", 0xDC2626, false),
            (2000.0, 13, "rocket", "火箭", 0xD97706, true),
            (2500.0, 13, "rocket", "火箭", 0xD97706, true),
        ];

        for &(speed, idx, id, zh, color, is_red) in cases {
            let t = SpeedTier::from_speed(speed, redline);
            assert_eq!(t.index, idx, "speed={speed}");
            assert_eq!(t.id, id, "speed={speed}");
            assert_eq!(t.label_zh, zh, "speed={speed}");
            assert_eq!(t.color_rgb, color, "speed={speed}");
            assert_eq!(t.is_redline, is_red, "speed={speed}");
        }

        // 非 2000 红线等比例缩放验证（redline = 1000）
        assert_eq!(SpeedTier::from_speed(20.0, 1000.0).id, "bicycle");
        assert_eq!(SpeedTier::from_speed(120.0, 1000.0).id, "bulletTrain");
        assert_eq!(SpeedTier::from_speed(240.0, 1000.0).id, "maglev");
        assert_eq!(SpeedTier::from_speed(700.0, 1000.0).id, "hypersonic");
        let r1000 = SpeedTier::from_speed(1000.0, 1000.0);
        assert_eq!(r1000.id, "rocket");
        assert!(r1000.is_redline);
        assert!((r1000.normalized_progress - 1.0).abs() < 1e-9);
    }
}
