//! 零外部依赖、永不 panic 的极简 Protobuf Wire 解码器与 Antigravity 元数据解析器。
//!
//! 严格按规格书 `#8` 解析：
//! - `trajectory_metadata_blob` (`id = 'main'`): `f3`, `f4.f1`, `f5`, `f6`, `f8.f1`, `f18`
//! - `steps.metadata` (`step_type = 15`): `t1/t6/t7/t8/t32`, `f9`（5 项 token + `f9.f7` response_id）, `f11` model_enum
//! - `steps.metadata` (`step_type = 132`): `f4.f1` call_id, `f4.f2` tool_name, `t1/t6/t8`
//! - `gen_metadata`: `f1.f3 -> f1.f19`（基模型名）, `f3.f1 -> f3.f28`（含 effort 变体串）
//!
//! 隐私红线：绝不解码或返回 `steps.step_payload` 或任何用户对话正文。

use std::collections::HashMap;

/// Protobuf wire 值视图（零拷贝切片）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireValue<'a> {
    Varint(u64),
    Fixed64(u64),
    Bytes(&'a [u8]),
    Fixed32(u32),
}

impl<'a> WireValue<'a> {
    pub fn as_varint(self) -> Option<u64> {
        match self {
            WireValue::Varint(v) => Some(v),
            _ => None,
        }
    }

    pub fn as_bytes(self) -> Option<&'a [u8]> {
        match self {
            WireValue::Bytes(b) => Some(b),
            _ => None,
        }
    }

    pub fn as_str(self) -> Option<&'a str> {
        let b = self.as_bytes()?;
        std::str::from_utf8(b).ok()
    }
}

/// 安全的 Protobuf Wire 字段迭代器。遇到截断、溢出或非法 wire type 时平稳终止，绝不 panic。
pub struct WireIter<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> WireIter<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn read_varint(&mut self) -> Option<u64> {
        let mut val: u64 = 0;
        let mut shift: u32 = 0;
        for _ in 0..10 {
            if self.pos >= self.buf.len() {
                return None;
            }
            let b = self.buf[self.pos];
            self.pos += 1;
            if shift == 63 && (b & 0xFE) != 0 {
                return None;
            }
            val |= ((b & 0x7F) as u64) << shift;
            if (b & 0x80) == 0 {
                return Some(val);
            }
            shift += 7;
        }
        None
    }
}

impl<'a> Iterator for WireIter<'a> {
    type Item = (u32, WireValue<'a>);

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.buf.len() {
            return None;
        }
        let tag = self.read_varint()?;
        let field_num = u32::try_from(tag >> 3).ok()?;
        if field_num == 0 {
            self.pos = self.buf.len();
            return None;
        }
        let wire_type = (tag & 0x07) as u8;
        match wire_type {
            0 => {
                let v = self.read_varint()?;
                Some((field_num, WireValue::Varint(v)))
            }
            1 => {
                let end = self.pos.checked_add(8)?;
                if end > self.buf.len() {
                    self.pos = self.buf.len();
                    return None;
                }
                let arr: [u8; 8] = self.buf[self.pos..end].try_into().ok()?;
                self.pos = end;
                Some((field_num, WireValue::Fixed64(u64::from_le_bytes(arr))))
            }
            2 => {
                let len_u64 = self.read_varint()?;
                let len = usize::try_from(len_u64).ok()?;
                let end = self.pos.checked_add(len)?;
                if end > self.buf.len() {
                    self.pos = self.buf.len();
                    return None;
                }
                let slice = &self.buf[self.pos..end];
                self.pos = end;
                Some((field_num, WireValue::Bytes(slice)))
            }
            5 => {
                let end = self.pos.checked_add(4)?;
                if end > self.buf.len() {
                    self.pos = self.buf.len();
                    return None;
                }
                let arr: [u8; 4] = self.buf[self.pos..end].try_into().ok()?;
                self.pos = end;
                Some((field_num, WireValue::Fixed32(u32::from_le_bytes(arr))))
            }
            _ => {
                self.pos = self.buf.len();
                None
            }
        }
    }
}

/// 解析 `google.protobuf.Timestamp { int64 seconds = 1; int32 nanos = 2; }` 为 UTC 毫秒。
pub fn parse_timestamp_ms(bytes: &[u8]) -> Option<i64> {
    let mut secs: Option<i64> = None;
    let mut nanos: u64 = 0;
    for (fn_num, val) in WireIter::new(bytes) {
        match (fn_num, val) {
            (1, WireValue::Varint(v)) => secs = Some(v as i64),
            (2, WireValue::Varint(v)) => nanos = v.min(999_999_999),
            _ => {}
        }
    }
    let s = secs?;
    s.checked_mul(1000)?.checked_add((nanos / 1_000_000) as i64)
}

/// 解析 `trajectory_metadata_blob` (`id = 'main'`)。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrajectoryMetaBlob {
    /// `f2`: 会话创建时间戳（UTC 毫秒，`CortexTrajectoryMetadata.created_at`，用于过滤 Fork 复制历史）
    pub created_ms: Option<i64>,
    /// `f3`: trajectory/conversation UUID
    pub uuid: Option<String>,
    /// `f4.f1`: Swarm agent name（如 `"agent-speed-core-author"`）
    pub agent_name: Option<String>,
    /// `f5`: 父会话 UUID
    pub parent_conversation_id: Option<String>,
    /// `f6`: 根会话 UUID
    pub root_conversation_id: Option<String>,
    /// `f8.f1`: Swarm 角色标记（如 `"worker"`）
    pub swarm_role: Option<String>,
    /// `f18`: 项目 UUID 或 `"outside-of-project"`
    pub project_id: Option<String>,
}

pub fn parse_trajectory_metadata_blob(data: &[u8]) -> TrajectoryMetaBlob {
    let mut out = TrajectoryMetaBlob::default();
    for (fn_num, val) in WireIter::new(data) {
        match fn_num {
            2 => {
                if let Some(ts) = val.as_bytes().and_then(parse_timestamp_ms) {
                    out.created_ms = Some(ts);
                }
            }
            3 => {
                if let Some(s) = val.as_str() {
                    if !s.is_empty() {
                        out.uuid = Some(s.to_string());
                    }
                }
            }
            4 => {
                if let Some(sub) = val.as_bytes() {
                    for (sfn, sval) in WireIter::new(sub) {
                        if sfn == 1 {
                            if let Some(s) = sval.as_str() {
                                if !s.is_empty() {
                                    out.agent_name = Some(s.to_string());
                                }
                            }
                        }
                    }
                }
            }
            5 => {
                if let Some(s) = val.as_str() {
                    if !s.is_empty() {
                        out.parent_conversation_id = Some(s.to_string());
                    }
                }
            }
            6 => {
                if let Some(s) = val.as_str() {
                    if !s.is_empty() {
                        out.root_conversation_id = Some(s.to_string());
                    }
                }
            }
            8 => {
                if let Some(sub) = val.as_bytes() {
                    for (sfn, sval) in WireIter::new(sub) {
                        if sfn == 1 {
                            if let Some(s) = sval.as_str() {
                                if !s.is_empty() {
                                    out.swarm_role = Some(s.to_string());
                                }
                            }
                        }
                    }
                }
            }
            18 => {
                if let Some(s) = val.as_str() {
                    if !s.is_empty() {
                        out.project_id = Some(s.to_string());
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// `step_type = 15` (`PLANNER_RESPONSE`) 中 `f9` 用量字段。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageProto {
    /// `f9.f1`
    pub model_enum: u32,
    /// `f9.f2`: 未缓存输入 token
    pub uncached_input: u64,
    /// `f9.f3`: 总输出 token
    pub output: u64,
    /// `f9.f5`: 缓存命中读取 token
    pub cache_read: u64,
    /// `f9.f6`: 用量类型（实测多为 24）
    pub usage_kind: u32,
    /// `f9.f7`: response_id（完成态唯一，用于跨 Fork 去重）
    pub response_id: String,
    /// `f9.f9`: 思考/推理输出 token
    pub thinking_output: u64,
    /// `f9.f10`: 最终回答输出 token
    pub answer_output: u64,
    /// `f9.f11`: message_id（上游 `AntigravityRecords.cs` 优先作为响应去重键，空则回退 `f9.f7`）
    pub message_id: String,
}

/// 任意 `steps.metadata` 的全部时间戳字段（1:1 对齐上游 `AntigravityStep`：`f1/f6/f7/f8/f22/f32`）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StepTimes {
    pub t1_created_ms: Option<i64>,
    pub t6_viewable_ms: Option<i64>,
    pub t7_finished_ms: Option<i64>,
    pub t8_completed_ms: Option<i64>,
    pub t22_last_chunk_ms: Option<i64>,
    pub t32_started_ms: Option<i64>,
}

impl StepTimes {
    /// 对应上游 `AntigravityStep.LatestTime`：所有有效时间戳的最大值。
    pub fn latest_time(&self) -> Option<i64> {
        [
            self.t1_created_ms,
            self.t6_viewable_ms,
            self.t7_finished_ms,
            self.t8_completed_ms,
            self.t22_last_chunk_ms,
            self.t32_started_ms,
        ]
        .into_iter()
        .flatten()
        .max()
    }
}

/// 提取任意 `step_type` 的 `steps.metadata` 时间戳集合（`f1/f6/f7/f8/f22/f32`）。
pub fn parse_step_times(data: &[u8]) -> StepTimes {
    let mut out = StepTimes::default();
    for (fn_num, val) in WireIter::new(data) {
        match fn_num {
            1 => out.t1_created_ms = val.as_bytes().and_then(parse_timestamp_ms),
            6 => out.t6_viewable_ms = val.as_bytes().and_then(parse_timestamp_ms),
            7 => out.t7_finished_ms = val.as_bytes().and_then(parse_timestamp_ms),
            8 => out.t8_completed_ms = val.as_bytes().and_then(parse_timestamp_ms),
            22 => out.t22_last_chunk_ms = val.as_bytes().and_then(parse_timestamp_ms),
            32 => out.t32_started_ms = val.as_bytes().and_then(parse_timestamp_ms),
            _ => {}
        }
    }
    out
}

/// `executor_metadata` 单行解析结果（1:1 对齐上游 `AntigravityDecoder.Executor`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExecutorMeta {
    /// `f1`: 终止原因（`!= 0` 表示执行器已结束该轮运行）
    pub termination_reason: i64,
    /// `f3`: 本次执行覆盖的最后一步 `idx`
    pub last_step_idx: i64,
    /// `f10.f1.f28`: 规划模型名（可选）
    pub model: Option<String>,
    /// `f10.f1.f56.f19`: thinking_level（`1=low`, `2=medium`, `3=high`）
    pub thinking_level: Option<String>,
}

/// 解析 `executor_metadata.data`（1:1 对齐 `AntigravityRecords.cs:264-278`）。
pub fn parse_executor_metadata(data: &[u8]) -> ExecutorMeta {
    let mut out = ExecutorMeta::default();
    for (fn_num, val) in WireIter::new(data) {
        match fn_num {
            1 => {
                if let Some(v) = val.as_varint() {
                    out.termination_reason = v as i64;
                }
            }
            3 => {
                if let Some(v) = val.as_varint() {
                    out.last_step_idx = v as i64;
                }
            }
            10 => {
                if let Some(cascade) = val.as_bytes() {
                    for (cfn, cval) in WireIter::new(cascade) {
                        if cfn == 1 {
                            if let Some(planner) = cval.as_bytes() {
                                for (pfn, pval) in WireIter::new(planner) {
                                    match pfn {
                                        28 => {
                                            if let Some(s) = pval.as_str() {
                                                if !s.is_empty() {
                                                    out.model = Some(s.to_string());
                                                }
                                            }
                                        }
                                        56 => {
                                            if let Some(comp) = pval.as_bytes() {
                                                for (kfn, kval) in WireIter::new(comp) {
                                                    if kfn == 19 {
                                                        if let Some(lv) = kval.as_varint() {
                                                            out.thinking_level = match lv {
                                                                1 => Some("low".to_string()),
                                                                2 => Some("medium".to_string()),
                                                                3 => Some("high".to_string()),
                                                                _ => None,
                                                            };
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// `step_type = 15` (`PLANNER_RESPONSE`) 的 `steps.metadata` 解析结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlannerStepMeta {
    /// `f1`: 创建时间戳（毫秒）
    pub t1_created_ms: Option<i64>,
    /// `f6`: 首字 / 开始流式时间戳（毫秒）
    pub t6_stream_start_ms: Option<i64>,
    /// `f7`: 生成完成时间戳（毫秒）
    pub t7_completed_ms: Option<i64>,
    /// `f8`: 结束时间戳（毫秒，兜底用）
    pub t8_ended_ms: Option<i64>,
    /// `f22`: 最后一块流式时间戳（毫秒，`LastChunkMs`）
    pub t22_last_chunk_ms: Option<i64>,
    /// `f32`: 附加时间戳（毫秒）
    pub t32_ms: Option<i64>,
    /// `f9`: 完整 5 项 token + response_id
    pub usage: UsageProto,
    /// `f11`: 模型枚举
    pub model_enum: u32,
    /// `f35`: request_id
    pub request_id: Option<String>,
}

impl PlannerStepMeta {
    /// 有效模型枚举：优先 `f11`，否则回退 `f9.f1`。
    pub fn effective_model_enum(&self) -> u32 {
        if self.model_enum != 0 {
            self.model_enum
        } else {
            self.usage.model_enum
        }
    }

    /// 有效完成时间戳：优先 `t7`，缺省回退 `t8`。
    pub fn effective_completed_ms(&self) -> Option<i64> {
        self.t7_completed_ms.or(self.t8_ended_ms)
    }

    /// 端到端耗时 `t7 - t1`（毫秒，与 `#8` 校验公式完全一致）。
    pub fn measured_ms(&self) -> u64 {
        match (self.t1_created_ms, self.effective_completed_ms()) {
            (Some(t1), Some(t7)) if t7 >= t1 => (t7 - t1) as u64,
            _ => 0,
        }
    }

    /// 首字延迟 `t6 - t1`（毫秒）。
    pub fn ttft_ms(&self) -> Option<u64> {
        match (self.t1_created_ms, self.t6_stream_start_ms) {
            (Some(t1), Some(t6)) if t6 >= t1 => Some((t6 - t1) as u64),
            _ => None,
        }
    }

    /// 纯解码耗时 `t7 - t6`（毫秒）。
    pub fn decode_ms(&self) -> Option<u64> {
        match (self.t6_stream_start_ms, self.effective_completed_ms()) {
            (Some(t6), Some(t7)) if t7 >= t6 => Some((t7 - t6) as u64),
            _ => None,
        }
    }
}

pub fn parse_planner_step_metadata(data: &[u8]) -> PlannerStepMeta {
    let mut out = PlannerStepMeta::default();
    for (fn_num, val) in WireIter::new(data) {
        match fn_num {
            1 => out.t1_created_ms = val.as_bytes().and_then(parse_timestamp_ms),
            6 => out.t6_stream_start_ms = val.as_bytes().and_then(parse_timestamp_ms),
            7 => out.t7_completed_ms = val.as_bytes().and_then(parse_timestamp_ms),
            8 => out.t8_ended_ms = val.as_bytes().and_then(parse_timestamp_ms),
            22 => out.t22_last_chunk_ms = val.as_bytes().and_then(parse_timestamp_ms),
            32 => out.t32_ms = val.as_bytes().and_then(parse_timestamp_ms),
            9 => {
                if let Some(sub) = val.as_bytes() {
                    for (sfn, sval) in WireIter::new(sub) {
                        match sfn {
                            1 => {
                                if let Some(v) = sval.as_varint() {
                                    out.usage.model_enum = v as u32;
                                }
                            }
                            2 => {
                                if let Some(v) = sval.as_varint() {
                                    out.usage.uncached_input = v;
                                }
                            }
                            3 => {
                                if let Some(v) = sval.as_varint() {
                                    out.usage.output = v;
                                }
                            }
                            5 => {
                                if let Some(v) = sval.as_varint() {
                                    out.usage.cache_read = v;
                                }
                            }
                            6 => {
                                if let Some(v) = sval.as_varint() {
                                    out.usage.usage_kind = v as u32;
                                }
                            }
                            7 => {
                                if let Some(s) = sval.as_str() {
                                    out.usage.response_id = s.to_string();
                                }
                            }
                            9 => {
                                if let Some(v) = sval.as_varint() {
                                    out.usage.thinking_output = v;
                                }
                            }
                            10 => {
                                if let Some(v) = sval.as_varint() {
                                    out.usage.answer_output = v;
                                }
                            }
                            11 => {
                                if let Some(s) = sval.as_str() {
                                    if !s.is_empty() {
                                        out.usage.message_id = s.to_string();
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            11 => {
                if let Some(v) = val.as_varint() {
                    out.model_enum = v as u32;
                }
            }
            35 => {
                if let Some(s) = val.as_str() {
                    if !s.is_empty() {
                        out.request_id = Some(s.to_string());
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// `step_type = 132`（工具调用）的 `steps.metadata` 解析结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolStepMeta {
    pub t1_enqueued_ms: Option<i64>,
    pub t6_started_ms: Option<i64>,
    pub t8_ended_ms: Option<i64>,
    pub call_id: String,
    pub tool_name: String,
}

impl ToolStepMeta {
    /// 工具执行耗时 `t8 - t6`（毫秒）。
    pub fn duration_ms(&self) -> Option<u64> {
        match (self.t6_started_ms, self.t8_ended_ms) {
            (Some(t6), Some(t8)) if t8 >= t6 => Some((t8 - t6) as u64),
            _ => None,
        }
    }
}

pub fn parse_tool_step_metadata(data: &[u8]) -> ToolStepMeta {
    let mut out = ToolStepMeta::default();
    for (fn_num, val) in WireIter::new(data) {
        match fn_num {
            1 => out.t1_enqueued_ms = val.as_bytes().and_then(parse_timestamp_ms),
            6 => out.t6_started_ms = val.as_bytes().and_then(parse_timestamp_ms),
            8 => out.t8_ended_ms = val.as_bytes().and_then(parse_timestamp_ms),
            4 => {
                if let Some(sub) = val.as_bytes() {
                    for (sfn, sval) in WireIter::new(sub) {
                        match sfn {
                            1 => {
                                if let Some(s) = sval.as_str() {
                                    out.call_id = s.to_string();
                                }
                            }
                            2 => {
                                if let Some(s) = sval.as_str() {
                                    out.tool_name = s.to_string();
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// 动态解析自 `gen_metadata` 的模型目录条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelInfo {
    pub base_model: String,
    pub full_variant: String,
    pub effort: Option<String>,
}

/// 动态维护 `model_enum -> ModelInfo` 映射表（优先以库内 `gen_metadata` 为准，绝不依赖硬编码覆盖）。
#[derive(Debug, Clone, Default)]
pub struct ModelCatalog {
    entries: HashMap<u32, ModelInfo>,
}

impl ModelCatalog {
    pub fn new() -> Self {
        Self::default()
    }

    /// 从单条 `gen_metadata.data` 增量吸收 `f1`（基模型）与 `f3`（含 effort 变体串）映射。
    pub fn ingest_gen_metadata(&mut self, data: &[u8]) {
        for (fn_num, val) in WireIter::new(data) {
            match fn_num {
                1 => {
                    if let Some(sub) = val.as_bytes() {
                        let mut model_enum: Option<u32> = None;
                        let mut base_name: Option<String> = None;
                        for (sfn, sval) in WireIter::new(sub) {
                            match sfn {
                                3 => model_enum = sval.as_varint().map(|v| v as u32),
                                19 => {
                                    if let Some(s) = sval.as_str() {
                                        if !s.is_empty() {
                                            base_name = Some(s.to_string());
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                        if let (Some(code), Some(base)) = (model_enum, base_name) {
                            self.record_base(code, base);
                        }
                    }
                }
                3 => {
                    if let Some(sub) = val.as_bytes() {
                        let mut model_enum: Option<u32> = None;
                        let mut full_variant: Option<String> = None;
                        for (sfn, sval) in WireIter::new(sub) {
                            match sfn {
                                1 => model_enum = sval.as_varint().map(|v| v as u32),
                                28 => {
                                    if let Some(s) = sval.as_str() {
                                        if !s.is_empty() {
                                            full_variant = Some(s.to_string());
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                        if let (Some(code), Some(full)) = (model_enum, full_variant) {
                            self.record_variant(code, full);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    pub fn record_base(&mut self, model_enum: u32, base_model: String) {
        if model_enum == 0 || base_model.is_empty() {
            return;
        }
        let entry = self.entries.entry(model_enum).or_insert_with(|| ModelInfo {
            base_model: base_model.clone(),
            full_variant: base_model.clone(),
            effort: None,
        });
        entry.base_model = base_model;
        if entry.effort.is_none() {
            entry.effort = extract_effort(&entry.base_model, &entry.full_variant);
        }
    }

    pub fn record_variant(&mut self, model_enum: u32, full_variant: String) {
        if model_enum == 0 || full_variant.is_empty() {
            return;
        }
        let entry = self.entries.entry(model_enum).or_insert_with(|| {
            let inferred_base = strip_effort_suffix(&full_variant).to_string();
            ModelInfo {
                base_model: inferred_base,
                full_variant: full_variant.clone(),
                effort: None,
            }
        });
        entry.full_variant = full_variant;
        entry.effort = extract_effort(&entry.base_model, &entry.full_variant);
    }

    /// 合并另一份目录（例如将某 `.db` 的 `gen_metadata` 汇聚到全局缓存）。
    pub fn merge_from(&mut self, other: &ModelCatalog) {
        for (&code, info) in &other.entries {
            self.record_base(code, info.base_model.clone());
            if info.full_variant != info.base_model || info.effort.is_some() {
                self.record_variant(code, info.full_variant.clone());
            }
        }
    }

    /// 查询枚举对应的 `(base_model, full_variant, effort)`；若尚未见过则提供兜底回退。
    pub fn resolve(&self, model_enum: u32) -> ModelInfo {
        if let Some(info) = self.entries.get(&model_enum) {
            return info.clone();
        }
        match model_enum {
            1532 => ModelInfo {
                base_model: "gemini-4-neon".into(),
                full_variant: "gemini-4-neon-high".into(),
                effort: Some("high".into()),
            },
            1535 => ModelInfo {
                base_model: "gemini-4-neon".into(),
                full_variant: "gemini-4-neon-xhigh".into(),
                effort: Some("xhigh".into()),
            },
            1556 => ModelInfo {
                base_model: "gemini-4-helium".into(),
                full_variant: "gemini-helium-high".into(),
                effort: Some("high".into()),
            },
            1558 => ModelInfo {
                base_model: "gemini-4-helium".into(),
                full_variant: "gemini-helium-low".into(),
                effort: Some("low".into()),
            },
            1559 => ModelInfo {
                base_model: "gemini-4-helium".into(),
                full_variant: "gemini-helium-xhigh".into(),
                effort: Some("xhigh".into()),
            },
            0 => ModelInfo {
                base_model: "unknown".into(),
                full_variant: "unknown".into(),
                effort: None,
            },
            other => {
                let s = format!("model-{other}");
                ModelInfo {
                    base_model: s.clone(),
                    full_variant: s,
                    effort: None,
                }
            }
        }
    }
}

/// 从 `full_variant`（如 `gemini-4-neon-xhigh` 或 `gemini-helium-low`）提取努力度徽章。
pub fn extract_effort(base_model: &str, full_variant: &str) -> Option<String> {
    if !base_model.is_empty() && full_variant.len() > base_model.len() + 1 {
        if let Some(rest) = full_variant.strip_prefix(base_model) {
            if let Some(suffix) = rest.strip_prefix('-') {
                let normalized = suffix.trim().to_ascii_lowercase();
                if !normalized.is_empty() {
                    return Some(normalized);
                }
            }
        }
    }
    let lower = full_variant.to_ascii_lowercase();
    for known in ["xhigh", "high", "medium", "low", "minimal", "max"] {
        if let Some(prefix) = lower.strip_suffix(known) {
            if prefix.ends_with('-') && prefix.len() > 1 {
                return Some(known.to_string());
            }
        }
    }
    None
}

fn strip_effort_suffix(full_variant: &str) -> &str {
    let lower = full_variant.to_ascii_lowercase();
    for known in ["xhigh", "high", "medium", "low", "minimal", "max"] {
        let suffix = format!("-{known}");
        if lower.ends_with(&suffix) && full_variant.len() > suffix.len() {
            return &full_variant[..full_variant.len() - suffix.len()];
        }
    }
    full_variant
}

/// 确定性 64 位 FNV-1a 哈希，用于对 `f9.f7` `response_id` 做跨 Fork 会话去重。
pub fn fnv1a_64(s: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in s.as_bytes() {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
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

    fn push_varint_field(field: u32, v: u64, out: &mut Vec<u8>) {
        encode_varint(((field as u64) << 3) | 0, out);
        encode_varint(v, out);
    }

    fn push_bytes_field(field: u32, bytes: &[u8], out: &mut Vec<u8>) {
        encode_varint(((field as u64) << 3) | 2, out);
        encode_varint(bytes.len() as u64, out);
        out.extend_from_slice(bytes);
    }

    fn push_fixed32_field(field: u32, v: u32, out: &mut Vec<u8>) {
        encode_varint(((field as u64) << 3) | 5, out);
        out.extend_from_slice(&v.to_le_bytes());
    }

    fn push_fixed64_field(field: u32, v: u64, out: &mut Vec<u8>) {
        encode_varint(((field as u64) << 3) | 1, out);
        out.extend_from_slice(&v.to_le_bytes());
    }

    fn make_timestamp(secs: u64, nanos: u64) -> Vec<u8> {
        let mut b = Vec::new();
        push_varint_field(1, secs, &mut b);
        push_varint_field(2, nanos, &mut b);
        b
    }

    #[test]
    fn wire_iter_handles_all_types_and_never_panics_on_corrupt_input() {
        let mut buf = Vec::new();
        push_varint_field(1, 1532, &mut buf);
        push_fixed64_field(2, 0x0102_0304_0506_0708, &mut buf);
        push_bytes_field(3, b"hello", &mut buf);
        push_fixed32_field(4, 0xDEADBEEF, &mut buf);

        let items: Vec<_> = WireIter::new(&buf).collect();
        assert_eq!(
            items,
            vec![
                (1, WireValue::Varint(1532)),
                (2, WireValue::Fixed64(0x0102_0304_0506_0708)),
                (3, WireValue::Bytes(b"hello")),
                (4, WireValue::Fixed32(0xDEADBEEF)),
            ]
        );

        let malformed: &[&[u8]] = &[
            &[0x08, 0x80, 0x80],
            &[0x12, 0xFF, 0xFF, 0xFF, 0xFF, 0x0F, 0x01],
            &[0x0B, 0x01, 0x02],
            &[0x00, 0x01],
            &[0x09, 0x01, 0x02],
            &[0x0D, 0x01],
        ];
        for bad in malformed {
            let _ = WireIter::new(bad).count();
        }
    }

    #[test]
    fn parse_trajectory_metadata_blob_extracts_swarm_hierarchy() {
        let mut f4 = Vec::new();
        push_bytes_field(1, b"agent-speed-core-author", &mut f4);
        let mut f8 = Vec::new();
        push_bytes_field(1, b"worker", &mut f8);

        let mut blob = Vec::new();
        push_bytes_field(3, b"child-uuid-1", &mut blob);
        push_bytes_field(4, &f4, &mut blob);
        push_bytes_field(5, b"parent-uuid-0", &mut blob);
        push_bytes_field(6, b"root-uuid-0", &mut blob);
        push_bytes_field(8, &f8, &mut blob);
        push_bytes_field(18, b"outside-of-project", &mut blob);

        let parsed = parse_trajectory_metadata_blob(&blob);
        assert_eq!(parsed.uuid.as_deref(), Some("child-uuid-1"));
        assert_eq!(parsed.agent_name.as_deref(), Some("agent-speed-core-author"));
        assert_eq!(parsed.parent_conversation_id.as_deref(), Some("parent-uuid-0"));
        assert_eq!(parsed.root_conversation_id.as_deref(), Some("root-uuid-0"));
        assert_eq!(parsed.swarm_role.as_deref(), Some("worker"));
        assert_eq!(parsed.project_id.as_deref(), Some("outside-of-project"));
    }

    #[test]
    fn parse_planner_step_metadata_extracts_tokens_and_timings() {
        let mut f9 = Vec::new();
        push_varint_field(1, 1532, &mut f9);
        push_varint_field(2, 24_507, &mut f9);
        push_varint_field(3, 833, &mut f9);
        push_varint_field(5, 76_738, &mut f9);
        push_varint_field(6, 24, &mut f9);
        push_bytes_field(7, b"resp-abc-1234567890", &mut f9);
        push_varint_field(9, 332, &mut f9);
        push_varint_field(10, 501, &mut f9);

        let mut meta = Vec::new();
        push_bytes_field(1, &make_timestamp(1_798_420_880, 100_000_000), &mut meta);
        push_bytes_field(6, &make_timestamp(1_798_420_882, 600_000_000), &mut meta);
        push_bytes_field(7, &make_timestamp(1_798_420_886, 600_000_000), &mut meta);
        push_bytes_field(8, &make_timestamp(1_798_420_886, 700_000_000), &mut meta);
        push_bytes_field(9, &f9, &mut meta);
        push_varint_field(11, 1532, &mut meta);
        push_bytes_field(35, b"req-999", &mut meta);

        let p = parse_planner_step_metadata(&meta);
        assert_eq!(p.t1_created_ms, Some(1_798_420_880_100));
        assert_eq!(p.t6_stream_start_ms, Some(1_798_420_882_600));
        assert_eq!(p.t7_completed_ms, Some(1_798_420_886_600));
        assert_eq!(p.measured_ms(), 6_500);
        assert_eq!(p.ttft_ms(), Some(2_500));
        assert_eq!(p.decode_ms(), Some(4_000));
        assert_eq!(p.effective_model_enum(), 1532);
        assert_eq!(p.usage.uncached_input, 24_507);
        assert_eq!(p.usage.cache_read, 76_738);
        assert_eq!(p.usage.output, 833);
        assert_eq!(p.usage.thinking_output, 332);
        assert_eq!(p.usage.answer_output, 501);
        assert_eq!(p.usage.response_id, "resp-abc-1234567890");
        assert_eq!(p.request_id.as_deref(), Some("req-999"));
    }

    #[test]
    fn parse_tool_step_metadata_extracts_tool_and_duration() {
        let mut f4 = Vec::new();
        push_bytes_field(1, b"call-1", &mut f4);
        push_bytes_field(2, b"run_command", &mut f4);

        let mut meta = Vec::new();
        push_bytes_field(1, &make_timestamp(1_798_420_887, 0), &mut meta);
        push_bytes_field(4, &f4, &mut meta);
        push_bytes_field(6, &make_timestamp(1_798_420_890, 100_000_000), &mut meta);
        push_bytes_field(8, &make_timestamp(1_798_420_890, 650_000_000), &mut meta);

        let t = parse_tool_step_metadata(&meta);
        assert_eq!(t.call_id, "call-1");
        assert_eq!(t.tool_name, "run_command");
        assert_eq!(t.duration_ms(), Some(550));
    }

    #[test]
    fn model_catalog_parses_gen_metadata_and_effort_badges() {
        let mut f1 = Vec::new();
        push_varint_field(3, 1559, &mut f1);
        push_bytes_field(19, b"gemini-4-helium", &mut f1);

        let mut f3 = Vec::new();
        push_varint_field(1, 1559, &mut f3);
        push_bytes_field(28, b"gemini-helium-xhigh", &mut f3);

        let mut row = Vec::new();
        push_bytes_field(1, &f1, &mut row);
        push_bytes_field(3, &f3, &mut row);

        let mut catalog = ModelCatalog::new();
        catalog.ingest_gen_metadata(&row);

        let info = catalog.resolve(1559);
        assert_eq!(info.base_model, "gemini-4-helium");
        assert_eq!(info.full_variant, "gemini-helium-xhigh");
        assert_eq!(info.effort.as_deref(), Some("xhigh"));

        let mut custom_f1 = Vec::new();
        push_varint_field(3, 1999, &mut custom_f1);
        push_bytes_field(19, b"claude-sonnet-5-5", &mut custom_f1);
        let mut custom_f3 = Vec::new();
        push_varint_field(1, 1999, &mut custom_f3);
        push_bytes_field(28, b"claude-sonnet-5-5-medium", &mut custom_f3);
        let mut row2 = Vec::new();
        push_bytes_field(1, &custom_f1, &mut row2);
        push_bytes_field(3, &custom_f3, &mut row2);

        catalog.ingest_gen_metadata(&row2);
        let c = catalog.resolve(1999);
        assert_eq!(c.base_model, "claude-sonnet-5-5");
        assert_eq!(c.full_variant, "claude-sonnet-5-5-medium");
        assert_eq!(c.effort.as_deref(), Some("medium"));
    }

    #[test]
    fn fnv1a_64_is_deterministic_and_distinct() {
        assert_eq!(fnv1a_64("resp-1"), fnv1a_64("resp-1"));
        assert_ne!(fnv1a_64("resp-1"), fnv1a_64("resp-2"));
    }

    #[test]
    fn parse_executor_metadata_and_step_times_match_upstream() {
        let mut comp = Vec::new();
        push_varint_field(19, 3, &mut comp); // high
        let mut planner = Vec::new();
        push_bytes_field(28, b"gemini-4-neon-high", &mut planner);
        push_bytes_field(56, &comp, &mut planner);
        let mut cascade = Vec::new();
        push_bytes_field(1, &planner, &mut cascade);
        let mut exec = Vec::new();
        push_varint_field(1, 2, &mut exec); // termination_reason = 2
        push_varint_field(3, 47, &mut exec); // last_step_idx = 47
        push_bytes_field(10, &cascade, &mut exec);

        let parsed = parse_executor_metadata(&exec);
        assert_eq!(parsed.termination_reason, 2);
        assert_eq!(parsed.last_step_idx, 47);
        assert_eq!(parsed.model.as_deref(), Some("gemini-4-neon-high"));
        assert_eq!(parsed.thinking_level.as_deref(), Some("high"));

        let mut step_meta = Vec::new();
        push_bytes_field(1, &make_timestamp(1_798_420_000, 0), &mut step_meta);
        push_bytes_field(8, &make_timestamp(1_798_420_005, 500_000_000), &mut step_meta);
        push_bytes_field(22, &make_timestamp(1_798_420_004, 0), &mut step_meta);
        let times = parse_step_times(&step_meta);
        assert_eq!(times.t1_created_ms, Some(1_798_420_000_000));
        assert_eq!(times.t8_completed_ms, Some(1_798_420_005_500));
        assert_eq!(times.t22_last_chunk_ms, Some(1_798_420_004_000));
        assert_eq!(times.latest_time(), Some(1_798_420_005_500));
    }
}
