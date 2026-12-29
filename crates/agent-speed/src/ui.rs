//! 高质感 Win11 Fluent/Acrylic 面板渲染与任务栏胶囊状态映射（`libo0118.agent-speed`）。
//!
//! - 纯逻辑/格式化/Agent 树展平/状态模型跨平台编译，支持 Linux 宿主单元测试；
//! - Direct2D + DirectWrite 渲染与 `CapsuleState` 构建仅在 Windows 启用。

#[cfg(windows)]
use std::time::{Duration, Instant};

use agent_speed::metrics::{
    format_compact_tokens, format_speed, CapsuleSummary, DashboardSnapshot,
};
#[cfg(windows)]
use agent_speed::quota::{format_quota_age, format_reset_countdown};
use agent_speed::quota::QuotaSnapshot;
use agent_speed::source::{HostConnectionState, LiveAgentNode, SpeedTier};

/// 弹出面板逻辑宽度（DIP）。
#[cfg(windows)]
pub const PANEL_WIDTH: f32 = 388.0;
/// 性能详情悬浮侧卡逻辑宽度（DIP）。
#[cfg(windows)]
pub const HOVER_CARD_WIDTH: f32 = 356.0;
/// 面板初始估算高度（DIP，首次绘制后自动贴合内容高度并夹紧至屏幕 82%）。
#[cfg(windows)]
pub const PANEL_INITIAL_HEIGHT: f32 = 540.0;
/// 默认展开的 Agent 行数上限（超出显示可点击折叠行 `+N 个 agent`）。
#[cfg(windows)]
pub const DEFAULT_VISIBLE_AGENTS: usize = 6;
/// 展开状态下的最大渲染行数（防止极端历史场景撑爆滚动画布）。
#[cfg(windows)]
pub const MAX_EXPANDED_AGENTS: usize = 36;

// ---- 面板交互动作 ID ----
#[cfg(windows)]
pub const ACTION_WINDOW_60: u32 = 101;
#[cfg(windows)]
pub const ACTION_WINDOW_120: u32 = 102;
#[cfg(windows)]
pub const ACTION_WINDOW_300: u32 = 103;
#[cfg(windows)]
pub const ACTION_TOGGLE_AGENTS: u32 = 110;
#[cfg(windows)]
pub const ACTION_COPY_SUMMARY: u32 = 120;
#[cfg(windows)]
pub const ACTION_REFRESH: u32 = 121;
/// Agent 行悬停命中 ID 起始基址（`ACTION_AGENT_ROW_BASE + row_idx`）。
#[cfg(windows)]
pub const ACTION_AGENT_ROW_BASE: u32 = 1000;

/// 弹出面板交互瞬态状态（仅 UI 线程持有）。
#[derive(Debug)]
pub struct PanelUiState {
    #[cfg(windows)]
    pub agents_expanded: bool,
    #[cfg(windows)]
    pub copied_until: Option<Instant>,
    #[cfg(windows)]
    pub refreshing_until: Option<Instant>,
    /// 当前帧可见的 Agent 行 ID 顺序（供 `ACTION_AGENT_ROW_BASE + idx` 反查悬停对象）
    #[cfg(windows)]
    pub visible_agent_ids: Vec<String>,
    /// 当前鼠标悬停中的 Agent 会话 ID（供非抢焦点性能详情悬浮侧卡渲染）
    #[cfg(windows)]
    pub hovered_agent_id: Option<String>,
    /// 30 FPS 指数阻尼插值后的平滑速率（驱动 Hero 大数字与 36 格刻度连续滑动）
    pub display_tps: f64,
    pub has_display_tps: bool,
    /// 当前展示的车辆档位（含 300ms 临界防抖 + 350ms 交叉淡入淡出）
    pub active_vehicle_id: String,
    pub active_vehicle_label: String,
    pub active_vehicle_color: u32,
    pub active_vehicle_index: u8,
    pub active_is_redline: bool,
    pub prev_vehicle_id: Option<String>,
    pub prev_vehicle_color: u32,
    pub transition_t: f32,
    pub pending_vehicle_id: Option<String>,
    pub pending_vehicle_elapsed: f32,
    /// 动态矢量车标与路面/风线相位（弧度，随速率加快）
    pub anim_phase: f32,
    /// 行进累计距离（SVG 100×100 画布单位，驱动官方 MIT 车标车轮旋转、双骨 IK 蹬踏/迈步与景深流动）
    pub anim_distance: f32,
    /// `idle` ↔ `walk` 站立过渡因子（1:1 `HeroStage.cs`：`1.0`=站立、`0.0`=迈步，`exp(-dt/0.18)` 平滑插值）
    pub stand: f32,
    /// `bicycle` / `ebike` 加速摇车起立高度因子（`0.0..=0.35`）
    pub pedal_lift: f32,
    /// 平滑呼吸脉动时间（秒，用于 LED 前沿、尾焰脉动与粉色生成点呼吸光晕）
    pub anim_time: f32,
    /// 外圈旋转彗星累计相位角（度，`0..360`，按帧增量积分，速率波动时绝不跳变或倒转）
    pub comet_deg: f32,
    /// 上一次动画帧时间戳（隐藏后置 `None`，避免再次打开时相位跳变）
    #[cfg(windows)]
    pub last_anim_tick: Option<Instant>,
}

impl Default for PanelUiState {
    fn default() -> Self {
        Self {
            #[cfg(windows)]
            agents_expanded: false,
            #[cfg(windows)]
            copied_until: None,
            #[cfg(windows)]
            refreshing_until: None,
            #[cfg(windows)]
            visible_agent_ids: Vec::new(),
            #[cfg(windows)]
            hovered_agent_id: None,
            display_tps: 0.0,
            has_display_tps: false,
            active_vehicle_id: "idle".to_string(),
            active_vehicle_label: "静止".to_string(),
            active_vehicle_color: 0x6B7280,
            active_vehicle_index: 0,
            active_is_redline: false,
            prev_vehicle_id: None,
            prev_vehicle_color: 0x6B7280,
            transition_t: 1.0,
            pending_vehicle_id: None,
            pending_vehicle_elapsed: 0.0,
            anim_phase: 0.0,
            anim_distance: 0.0,
            stand: 1.0,
            pedal_lift: 0.0,
            anim_time: 0.0,
            comet_deg: 135.0,
            #[cfg(windows)]
            last_anim_tick: None,
        }
    }
}

impl PanelUiState {
    #[cfg(windows)]
    pub fn mark_copied(&mut self) {
        self.copied_until = Some(Instant::now() + Duration::from_millis(1500));
    }

    #[cfg(windows)]
    pub fn is_copied_feedback_active(&self) -> bool {
        self.copied_until
            .is_some_and(|deadline| Instant::now() < deadline)
    }

    #[cfg(windows)]
    pub fn mark_refreshing(&mut self) {
        self.refreshing_until = Some(Instant::now() + Duration::from_millis(900));
    }

    #[cfg(windows)]
    pub fn is_refreshing(&self) -> bool {
        self.refreshing_until
            .is_some_and(|deadline| Instant::now() < deadline)
    }

    /// 首次打开或面板尚未初始化插值态时，直接同步到目标速率（避免从 0 爬升闪烁）。
    pub fn ensure_display_initialized(&mut self, target_speed: f64, redline: f64) {
        if !self.has_display_tps {
            let spd = if target_speed.is_finite() && target_speed > 0.0 {
                target_speed
            } else {
                0.0
            };
            self.display_tps = spd;
            self.has_display_tps = true;
            let tier = SpeedTier::from_speed(spd, redline);
            self.active_vehicle_id = tier.id;
            self.active_vehicle_label = tier.label_zh;
            self.active_vehicle_color = tier.color_rgb;
            self.active_vehicle_index = tier.index;
            self.active_is_redline = tier.is_redline;
            self.prev_vehicle_id = None;
            self.transition_t = 1.0;
            self.pending_vehicle_id = None;
            self.pending_vehicle_elapsed = 0.0;
            self.stand = if tier.index == 0 { 1.0 } else { 0.0 };
            self.pedal_lift = 0.0;
        }
    }

    /// 是否仍有未收敛的阻尼插值、换档防抖、`walk↔idle` 站立过渡或 350ms 交叉淡入淡出。
    pub fn is_settling(&self, target_speed: f64) -> bool {
        let tgt = if target_speed.is_finite() && target_speed > 0.0 {
            target_speed
        } else {
            0.0
        };
        let speed_diff = self.has_display_tps && (self.display_tps - tgt).abs() > 0.25;
        let fading = self.prev_vehicle_id.is_some() && self.transition_t < 1.0;
        let debouncing = self.pending_vehicle_id.is_some();
        let target_stand = if self.active_vehicle_index == 0 {
            1.0_f32
        } else {
            0.0_f32
        };
        let standing = (target_stand - self.stand).abs() > 0.01;
        speed_diff || fading || debouncing || standing
    }

    /// 推进一帧 60 FPS 指数阻尼插值、300ms 换档防抖、350ms 交叉淡入淡出、`HeroStage` 步进与骨骼过渡。
    pub fn advance_animation(&mut self, dt_secs: f32, target_speed: f64, redline: f64) {
        let dt = dt_secs.clamp(0.0, 0.12);
        if dt <= 0.0 {
            return;
        }
        let red = if redline.is_finite() && redline > 50.0 {
            redline
        } else {
            2000.0
        };
        let tgt = if target_speed.is_finite() && target_speed > 0.0 {
            target_speed
        } else {
            0.0
        };

        // 1. 敏捷指数阻尼插值（系数 1 - exp(-dt * 14.0)，紧跟 500ms/100ms 高频快照不拖泥带水）
        if !self.has_display_tps {
            self.ensure_display_initialized(tgt, red);
        } else {
            let alpha = 1.0 - (-(dt as f64) * 14.0).exp();
            self.display_tps += (tgt - self.display_tps) * alpha;
            if (tgt - self.display_tps).abs() <= 0.25 {
                self.display_tps = tgt;
            }
        }

        // 2. 轻度档位防抖（~300ms）+ 350ms Cross-Fade
        let cur_tier = SpeedTier::from_speed(self.display_tps, red);
        if cur_tier.id != self.active_vehicle_id {
            let instant_edge = self.active_vehicle_id == "idle" || cur_tier.id == "idle";
            if self.pending_vehicle_id.as_deref() == Some(cur_tier.id.as_str()) {
                self.pending_vehicle_elapsed += dt;
            } else {
                self.pending_vehicle_id = Some(cur_tier.id.clone());
                self.pending_vehicle_elapsed = dt;
            }
            if instant_edge || self.pending_vehicle_elapsed >= 0.30 {
                self.prev_vehicle_id = Some(self.active_vehicle_id.clone());
                self.prev_vehicle_color = self.active_vehicle_color;
                self.active_vehicle_id = cur_tier.id;
                self.active_vehicle_label = cur_tier.label_zh;
                self.active_vehicle_color = cur_tier.color_rgb;
                self.active_vehicle_index = cur_tier.index;
                self.active_is_redline = cur_tier.is_redline;
                self.transition_t = 0.0;
                self.pending_vehicle_id = None;
                self.pending_vehicle_elapsed = 0.0;
            }
        } else {
            self.pending_vehicle_id = None;
            self.pending_vehicle_elapsed = 0.0;
            self.active_vehicle_color = cur_tier.color_rgb;
            self.active_vehicle_label = cur_tier.label_zh;
            self.active_vehicle_index = cur_tier.index;
            self.active_is_redline = cur_tier.is_redline;
        }

        if self.transition_t < 1.0 {
            self.transition_t = (self.transition_t + dt / 0.35).min(1.0);
            if self.transition_t >= 1.0 {
                self.prev_vehicle_id = None;
            }
        }

        // 3. `HeroStage.cs` 站立过渡 (`exp(-dt/0.18)`)、摇车起立高度与精确画布步进速度 (`VehicleSpec::ground_speed`)
        let target_stand = if self.active_vehicle_index == 0 {
            1.0_f32
        } else {
            0.0_f32
        };
        let stand_alpha = 1.0 - (-dt / 0.18).exp();
        self.stand += (target_stand - self.stand) * stand_alpha;
        if (target_stand - self.stand).abs() <= 0.005 {
            self.stand = target_stand;
        }

        let target_lift = if matches!(self.active_vehicle_id.as_str(), "bicycle" | "ebike")
            && tgt > self.display_tps + 10.0
        {
            (((tgt - self.display_tps) / 80.0) as f32).clamp(0.0, 0.35)
        } else {
            0.0
        };
        let lift_alpha = 1.0 - (-dt / 0.22).exp();
        self.pedal_lift += (target_lift - self.pedal_lift) * lift_alpha;

        let spd = self.display_tps;
        let ratio = (spd / red).clamp(0.0, 1.5) as f32;
        let band = dial_arc_ratio(spd, red);
        let omega = if spd <= 0.5 {
            2.2_f32
        } else {
            3.4 + ratio.powf(0.75) * 18.5
        };
        #[cfg(windows)]
        let dist_speed = if spd <= 0.5 {
            0.0_f32
        } else {
            win_render::vehicle_ground_speed(&self.active_vehicle_id, band)
        };
        #[cfg(not(windows))]
        let dist_speed = if spd <= 0.5 {
            0.0_f32
        } else {
            32.0 + band * 260.0
        };
        let wrap = std::f32::consts::TAU * 64.0;
        self.anim_phase = (self.anim_phase + dt * omega) % wrap;
        self.anim_distance = (self.anim_distance + dt * dist_speed) % 100_000.0;
        self.anim_time = (self.anim_time + dt) % wrap;
        if band > 0.02 {
            let deg_per_sec = 72.0 + 180.0 * band;
            self.comet_deg = (self.comet_deg + dt * deg_per_sec).rem_euclid(360.0);
        }
    }

    /// 使用墙钟推进一帧动画并记录时间戳。
    #[cfg(windows)]
    pub fn tick_now(&mut self, target_speed: f64, redline: f64) {
        let now = Instant::now();
        let dt = self
            .last_anim_tick
            .map(|prev| now.saturating_duration_since(prev).as_secs_f32())
            .unwrap_or(1.0 / 60.0)
            .clamp(0.002, 0.10);
        self.last_anim_tick = Some(now);
        self.advance_animation(dt, target_speed, redline);
    }

    /// 面板关闭或彻底静置时重置帧计时与插值态，确保下次打开直接贴合当前速率。
    #[cfg(windows)]
    pub fn reset_anim_clock(&mut self) {
        self.last_anim_tick = None;
        self.has_display_tps = false;
        self.prev_vehicle_id = None;
        self.transition_t = 1.0;
        self.pending_vehicle_id = None;
        self.pending_vehicle_elapsed = 0.0;
    }
}

/// 精确非线性表盘映射 `(display_tps / redline).clamp(0.0, 1.0).powf(0.45)`
///（`99 -> 9格`, `152 -> 11格`, `321 -> 16格`, `571 -> 21格`, `2000 -> 36格满格`）。
pub fn dial_arc_ratio(display_tps: f64, redline: f64) -> f32 {
    let red = if redline.is_finite() && redline > 50.0 {
        redline
    } else {
        2000.0
    };
    let spd = if display_tps.is_finite() && display_tps > 0.0 {
        display_tps
    } else {
        0.0
    };
    ((spd / red).clamp(0.0, 1.0) as f32).powf(0.45)
}

/// 严格零后台耗电判定：仅在存在活跃输出速率或正在生成时启用 30 FPS 动态矢量动画。
pub fn should_animate(snap: &DashboardSnapshot) -> bool {
    let speed = snap.estimated_live_tok_s.max(snap.live_tok_s);
    (speed.is_finite() && speed > 0.5) || snap.generating_count > 0
}

/// 跨平台胶囊摘要描述（用于单元测试与变更去重）。
#[derive(Debug, Clone, PartialEq)]
pub struct CapsuleView {
    pub text: String,
    pub sub_text: String,
    pub ring_ratio: f32,
    pub ring_rgb: u32,
    pub accent_rgb: u32,
    pub dot_rgb: Option<u32>,
    pub highlight_bg_rgb: Option<u32>,
}

/// 根据速率、红线与档位构造跨平台胶囊视图（`DashboardSnapshot` 与极速 `CapsuleSummary` 共用）。
fn compute_capsule_view_inner(
    speed: f64,
    redline_output: f64,
    tier: &SpeedTier,
) -> CapsuleView {
    let is_active = speed > 0.05;
    let ratio = if is_active {
        dial_arc_ratio(speed, redline_output).max(0.02)
    } else {
        0.0
    };
    let ring_rgb = if is_active { tier.color_rgb } else { 0x6B7280 };
    let highlight_bg_rgb = if tier.is_redline {
        Some(0xEF4444)
    } else {
        None
    };

    CapsuleView {
        text: format_speed_number(speed),
        sub_text: "tok/s".to_string(),
        ring_ratio: ratio,
        ring_rgb,
        accent_rgb: ring_rgb,
        // 对齐上游任务栏胶囊：移除旧左侧粉点，由 `mini_ring` 135°/270° 开口速度弧直接表达活跃/静息态
        dot_rgb: None,
        highlight_bg_rgb,
    }
}

/// 根据闭窗极速 [`CapsuleSummary`] 构造任务栏胶囊视觉状态（零构树开销）。
pub fn compute_capsule_view_from_summary(summary: &CapsuleSummary) -> CapsuleView {
    let speed = summary.estimated_live_tok_s.max(summary.live_tok_s);
    compute_capsule_view_inner(speed, summary.redline_output, &summary.tier)
}

/// 根据完整仪表盘快照构造任务栏胶囊视觉状态（1:1 对齐上游 `GaugeGlyphPainter` 135°/270° 开口速度弧）。
#[cfg(test)]
pub fn compute_capsule_view(snap: &DashboardSnapshot) -> CapsuleView {
    let speed = snap.estimated_live_tok_s.max(snap.live_tok_s);
    compute_capsule_view_inner(speed, snap.redline_output, &snap.tier)
}

/// 紧凑格式化速度数值（不含单位）：`0`、`8.5`、`321`、`1.46k`。
pub fn format_speed_number(tok_s: f64) -> String {
    if !tok_s.is_finite() || tok_s <= 0.05 {
        "0".to_string()
    } else if tok_s >= 1000.0 {
        format!("{:.2}k", tok_s / 1000.0)
    } else if tok_s >= 10.0 {
        format!("{:.0}", tok_s)
    } else {
        format!("{:.1}", tok_s)
    }
}

/// 千分位整数格式化（如 `1668` -> `"1,668"`）。
pub fn format_commas(n: u64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let len = bytes.len();
    if len <= 3 {
        return s;
    }
    let mut out = String::with_capacity(len + len / 3);
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (len - i) % 3 == 0 {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

/// 格式化 API 等值费用标签（支持未定价请求前缀 `≥`）。
pub fn format_cost_label(cost_usd: f64, unpriced_requests: u64) -> String {
    if cost_usd <= 0.0001 && unpriced_requests > 0 {
        "未定价".to_string()
    } else if unpriced_requests > 0 {
        format!("≥US${:.2}", cost_usd)
    } else {
        format!("US${:.2}", cost_usd)
    }
}

/// 格式化主机行的中间摘要（如 `172k · US$13.40` 或关闭费用时的 `172k · 42次`）。
pub fn format_host_mid(
    today_output_tokens: u64,
    today_requests: u64,
    today_cost_usd: f64,
    unpriced_requests: u64,
    show_cost: bool,
) -> String {
    let tok = format_compact_tokens(today_output_tokens);
    if show_cost {
        format!(
            "{tok} · {}",
            format_cost_label(today_cost_usd, unpriced_requests)
        )
    } else {
        format!("{tok} · {}次", format_commas(today_requests))
    }
}

/// 展平后的 Agent 树显示行。
#[derive(Debug, Clone)]
pub struct FlatAgentRow<'a> {
    pub depth: usize,
    pub is_last_sibling: bool,
    pub node: &'a LiveAgentNode,
}

/// 将嵌套父→子 Swarm 树按先序遍历展平，保留层级与树线信息。
pub fn flatten_agent_tree(roots: &[LiveAgentNode]) -> Vec<FlatAgentRow<'_>> {
    fn visit<'a>(nodes: &'a [LiveAgentNode], depth: usize, out: &mut Vec<FlatAgentRow<'a>>) {
        let len = nodes.len();
        for (idx, node) in nodes.iter().enumerate() {
            out.push(FlatAgentRow {
                depth,
                is_last_sibling: idx + 1 == len,
                node,
            });
            if !node.children.is_empty() && depth < 4 {
                visit(&node.children, depth + 1, out);
            }
        }
    }
    let mut rows = Vec::new();
    visit(roots, 0, &mut rows);
    rows
}

/// 从 `DashboardSnapshot` 拆出实线曲线点、虚线在途尾段点及合适的 Y 轴上界。
#[cfg(test)]
pub fn extract_sparkline_series(snap: &DashboardSnapshot) -> (Vec<f32>, Vec<f32>, f32, bool) {
    let mut solid = Vec::with_capacity(snap.chart_points.len());
    let mut tail = Vec::new();
    let mut in_tail = false;
    let mut max_val = 0.0_f32;

    for pt in &snap.chart_points {
        if pt.is_estimated_tail {
            in_tail = true;
            let v = pt.estimated_tok_s.max(0.0) as f32;
            max_val = max_val.max(v);
            tail.push(v);
        } else if !in_tail {
            let v = pt.solid_tok_s.max(0.0) as f32;
            max_val = max_val.max(v);
            solid.push(v);
        } else {
            let v = pt.estimated_tok_s.max(pt.solid_tok_s).max(0.0) as f32;
            max_val = max_val.max(v);
            tail.push(v);
        }
    }

    // 确保虚线尾段有前置锚点，避免只剩孤立尾段无法连线
    if solid.is_empty() && !tail.is_empty() {
        solid.push(tail[0]);
    }

    let redline = (snap.redline_output.max(50.0)) as f32;
    let peak = snap.today.day_peak_tok_s.max(0.0) as f32;
    let data_ceiling = max_val.max(peak);
    // 平时以 redline 为标尺（左上标红线），超红线自动抬升；低速微流时适当缩放避免曲线贴底
    let y_max = if data_ceiling <= 0.1 {
        redline
    } else if data_ceiling > redline {
        data_ceiling * 1.05
    } else if data_ceiling >= redline * 0.15 {
        redline
    } else {
        (data_ceiling * 1.35).max(80.0).min(redline)
    };
    let has_estimate = !tail.is_empty() || snap.generating_count > 0;
    (solid, tail, y_max, has_estimate)
}

/// 1:1 对齐上游 `LiveChart.cs`：输出逐秒实测曲线 `measured`、叠加在途估算的 `total_with_est`、首个估算起点 `estimated_from` 与纵轴量程。
pub fn extract_live_sparkline_series(
    snap: &DashboardSnapshot,
) -> (Vec<f32>, Vec<f32>, Option<usize>, f32, bool) {
    let mut measured = Vec::with_capacity(snap.chart_points.len().max(2));
    let mut total_with_est = Vec::with_capacity(snap.chart_points.len().max(2));
    let mut estimated_from: Option<usize> = None;
    let mut max_val = 0.0_f32;

    for (i, pt) in snap.chart_points.iter().enumerate() {
        let m = if pt.solid_tok_s.is_finite() && pt.solid_tok_s > 0.0 {
            pt.solid_tok_s as f32
        } else {
            0.0
        };
        let t = if pt.estimated_tok_s.is_finite() && pt.estimated_tok_s > 0.0 {
            (pt.estimated_tok_s as f32).max(m)
        } else {
            m
        };
        if (pt.is_estimated_tail || t - m > 0.05) && estimated_from.is_none() {
            estimated_from = Some(i);
        }
        max_val = max_val.max(t);
        measured.push(m);
        total_with_est.push(t);
    }

    if measured.len() == 1 {
        measured.push(measured[0]);
        total_with_est.push(total_with_est[0]);
    }

    let peak = snap.today.day_peak_tok_s.max(0.0) as f32;
    let data_ceiling = max_val.max(peak);
    let redline = snap.redline_output.max(50.0) as f32;
    let y_max = if data_ceiling <= 0.1 {
        redline
    } else {
        (data_ceiling * 1.08).max(1.0)
    };
    let has_estimate = estimated_from.is_some() || snap.generating_count > 0;
    (measured, total_with_est, estimated_from, y_max, has_estimate)
}

/// 对齐上游 `EffortAndSpeed.cs`：将努力度映射为 5 格递增信号柱亮起格数（`0..=5`）。
pub fn effort_signal_level(effort: &str) -> Option<usize> {
    match effort.trim().to_ascii_lowercase().as_str() {
        "off" => Some(0),
        "minimal" | "low" => Some(1),
        "medium" | "med" => Some(2),
        "high" => Some(3),
        "xhigh" => Some(4),
        "max" | "ultra" | "ultracode" => Some(5),
        _ => None,
    }
}

/// 将努力度标识映射为徽章色值 `(bg_hex, fg_hex)`（模型未知时兜底）。
pub fn effort_badge_colors(effort: &str, dark: bool) -> (u32, u32) {
    match effort.to_ascii_lowercase().as_str() {
        "xhigh" | "max" => {
            if dark {
                (0xA855F7, 0xE9D5FF)
            } else {
                (0x9333EA, 0x7E22CE)
            }
        }
        "high" => {
            if dark {
                (0x389BFF, 0xBFDBFE)
            } else {
                (0x0078D4, 0x005A9E)
            }
        }
        "medium" | "med" => {
            if dark {
                (0x22D3EE, 0xCFFAFE)
            } else {
                (0x0891B2, 0x0E7490)
            }
        }
        "low" => {
            if dark {
                (0x94A3B8, 0xCBD5E1)
            } else {
                (0x64748B, 0x475569)
            }
        }
        _ => {
            if dark {
                (0x64748B, 0xE2E8F0)
            } else {
                (0x64748B, 0x334155)
            }
        }
    }
}

/// 将完整模型名压缩为短模型名与所属色系 `(short_name, bg_hex, fg_hex)`。
pub fn short_model_badge(model: &str, dark: bool) -> Option<(String, u32, u32)> {
    let trimmed = model.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("unknown") {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("neon") {
        let (bg, fg) = if dark {
            (0x8B5CF6, 0xDDD6FE)
        } else {
            (0x7C3AED, 0x6D28D9)
        };
        return Some(("Neon".to_string(), bg, fg));
    }
    if lower.contains("helium") {
        let (bg, fg) = if dark {
            (0x14B8A6, 0x99F6E4)
        } else {
            (0x0D9488, 0x0F766E)
        };
        return Some(("Helium".to_string(), bg, fg));
    }
    if lower.contains("hydrogen") {
        let (bg, fg) = if dark {
            (0x38BDF8, 0xBAE6FD)
        } else {
            (0x0284C7, 0x0369A1)
        };
        return Some(("Hydrogen".to_string(), bg, fg));
    }
    if lower.contains("opus") {
        let (bg, fg) = if dark {
            (0xF59E0B, 0xFDE68A)
        } else {
            (0xD97706, 0xB45309)
        };
        return Some(("Opus".to_string(), bg, fg));
    }
    if lower.contains("sonnet") {
        let (bg, fg) = if dark {
            (0xF97316, 0xFED7AA)
        } else {
            (0xEA580C, 0xC2410C)
        };
        return Some(("Sonnet".to_string(), bg, fg));
    }
    if lower.contains("flash") {
        let (bg, fg) = if dark {
            (0x60A5FA, 0xDBEAFE)
        } else {
            (0x3B82F6, 0x1D4ED8)
        };
        return Some(("Flash".to_string(), bg, fg));
    }
    if lower.contains("carbon") {
        let (bg, fg) = if dark {
            (0x94A3B8, 0xCBD5E1)
        } else {
            (0x475569, 0x334155)
        };
        return Some(("Carbon".to_string(), bg, fg));
    }

    // 兜底：取最后有意义的短段，剔除末尾努力度后缀并限制最多 8 字符
    let last_seg = trimmed
        .rsplit(|c| c == '/' || c == ':')
        .find(|s| !s.is_empty())
        .unwrap_or(trimmed);
    let mut cleaned = last_seg;
    for suffix in ["-xhigh", "-high", "-medium", "-med", "-low", "-max"] {
        if cleaned.to_ascii_lowercase().ends_with(suffix) && cleaned.len() > suffix.len() {
            cleaned = &cleaned[..cleaned.len() - suffix.len()];
            break;
        }
    }
    let tail = cleaned
        .rsplit('-')
        .find(|s| !s.is_empty() && !s.chars().all(|c| c.is_ascii_digit() || c == '.'))
        .unwrap_or(cleaned);
    let short: String = tail.chars().take(8).collect();
    if short.is_empty() {
        return None;
    }
    let (bg, fg) = if dark {
        (0x64748B, 0xE2E8F0)
    } else {
        (0x64748B, 0x334155)
    };
    Some((short, bg, fg))
}

/// 构造 Agent 树行的紧凑「短模型名 + 努力度」一体徽章 `(label, bg_hex, fg_hex)`。
pub fn format_model_effort_badge(
    model: &str,
    effort: Option<&str>,
    dark: bool,
) -> Option<(String, u32, u32)> {
    let eff = effort.map(str::trim).filter(|e| !e.is_empty());
    match (short_model_badge(model, dark), eff) {
        (Some((m, bg, fg)), Some(e)) => Some((format!("{m}·{e}"), bg, fg)),
        (Some((m, bg, fg)), None) => Some((m, bg, fg)),
        (None, Some(e)) => {
            let (bg, fg) = effort_badge_colors(e, dark);
            Some((e.to_string(), bg, fg))
        }
        (None, None) => None,
    }
}

/// 生成用于面板脏检测的轻量摘要签名（仅比较影响面板可见渲染的字段）。
#[derive(Debug, Clone, PartialEq)]
pub struct PanelRenderDigest {
    pub live_tenths: i64,
    pub est_tenths: i64,
    pub redline_i: i64,
    pub tier_idx: u8,
    pub generating_count: u32,
    pub active_tools: u32,
    pub chart_seconds: usize,
    pub chart_last_sec: i64,
    pub chart_last_est_tenths: i64,
    pub show_sources: bool,
    pub sources_count: usize,
    pub hosts_count: usize,
    pub agents_count: usize,
    pub today_out: u64,
    pub today_in: u64,
    pub today_reqs: u64,
    pub today_peak_tenths: i64,
    pub today_cost_cents: i64,
    pub show_vehicle_tier: bool,
    pub show_cost: bool,
    pub show_quota: bool,
    pub quota_digest: u64,
}

fn compute_quota_digest(quota: Option<&QuotaSnapshot>, now_ms: i64) -> u64 {
    let Some(q) = quota else {
        return 0;
    };
    if q.groups.is_empty() {
        return 0;
    }
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mix = |acc: &mut u64, v: u64| {
        *acc ^= v;
        *acc = acc.wrapping_mul(0x1000_0000_01b3);
    };
    mix(&mut h, q.source.len() as u64);
    mix(&mut h, (now_ms.saturating_sub(q.fetched_at_ms) / 60_000) as u64);
    for g in &q.groups {
        for b in g.id.bytes() {
            mix(&mut h, b as u64);
        }
        for bk in &g.buckets {
            mix(&mut h, (bk.remaining_pct * 10.0).round() as u64);
            let rem_min = bk
                .reset_at_ms
                .map(|t| (t.saturating_sub(now_ms) / 60_000).max(0) as u64)
                .unwrap_or(u64::MAX);
            mix(&mut h, rem_min);
        }
    }
    h
}

impl PanelRenderDigest {
    pub fn from_snapshot(s: &DashboardSnapshot) -> Self {
        let (last_sec, last_est) = s
            .chart_points
            .last()
            .map(|p| (p.epoch_sec, (p.estimated_tok_s * 10.0).round() as i64))
            .unwrap_or((0, 0));
        Self {
            live_tenths: (s.live_tok_s * 10.0).round() as i64,
            est_tenths: (s.estimated_live_tok_s * 10.0).round() as i64,
            redline_i: s.redline_output.round() as i64,
            tier_idx: s.tier.index,
            generating_count: s.generating_count,
            active_tools: s.active_tools,
            chart_seconds: s.chart_seconds,
            chart_last_sec: last_sec,
            chart_last_est_tenths: last_est,
            show_sources: s.show_sources_section,
            sources_count: s.sources.len(),
            hosts_count: s.hosts.len(),
            agents_count: flatten_agent_tree(&s.agent_tree).len(),
            today_out: s.today.output_tokens,
            today_in: s.today.input_tokens,
            today_reqs: s.today.requests,
            today_peak_tenths: (s.today.day_peak_tok_s * 10.0).round() as i64,
            today_cost_cents: (s.today.cost_usd * 100.0).round() as i64,
            show_vehicle_tier: s.show_vehicle_tier,
            show_cost: s.show_cost,
            show_quota: s.show_quota,
            quota_digest: if s.show_quota {
                compute_quota_digest(s.quota.as_ref(), s.now_ms)
            } else {
                0
            },
        }
    }
}

/// 辅助格式化今日峰值标签（如 `1.46k tok/s · 09:21`）。
#[cfg(test)]
pub fn format_peak_banner(day_peak_tok_s: f64, hhmm: Option<&str>) -> String {
    if day_peak_tok_s <= 0.05 {
        return "0 tok/s".to_string();
    }
    let spd = format_speed(day_peak_tok_s);
    match hhmm {
        Some(t) if !t.is_empty() => format!("{spd} · {t}"),
        _ => spd,
    }
}

/// 主机连接状态文本（仅在非在线状态展示紧凑后缀）。
pub fn host_status_badge(state: &HostConnectionState) -> Option<&'static str> {
    match state {
        HostConnectionState::Connected => None,
        HostConnectionState::Reconnecting { .. } => Some("重连中"),
        HostConnectionState::Offline { .. } => Some("离线"),
    }
}

/// 在嵌套 Agent 树中按会话 ID 查找目标节点（供悬停性能详情悬浮卡实时查询）。
pub fn find_agent_by_id<'a>(roots: &'a [LiveAgentNode], target_id: &str) -> Option<&'a LiveAgentNode> {
    for node in roots {
        if node.id == target_id {
            return Some(node);
        }
        if let Some(found) = find_agent_by_id(&node.children, target_id) {
            return Some(found);
        }
    }
    None
}

/// 将无上限性能评分映射到对数标尺 `[0.0, 1.0]`：
/// `250 -> 0.00`、`500 -> 0.25`、`1000 -> 0.50`、`2000 -> 0.75`、`4000+ -> 1.00`。
pub fn log_ruler_pos(score: u32) -> f32 {
    if score == 0 {
        return 0.0;
    }
    let clamped = (score as f32).clamp(250.0, 4000.0);
    ((clamped / 250.0).log2() / 4.0).clamp(0.0, 1.0)
}

/// 格式化同模型偏差徽章文本（如 `比平常 +4%` / `比平常 -12%`）。
pub fn format_vs_usual(pct: i32) -> String {
    if pct >= 0 {
        format!("比平常 +{pct}%")
    } else {
        format!("比平常 {pct}%")
    }
}

/// 按评分档位返回强调色 `0xRRGGBB`（`>=1800` 紫 / `>=1200` 绿 / `>=800` 蓝 / `<800` 琥珀）。
pub fn perf_score_color_hex(score: u32, dark: bool) -> u32 {
    if score >= 1800 {
        if dark { 0xC084FC } else { 0x9333EA }
    } else if score >= 1200 {
        if dark { 0x34D399 } else { 0x16A34A }
    } else if score >= 800 {
        if dark { 0x389BFF } else { 0x0078D4 }
    } else {
        if dark { 0xFBBF24 } else { 0xD97706 }
    }
}

// ============================================================================
// Windows Direct2D + DirectWrite 高质感 Win11 Fluent/Acrylic 渲染实现
// ============================================================================

#[cfg(windows)]
pub mod win_render {
    use super::*;
    use std::sync::OnceLock;

    use agent_speed::metrics::{perf_item_status, PerfItemStatus};
    use agent_speed::source::{AgentPerfDetail, PerfMetricItem};
    use ws_plugin_kit::d2d::{rgb, rgba, with_alpha, Align, Canvas, Color, Rect, Theme};
    use ws_plugin_kit::popup::PopupFrame;
    use ws_plugin_kit::svg::{
        render_vehicle_in_orb_with_rig, SvgDocument, SvgRenderStyle, VehicleAnimState,
        VehicleCatalog,
    };
    use ws_plugin_kit::taskbar::CapsuleState;

    const PAD_X: f32 = 12.0;
    const PAD_TOP: f32 = 12.0;
    const PAD_BOTTOM: f32 = 12.0;
    const CARD_GAP: f32 = 9.0;
    const CARD_RAD: f32 = 12.0;
    const HERO_HEIGHT: f32 = 128.0;
    /// Hero 与「实时」区之间 1px 细分割线的逻辑 Y 坐标（`PAD_TOP + HERO_HEIGHT`）。
    const HERO_DIVIDER_Y: f32 = PAD_TOP + HERO_HEIGHT;

    /// 编译期嵌入的官方 MIT 14 档车标资产（零外部文件、零运行期磁盘 IO）。
    struct VehicleArtBundle {
        catalog: Option<VehicleCatalog>,
        idle_svg: Option<SvgDocument>,
        walk_svg: Option<SvgDocument>,
    }

    fn vehicle_art() -> &'static VehicleArtBundle {
        static BUNDLE: OnceLock<VehicleArtBundle> = OnceLock::new();
        BUNDLE.get_or_init(|| {
            let catalog =
                VehicleCatalog::parse(include_str!("../assets/vehicles/vehicles.json")).ok();
            let idle_svg = SvgDocument::parse(include_str!("../assets/vehicles/idle.svg")).ok();
            let walk_svg = SvgDocument::parse(include_str!("../assets/vehicles/walk.svg")).ok();
            VehicleArtBundle {
                catalog,
                idle_svg,
                walk_svg,
            }
        })
    }

    fn normalize_vehicle_key(id: &str) -> &str {
        match id {
            "walking" => "walk",
            "cycling" => "bicycle",
            "eBike" => "ebike",
            "sedan" => "car",
            other => other,
        }
    }

    /// 按上游 `HeroStage.cs` `DistanceFor` 查询当前档位的精确画布步进速度（units/s）。
    pub(super) fn vehicle_ground_speed(tier_id: &str, band_or_heat: f32) -> f32 {
        let key = normalize_vehicle_key(tier_id);
        let lookup = if key == "idle" { "walk" } else { key };
        vehicle_art()
            .catalog
            .as_ref()
            .and_then(|c| c.get(lookup))
            .map(|spec| spec.ground_speed(band_or_heat))
            .unwrap_or_else(|| 32.0 + band_or_heat.clamp(0.0, 1.0) * 260.0)
    }

    /// 将跨平台 [`CapsuleView`] 直接转换为 `ws_plugin_kit::taskbar::CapsuleState`（零重复计算）。
    pub fn capsule_state_from_view(v: &CapsuleView) -> CapsuleState {
        CapsuleState {
            icon_glyph: None,
            text: v.text.clone(),
            sub_text: Some(v.sub_text.clone()),
            accent_rgb: Some(v.accent_rgb),
            dot_rgb: v.dot_rgb,
            ring_ratio: Some(v.ring_ratio),
            ring_rgb: Some(v.ring_rgb),
            highlight_bg_rgb: v.highlight_bg_rgb,
            min_width_dip: 102.0,
        }
    }

    /// 根据初始快照构建任务栏胶囊状态。
    pub fn build_capsule_state(snap: &DashboardSnapshot) -> CapsuleState {
        let speed = snap.estimated_live_tok_s.max(snap.live_tok_s);
        let v = super::compute_capsule_view_inner(speed, snap.redline_output, &snap.tier);
        capsule_state_from_view(&v)
    }

    /// 计算 Hero 动画帧对应的严格局部脏区矩形（始终位于 `1px` 分割线之上，绝不触碰「实时」及以下静态区）。
    /// 当用户向下滚动使 Hero 完全不可见（`scroll_y >= HERO_DIVIDER_Y - 3.0`）时返回 `None`，调用方直接跳过动画帧省电。
    pub fn hero_dirty_rect(viewport_w: f32, scroll_y: f32) -> Option<Rect> {
        if viewport_w <= 4.0 {
            return None;
        }
        let visible_h = (HERO_DIVIDER_Y - 1.0 - scroll_y).floor();
        if visible_h <= 2.0 {
            return None;
        }
        Some(Rect::new(0.0, 0.0, viewport_w, visible_h))
    }

    /// 局部脏区回调：仅重绘顶部 Hero 区（3D 立体表盘 + 官方 MIT SVG 车标/IK + 44 DIP 阻尼大字 + 档位/副行 + 操作图标），
    /// 下半截「实时」/「主机」/「Agent」/「今天」零重绘零位图复制。
    pub fn paint_hero_region(
        frame: &mut PopupFrame<'_>,
        snap: &DashboardSnapshot,
        ui: &mut PanelUiState,
        _clip: Rect,
    ) {
        let inner_w = (frame.width - PAD_X * 2.0).max(200.0);
        let hero_rect = Rect::new(PAD_X, PAD_TOP - frame.scroll_y, inner_w, HERO_HEIGHT);
        draw_hero_section(frame, hero_rect, snap, ui);
    }

    /// 绘制完整的 Agent 速率 Win11 Acrylic 弹出面板，返回总内容逻辑高度（DIP）。
    pub fn paint_dashboard(
        frame: &mut PopupFrame<'_>,
        snap: &DashboardSnapshot,
        ui: &mut PanelUiState,
    ) -> f32 {
        let w = frame.width;
        let theme = frame.theme;
        let inner_w = (w - PAD_X * 2.0).max(200.0);
        let scroll = frame.scroll_y;
        let mut y = PAD_TOP;

        // 1. 顶部通透平铺 Hero 区（去嵌套框 + 112 DIP 立体玻璃表盘 + 44 DIP 阻尼滚动大字）
        let hero_rect = Rect::new(PAD_X, y - scroll, inner_w, HERO_HEIGHT);
        draw_hero_section(frame, hero_rect, snap, ui);
        y += HERO_HEIGHT;

        // Hero 与「实时」区之间 1px 细分割线
        frame.canvas.line(
            PAD_X,
            y - scroll,
            PAD_X + inner_w,
            y - scroll,
            theme.divider,
            1.0,
        );
        y += 8.0;

        // 2. 实时速度面积曲线区（通透直铺 + 「实时 ···· 估算中」 + 带微投影白底分段胶囊）
        let spark_h = 124.0;
        let spark_rect = Rect::new(PAD_X, y - scroll, inner_w, spark_h);
        draw_sparkline_section(frame, spark_rect, snap);
        y += spark_h + CARD_GAP;

        // 3. 来源卡片（智能按需显示：仅在 ≥2 个源时渲染）
        if snap.show_sources_section && !snap.sources.is_empty() {
            let src_h = 34.0 + snap.sources.len() as f32 * 26.0 + 6.0;
            let src_rect = Rect::new(PAD_X, y - scroll, inner_w, src_h);
            draw_sources_card(frame, src_rect, snap);
            y += src_h + CARD_GAP;
        }

        // 4. 主机卡片（含底部双列共享账号额度区，方案 A）
        let host_rows = snap.hosts.len().max(1);
        let has_quota_footer = snap.show_quota
            && snap.quota.as_ref().is_some_and(|q| !q.groups.is_empty());
        let host_h = 34.0
            + host_rows as f32 * 28.0
            + if has_quota_footer { 74.0 } else { 0.0 }
            + 6.0;
        let host_rect = Rect::new(PAD_X, y - scroll, inner_w, host_h);
        draw_hosts_card(frame, host_rect, snap);
        y += host_h + CARD_GAP;

        // 5. Agent 树卡片
        let flat_agents = flatten_agent_tree(&snap.agent_tree);
        let total_agents = flat_agents.len();
        let visible_cap = if ui.agents_expanded {
            total_agents.min(MAX_EXPANDED_AGENTS)
        } else {
            total_agents.min(DEFAULT_VISIBLE_AGENTS)
        };
        ui.visible_agent_ids.clear();
        ui.visible_agent_ids
            .extend(flat_agents[..visible_cap].iter().map(|r| r.node.id.clone()));
        let has_toggle = total_agents > DEFAULT_VISIBLE_AGENTS;
        let body_rows = visible_cap.max(1);
        let agent_h = 36.0
            + body_rows as f32 * 27.0
            + if has_toggle { 28.0 } else { 0.0 }
            + 6.0;
        let agent_rect = Rect::new(PAD_X, y - scroll, inner_w, agent_h);
        draw_agents_card(
            frame,
            agent_rect,
            &flat_agents[..visible_cap],
            total_agents,
            ui.agents_expanded,
            ui.anim_time,
        );
        y += agent_h + CARD_GAP;

        // 6. 今日汇总区（无外框通透直铺 + 1px 细分割线 + 2×2 大字比例排版 + 无硬描边轻磨砂汇总条）
        y += 4.0;
        frame.canvas.line(
            PAD_X,
            y - scroll,
            PAD_X + inner_w,
            y - scroll,
            theme.divider,
            1.0,
        );
        y += 12.0;

        let bars_h = if snap.show_cost { 75.0 } else { 34.0 };
        let today_h = 30.0 + 130.0 + 12.0 + bars_h + 4.0;
        let today_rect = Rect::new(PAD_X, y - scroll, inner_w, today_h);
        draw_today_section(frame, today_rect, snap);
        y += today_h + PAD_BOTTOM + 2.0;

        // `PopupWindow` 会在 `on_paint` 返回后自动绘制悬浮滚动条
        y
    }

    fn register_hit_if_visible(frame: &mut PopupFrame<'_>, rect: Rect, action: u32) {
        if rect.bottom() > 0.0 && rect.y < frame.viewport_height {
            frame.add_hit(rect, action);
        }
    }

    /// 绘制磨砂分层卡片 + 顶部 1px 柔和镜面高光线。
    fn draw_frosted_card(c: &Canvas<'_>, rect: Rect, theme: &Theme, tint: Option<Color>) {
        c.card(rect, CARD_RAD, theme);
        if let Some(t) = tint {
            c.fill_round_rect(rect.inset(1.0), CARD_RAD - 1.0, t);
        }
        // 顶部柔和镜面高光条，增强 Win11 Acrylic 层次感
        let hl_alpha = if theme.dark { 0.14 } else { 0.72 };
        c.line(
            rect.x + CARD_RAD,
            rect.y + 1.0,
            rect.right() - CARD_RAD,
            rect.y + 1.0,
            with_alpha(theme.card_highlight, hl_alpha),
            1.0,
        );
    }

    // ---- 1. 顶部通透平铺 Hero 区（去嵌套框 + 112 DIP 立体圆盘 + 44 DIP 阻尼插值大字） ----
    fn draw_hero_section(
        frame: &mut PopupFrame<'_>,
        rect: Rect,
        snap: &DashboardSnapshot,
        ui: &mut PanelUiState,
    ) {
        let theme = frame.theme;
        let target_speed = snap.estimated_live_tok_s.max(snap.live_tok_s);
        ui.ensure_display_initialized(target_speed, snap.redline_output);
        let speed = ui.display_tps;
        let tier_color = rgb(ui.active_vehicle_color);
        let is_active = speed > 0.05 || snap.generating_count > 0;

        // 右上角低调小图标按钮（刷新 / 复制摘要）
        let btn_size = 22.0;
        let copy_btn = Rect::new(rect.right() - btn_size, rect.y + 2.0, btn_size, btn_size);
        let refresh_btn = Rect::new(copy_btn.x - 4.0 - btn_size, rect.y + 2.0, btn_size, btn_size);
        register_hit_if_visible(frame, copy_btn, ACTION_COPY_SUMMARY);
        register_hit_if_visible(frame, refresh_btn, ACTION_REFRESH);

        let copy_hover = frame.is_hovered(ACTION_COPY_SUMMARY);
        let refresh_hover = frame.is_hovered(ACTION_REFRESH);
        if refresh_hover {
            frame
                .canvas
                .fill_round_rect(refresh_btn, 6.0, theme.pill_hover);
        }
        frame.canvas.glyph(
            0xE72C,
            refresh_btn,
            11.5,
            if ui.is_refreshing() {
                theme.accent
            } else if refresh_hover {
                theme.text_primary
            } else {
                theme.text_muted
            },
        );

        let copied = ui.is_copied_feedback_active();
        if copy_hover || copied {
            let bg = if copied {
                with_alpha(theme.green, 0.16)
            } else {
                theme.pill_hover
            };
            frame.canvas.fill_round_rect(copy_btn, 6.0, bg);
        }
        frame.canvas.glyph(
            if copied { 0xE73E } else { 0xE8C8 },
            copy_btn,
            11.5,
            if copied {
                theme.green
            } else if copy_hover {
                theme.text_primary
            } else {
                theme.text_muted
            },
        );

        // 左侧大号 3D 珍珠白/暗黑表盘（直径 112 DIP，1:1 复刻上游 OrbChrome + LedRenderer + HeroLayer + AgentDots）
        let orb_diam = 112.0_f32;
        let cx = rect.x + 56.0;
        let cy = rect.y + 60.0;
        let arc_ratio = dial_arc_ratio(speed, snap.redline_output);
        let animating = should_animate(snap) || ui.is_settling(target_speed);
        let anim_time = if animating { ui.anim_time } else { 0.0 };
        let anim_dist = if animating { ui.anim_distance } else { 0.0 };
        let heat_color = if is_active {
            dial_spectrum_color(arc_ratio)
        } else {
            tier_color
        };

        // 1. 3D 珍珠白 / 暗黑圆盘 + 随车色外发光底晕 + 镜面高光 + 顶部 1px 渐变环
        frame.canvas.draw_orb_chrome(
            cx,
            cy,
            orb_diam,
            arc_ratio,
            heat_color,
            theme.dark,
        );

        // 2. 36 格平头扇形 LED 方块 + 前缘辉光 + 外沿扫光弧 + 旋转彗星 + 4 档基准点
        let comet_deg = if arc_ratio > 0.02 {
            Some(ui.comet_deg)
        } else {
            None
        };
        let tick_fractions = [
            dial_arc_ratio(snap.redline_output * 0.05, snap.redline_output),
            dial_arc_ratio(snap.redline_output * 0.25, snap.redline_output),
            dial_arc_ratio(snap.redline_output * 0.60, snap.redline_output),
            1.0,
        ];
        frame.canvas.draw_led_gauge_ring(
            cx,
            cy,
            orb_diam,
            arc_ratio,
            heat_color,
            theme.dark,
            anim_time,
            comet_deg,
            &tick_fractions,
            dial_spectrum_color,
        );

        // 3. 圆盘中心渲染官方 MIT 14 档 SVG 车标（orbFraction=0.72 + safeCircle 径向羽化遮罩，叠加 350ms Cross-Fade）
        let emblem_color = if is_active {
            tier_color
        } else {
            theme.text_muted
        };
        if snap.show_vehicle_tier {
            let raw_t = ui.transition_t.clamp(0.0, 1.0);
            let ease = 1.0 - (1.0 - raw_t).powi(3);
            if let Some(ref prev_id) = ui.prev_vehicle_id {
                if raw_t < 1.0 {
                    let prev_col = if prev_id == "idle" {
                        theme.text_muted
                    } else {
                        rgb(ui.prev_vehicle_color)
                    };
                    let out_alpha = (1.0 - ease).clamp(0.0, 1.0);
                    let out_dx = -6.0 * ease;
                    let prev_stand = if prev_id == "idle" { 1.0 } else { 0.0 };
                    draw_mit_vehicle(
                        frame.canvas,
                        cx + out_dx,
                        cy,
                        orb_diam,
                        prev_id,
                        prev_col,
                        anim_time,
                        anim_dist,
                        arc_ratio,
                        out_alpha,
                        animating,
                        prev_stand,
                        0.0,
                    );
                }
            }
            let in_alpha = if ui.prev_vehicle_id.is_some() && raw_t < 1.0 {
                ease.clamp(0.0, 1.0)
            } else {
                1.0
            };
            let in_dx = if ui.prev_vehicle_id.is_some() && raw_t < 1.0 {
                6.0 * (1.0 - ease)
            } else {
                0.0
            };
            draw_mit_vehicle(
                frame.canvas,
                cx + in_dx,
                cy,
                orb_diam,
                &ui.active_vehicle_id,
                emblem_color,
                anim_time,
                anim_dist,
                arc_ratio,
                in_alpha,
                animating,
                ui.stand,
                ui.pedal_lift,
            );
        } else {
            frame.canvas.glyph(
                0xE945,
                Rect::new(cx - 15.0, cy - 16.0, 30.0, 30.0),
                22.0,
                emblem_color,
            );
        }

        // 4. 表盘底部极小、实心、间距清爽分离的纯粉点（1:1 复刻 OrbView.DrawAgentDots，超 6 颗显示 +N）
        let gen_total = snap.generating_count as usize;
        if gen_total > 0 {
            let shown_dots = gen_total.min(6);
            let extra = gen_total.saturating_sub(6);
            let dot_colors = vec![theme.pink; shown_dots];
            frame.canvas.draw_agent_dots(
                cx,
                cy,
                orb_diam,
                &dot_colors,
                extra,
                anim_time,
                theme.text_secondary,
            );
        }

        // 5. 右侧 1:1 上游 DashboardWindow 排版（间距 20 DIP，44 DIP 粗体数字 + 14 DIP 柔和 tok/s + 彩色档位 + 状态副行）
        let info_x = rect.x + orb_diam + 20.0;
        let max_right = rect.right() - 2.0;
        let info_w = (max_right - info_x).max(148.0);

        let num_str = format_speed_number(speed);
        let unit_w = 44.0;
        let num_w = (frame.canvas.measure_text_width(&num_str, 44.0, true) * 1.10 + 4.0)
            .clamp(28.0, (info_w - unit_w - 6.0).max(70.0));
        frame.canvas.text_weighted(
            &num_str,
            Rect::new(info_x, rect.y + 18.0, num_w, 48.0),
            44.0,
            800,
            Align::Left,
            if is_active {
                theme.text_primary
            } else {
                theme.text_secondary
            },
        );
        frame.canvas.text(
            "tok/s",
            Rect::new(info_x + num_w + 6.0, rect.y + 42.0, unit_w, 20.0),
            14.0,
            false,
            Align::Left,
            with_alpha(theme.text_secondary, 0.78),
        );

        // 下方纯粗体彩色档位名（无胶囊外框、无多余粉色胶囊）
        if snap.show_vehicle_tier {
            let tier_text = if ui.active_is_redline {
                format!("{} · 红线", ui.active_vehicle_label)
            } else {
                ui.active_vehicle_label.clone()
            };
            let tier_fg = if ui.active_vehicle_index == 0 {
                theme.text_secondary
            } else {
                tier_color
            };
            frame.canvas.text_weighted(
                &tier_text,
                Rect::new(info_x, rect.y + 71.0, info_w, 22.0),
                15.0,
                600,
                Align::Left,
                tier_fg,
            );
        }

        // 再下方干净灰色副行：生成中 N · 工具 M（无左侧圆点）
        let status_line = format!(
            "生成中 {} · 工具 {}",
            snap.generating_count, snap.active_tools
        );
        frame.canvas.text(
            &status_line,
            Rect::new(info_x, rect.y + 96.0, info_w, 18.0),
            12.0,
            false,
            Align::Left,
            theme.text_secondary,
        );
    }

    /// 线性插值两个 Direct2D 颜色。
    fn lerp_color(a: Color, b: Color, t: f32) -> Color {
        let t = t.clamp(0.0, 1.0);
        Color {
            r: a.r + (b.r - a.r) * t,
            g: a.g + (b.g - a.g) * t,
            b: a.b + (b.b - a.b) * t,
            a: a.a + (b.a - a.a) * t,
        }
    }

    /// 36 格放射 LED 刻度 8 段连续彩虹光谱渐变：
    /// `#64748B → #0D9488 → #06B6D4 → #3B82F6 → #8B5CF6 → #EC4899 → #F97316 → #EAB308`。
    fn dial_spectrum_color(frac: f32) -> Color {
        const STOPS: [u32; 8] = [
            0x64748B, 0x0D9488, 0x06B6D4, 0x3B82F6, 0x8B5CF6, 0xEC4899, 0xF97316, 0xEAB308,
        ];
        let f = frac.clamp(0.0, 1.0) * (STOPS.len() - 1) as f32;
        let idx = (f.floor() as usize).min(STOPS.len() - 2);
        let local_t = f - idx as f32;
        lerp_color(rgb(STOPS[idx]), rgb(STOPS[idx + 1]), local_t)
    }

    /// 渲染嵌入的官方 MIT 14 档 SVG 车标（复用 `ws_plugin_kit::svg::render_vehicle_in_orb_with_rig`，含 `orbFraction=0.72`、`safeCircle` 径向羽化遮罩及 1:1 `HeroRig` 双骨 IK 蹬踏/迈步）。
    #[allow(clippy::too_many_arguments)]
    fn draw_mit_vehicle(
        c: &Canvas<'_>,
        cx: f32,
        cy: f32,
        orb_diameter: f32,
        tier_id: &str,
        tint: Color,
        time_sec: f32,
        distance: f32,
        heat: f32,
        opacity: f32,
        animating: bool,
        stand: f32,
        pedal_lift: f32,
    ) {
        let op = opacity.clamp(0.0, 1.0);
        if op <= 0.01 {
            return;
        }
        let art = vehicle_art();
        let key = normalize_vehicle_key(tier_id);
        let fallback_svg = match key {
            "idle" => art.idle_svg.as_ref(),
            "walk" => art.walk_svg.as_ref(),
            _ => None,
        };
        let style = SvgRenderStyle {
            tint_color: Some(tint),
            hot_color: Some(rgb(0xFDE9A4)),
            stroke_scale: 1.0,
        };
        let anim = VehicleAnimState {
            time_sec,
            distance,
            heat: if animating { heat } else { 0.0 },
            opacity: op,
            show_scenery: animating && key != "idle",
        };
        if let Some(catalog) = art.catalog.as_ref() {
            render_vehicle_in_orb_with_rig(
                c,
                catalog,
                key,
                fallback_svg,
                cx,
                cy,
                orb_diameter,
                &style,
                &anim,
                stand,
                pedal_lift,
            );
        }
    }

    // ---- 2. 实时速度双层面积曲线区（1:1 复刻 LiveChart.cs：实测实线 + 叠加在途估算虚线 + 小圆角分段控件） ----
    fn draw_sparkline_section(frame: &mut PopupFrame<'_>, rect: Rect, snap: &DashboardSnapshot) {
        let theme = frame.theme;
        let (measured, total_with_est, estimated_from, y_max, has_estimate) =
            extract_live_sparkline_series(snap);

        // 标题行：粗体「实时」(14 DIP, 700) + 4 颗极小灰点 + 「估算中」（在途时） + 右侧小圆角 1分 | 2分 | 5分 分段控件
        let hdr_y = rect.y + 1.0;
        frame.canvas.text_weighted(
            "实时",
            Rect::new(rect.x, hdr_y, 36.0, 22.0),
            14.0,
            700,
            Align::Left,
            theme.text_primary,
        );
        if has_estimate {
            let dot_base_x = rect.x + 38.0;
            let dot_cy = hdr_y + 11.0;
            let dot_col = with_alpha(theme.text_muted, 0.72);
            for k in 0..4 {
                frame
                    .canvas
                    .fill_circle(dot_base_x + k as f32 * 3.8, dot_cy, 1.1, dot_col);
            }
            frame.canvas.text(
                "估算中",
                Rect::new(dot_base_x + 17.0, hdr_y + 1.0, 54.0, 20.0),
                11.0,
                false,
                Align::Left,
                theme.text_muted,
            );
        }

        let seg_rect = Rect::new(rect.right() - 126.0, hdr_y - 1.0, 126.0, 24.0);
        let active_idx = match snap.chart_seconds {
            60 => 0,
            300 => 2,
            _ => 1,
        };
        let hover_idx = match frame.hover_action {
            Some(ACTION_WINDOW_60) => Some(0),
            Some(ACTION_WINDOW_120) => Some(1),
            Some(ACTION_WINDOW_300) => Some(2),
            _ => None,
        };
        let seg_rects = frame.canvas.segmented_control(
            seg_rect,
            &["1分", "2分", "5分"],
            active_idx,
            hover_idx,
            &theme,
        );
        let actions = [ACTION_WINDOW_60, ACTION_WINDOW_120, ACTION_WINDOW_300];
        for (r, act) in seg_rects.into_iter().zip(actions) {
            register_hit_if_visible(frame, r, act);
        }

        // 双层曲线绘图区域（内置 13 DIP 顶部量程标签与峰值水平虚线，1:1 对齐 LiveChart.cs）
        let scale_lbl = format_speed_number(y_max as f64);
        let peak_opt = if snap.today.day_peak_tok_s > 0.05 {
            Some(snap.today.day_peak_tok_s as f32)
        } else {
            None
        };
        let peak_lbl = peak_opt.map(|_| format!("峰值 {}", format_speed_number(snap.today.day_peak_tok_s)));
        let plot = Rect::new(rect.x, rect.y + 27.0, rect.w, 79.0);
        frame.canvas.area_sparkline_live(
            plot,
            &measured,
            &total_with_est,
            estimated_from,
            peak_opt,
            peak_lbl.as_deref(),
            Some(&scale_lbl),
            theme.cyan,
            theme.purple,
            theme.red,
            &theme,
        );

        // 底部时间轴标签
        let axis_y = plot.bottom() + 3.0;
        let (left_lbl, mid_lbl) = match snap.chart_seconds {
            60 => ("-1分", "-30秒"),
            300 => ("-5分", "-2.5分"),
            _ => ("-2分", "-1分"),
        };
        frame.canvas.text(
            left_lbl,
            Rect::new(plot.x, axis_y, 50.0, 13.0),
            9.5,
            false,
            Align::Left,
            theme.text_muted,
        );
        frame.canvas.text(
            mid_lbl,
            Rect::new(plot.x + plot.w * 0.5 - 25.0, axis_y, 50.0, 13.0),
            9.5,
            false,
            Align::Center,
            theme.text_muted,
        );
        frame.canvas.text(
            "现在",
            Rect::new(plot.right() - 40.0, axis_y, 40.0, 13.0),
            9.5,
            false,
            Align::Right,
            theme.text_muted,
        );
    }

    // ---- 3. 来源卡片（仅当 ≥2 个源时渲染） ----
    fn draw_sources_card(frame: &mut PopupFrame<'_>, rect: Rect, snap: &DashboardSnapshot) {
        let theme = frame.theme;
        draw_frosted_card(frame.canvas, rect, &theme, None);

        frame.canvas.text(
            "来源",
            Rect::new(rect.x + 12.0, rect.y + 9.0, 80.0, 18.0),
            11.5,
            true,
            Align::Left,
            theme.text_secondary,
        );
        frame.canvas.text(
            &format!("{} 个源", snap.sources.len()),
            Rect::new(rect.right() - 80.0, rect.y + 9.0, 68.0, 18.0),
            10.5,
            false,
            Align::Right,
            theme.text_muted,
        );
        frame.canvas.line(
            rect.x + 12.0,
            rect.y + 31.0,
            rect.right() - 12.0,
            rect.y + 31.0,
            theme.divider,
            1.0,
        );

        let mut ry = rect.y + 34.0;
        for src in &snap.sources {
            let cy = ry + 13.0;
            let col = rgb(src.color_rgb);
            frame.canvas.fill_circle(rect.x + 17.0, cy, 3.5, col);
            frame.canvas.text(
                &src.display_name,
                Rect::new(rect.x + 26.0, ry, 108.0, 26.0),
                12.0,
                true,
                Align::Left,
                theme.text_primary,
            );
            let mid = if snap.show_cost {
                format!(
                    "{} · US${:.2}",
                    format_compact_tokens(src.today_output_tokens),
                    src.today_cost_usd
                )
            } else {
                format!(
                    "{} · {}次",
                    format_compact_tokens(src.today_output_tokens),
                    format_commas(src.today_requests)
                )
            };
            frame.canvas.text(
                &mid,
                Rect::new(rect.x + 136.0, ry, 140.0, 26.0),
                11.0,
                false,
                Align::Right,
                theme.text_secondary,
            );
            let spd = format_speed(src.live_tok_s);
            frame.canvas.text_mono(
                &spd,
                Rect::new(rect.right() - 86.0, ry, 74.0, 26.0),
                11.5,
                src.live_tok_s > 0.05,
                Align::Right,
                if src.live_tok_s > 0.05 {
                    theme.text_primary
                } else {
                    theme.text_muted
                },
            );
            ry += 26.0;
        }
    }

    // ---- 4. 主机卡片 ----
    fn draw_hosts_card(frame: &mut PopupFrame<'_>, rect: Rect, snap: &DashboardSnapshot) {
        let theme = frame.theme;
        draw_frosted_card(frame.canvas, rect, &theme, None);

        let online_count = snap
            .hosts
            .iter()
            .filter(|h| matches!(h.status, HostConnectionState::Connected))
            .count();
        frame.canvas.text(
            "主机",
            Rect::new(rect.x + 12.0, rect.y + 9.0, 80.0, 18.0),
            11.5,
            true,
            Align::Left,
            theme.text_secondary,
        );
        if !snap.hosts.is_empty() {
            frame.canvas.text(
                &format!("{online_count}/{} 在线", snap.hosts.len()),
                Rect::new(rect.right() - 90.0, rect.y + 9.0, 78.0, 18.0),
                10.5,
                false,
                Align::Right,
                theme.text_muted,
            );
        }
        frame.canvas.line(
            rect.x + 12.0,
            rect.y + 31.0,
            rect.right() - 12.0,
            rect.y + 31.0,
            theme.divider,
            1.0,
        );

        let mut ry = rect.y + 34.0;
        if snap.hosts.is_empty() {
            frame.canvas.text(
                "等待主机采样...",
                Rect::new(rect.x + 12.0, ry, rect.w - 24.0, 28.0),
                11.5,
                false,
                Align::Left,
                theme.text_muted,
            );
            return;
        }

        for h in &snap.hosts {
            let cy = ry + 14.0;
            let (dot_col, glow) = match &h.status {
                HostConnectionState::Connected => (theme.green, true),
                HostConnectionState::Reconnecting { .. } => (theme.amber, false),
                HostConnectionState::Offline { .. } => (with_alpha(theme.text_muted, 0.7), false),
            };
            if glow {
                frame
                    .canvas
                    .fill_circle(rect.x + 17.5, cy, 5.2, with_alpha(dot_col, 0.20));
            }
            frame.canvas.fill_circle(rect.x + 17.5, cy, 3.2, dot_col);

            // 主机名（离线/重连时附带微标签）
            let name_w = frame
                .canvas
                .measure_text_width(&h.display_name, 12.0, true)
                .clamp(28.0, 92.0);
            frame.canvas.text(
                &h.display_name,
                Rect::new(rect.x + 27.0, ry, name_w + 4.0, 28.0),
                12.0,
                true,
                Align::Left,
                theme.text_primary,
            );
            let mut left_used = rect.x + 27.0 + name_w + 6.0;
            if let Some(st_txt) = host_status_badge(&h.status) {
                let bw = 38.0;
                let badge_col = if matches!(h.status, HostConnectionState::Reconnecting { .. }) {
                    theme.amber
                } else {
                    theme.text_muted
                };
                frame.canvas.badge(
                    st_txt,
                    Rect::new(left_used, cy - 8.0, bw, 16.0),
                    with_alpha(badge_col, 0.16),
                    badge_col,
                    9.0,
                );
                left_used += bw + 4.0;
            }

            // 右侧粗体实时 tok/s
            let spd_w = 78.0;
            let spd_x = rect.right() - 12.0 - spd_w;
            let spd_str = format_speed(h.live_tok_s);
            let spd_col = if h.generating_count > 0 {
                theme.pink
            } else if h.live_tok_s > 0.05 {
                theme.text_primary
            } else {
                theme.text_muted
            };
            frame.canvas.text_mono(
                &spd_str,
                Rect::new(spd_x, ry, spd_w, 28.0),
                11.5,
                h.live_tok_s > 0.05 || h.generating_count > 0,
                Align::Right,
                spd_col,
            );

            // 中间今日输出与 API 等值费用
            let mid_x = left_used.max(rect.x + 114.0);
            let mid_w = (spd_x - 8.0 - mid_x).max(24.0);
            let mid = format_host_mid(
                h.today_output_tokens,
                h.today_requests,
                h.today_cost_usd,
                h.unpriced_requests,
                snap.show_cost,
            );
            frame.canvas.text(
                &mid,
                Rect::new(mid_x, ry, mid_w, 28.0),
                11.0,
                false,
                Align::Right,
                theme.text_secondary,
            );

            ry += 28.0;
        }

        // 方案 A：同一账号共享额度双列区（嵌入主机卡片底部，零主机行重复）
        if snap.show_quota {
            if let Some(ref quota) = snap.quota {
                if !quota.groups.is_empty() {
                    draw_shared_quota_footer(frame, rect, ry, quota, snap.now_ms);
                }
            }
        }
    }

    /// 在「主机」卡片底部绘制双列共享账号额度区（左 Gemini、右 Claude / GPT，各含 5h & 7d 语义进度条与重置倒计时）。
    fn draw_shared_quota_footer(
        frame: &mut PopupFrame<'_>,
        card_rect: Rect,
        top_y: f32,
        quota: &QuotaSnapshot,
        now_ms: i64,
    ) {
        let theme = frame.theme;
        let qy = top_y + 3.0;
        frame.canvas.line(
            card_rect.x + 12.0,
            qy,
            card_rect.right() - 12.0,
            qy,
            theme.divider,
            1.0,
        );

        let cols = quota.groups.len().min(2);
        let inner_x = card_rect.x + 12.0;
        let inner_w = card_rect.w - 24.0;
        let mid_x = card_rect.x + card_rect.w * 0.5;
        if cols == 2 {
            frame.canvas.line(mid_x, qy + 9.0, mid_x, qy + 66.0, theme.divider, 1.0);
        }

        let src_tag = if quota.source == "lan-bridge" {
            "bridge"
        } else {
            "agy"
        };
        let age_str = format!(
            "{src_tag} · {}",
            format_quota_age(quota.fetched_at_ms, now_ms)
        );

        for (ci, grp) in quota.groups.iter().take(2).enumerate() {
            let (col_x, col_w) = if cols == 1 {
                (inner_x, inner_w)
            } else if ci == 0 {
                (inner_x, (inner_w - 16.0) * 0.5)
            } else {
                (mid_x + 8.0, (inner_w - 16.0) * 0.5)
            };

            let dot_col = if grp.id == "gemini" {
                rgb(0x389BFF)
            } else if grp.id == "claude" {
                rgb(0xD97757)
            } else {
                theme.accent
            };

            // 组标题行
            let hdr_y = qy + 7.0;
            frame.canvas.fill_circle(col_x + 3.5, hdr_y + 8.0, 2.8, dot_col);
            let title_w = if ci + 1 == cols {
                (col_w - 76.0).max(56.0)
            } else {
                col_w - 12.0
            };
            let disp_label = if grp.id == "claude" {
                "Claude"
            } else {
                grp.label.as_str()
            };
            frame.canvas.text(
                disp_label,
                Rect::new(col_x + 10.0, hdr_y, title_w, 16.0),
                10.5,
                true,
                Align::Left,
                theme.text_primary,
            );
            if ci + 1 == cols {
                frame.canvas.text(
                    &age_str,
                    Rect::new(col_x + col_w - 72.0, hdr_y + 0.5, 72.0, 15.0),
                    8.8,
                    false,
                    Align::Right,
                    theme.text_muted,
                );
            }

            // 最多两行时间窗（5h / 7d）
            for (bi, bk) in grp.buckets.iter().take(2).enumerate() {
                let row_y = qy + 24.0 + bi as f32 * 22.5;
                let win_lbl = match bk.window.as_str() {
                    "5h" => "5h",
                    "weekly" | "7d" => "7d",
                    other => other,
                };
                let pct = bk.remaining_pct.clamp(0.0, 100.0);
                let pct_str = format!("{}%", pct.round() as i32);
                let reset_str = format_reset_countdown(bk.reset_at_ms, now_ms, pct);

                let bar_col = if pct > 50.0 {
                    theme.green
                } else if pct >= 20.0 {
                    theme.amber
                } else {
                    theme.red
                };
                let pct_col = if pct > 50.0 {
                    theme.text_primary
                } else if pct >= 20.0 {
                    theme.amber
                } else {
                    theme.red
                };

                frame.canvas.text(
                    win_lbl,
                    Rect::new(col_x, row_y, 18.0, 14.0),
                    9.2,
                    false,
                    Align::Left,
                    theme.text_muted,
                );
                frame.canvas.text_mono(
                    &pct_str,
                    Rect::new(col_x + 19.0, row_y - 0.5, 38.0, 14.5),
                    10.2,
                    true,
                    Align::Left,
                    pct_col,
                );
                frame.canvas.text(
                    &reset_str,
                    Rect::new(col_x + 56.0, row_y, (col_w - 56.0).max(24.0), 14.0),
                    9.0,
                    false,
                    Align::Right,
                    theme.text_muted,
                );

                // 3.5 DIP 细圆角语义进度条
                let bar_y = row_y + 15.0;
                let bar_h = 3.5;
                let bar_rad = bar_h * 0.5;
                frame.canvas.fill_round_rect(
                    Rect::new(col_x, bar_y, col_w, bar_h),
                    bar_rad,
                    theme.track_bg,
                );
                let fill_w = col_w * (pct as f32 / 100.0);
                if fill_w > 0.4 {
                    frame.canvas.fill_round_rect(
                        Rect::new(col_x, bar_y, fill_w.max(bar_h).min(col_w), bar_h),
                        bar_rad,
                        bar_col,
                    );
                }
            }
        }
    }

    // ---- 5. Agent 树卡片 ----
    fn draw_agents_card(
        frame: &mut PopupFrame<'_>,
        rect: Rect,
        rows: &[FlatAgentRow<'_>],
        total_agents: usize,
        expanded: bool,
        anim_time: f32,
    ) {
        let theme = frame.theme;
        draw_frosted_card(frame.canvas, rect, &theme, None);

        let col_speed_w = 50.0;
        let col_score_w = 48.0;
        let col_speed_x = rect.right() - 12.0 - col_speed_w;
        let col_score_x = col_speed_x - 6.0 - col_score_w;

        // 标题行：Agent | 性能 | tok/s
        frame.canvas.text(
            "Agent",
            Rect::new(rect.x + 12.0, rect.y + 9.0, 56.0, 18.0),
            11.5,
            true,
            Align::Left,
            theme.text_secondary,
        );
        if total_agents > 0 {
            let cnt_str = format!("{total_agents}");
            let cw = (frame.canvas.measure_text_width(&cnt_str, 9.5, true) + 10.0).max(20.0);
            frame.canvas.badge(
                &cnt_str,
                Rect::new(rect.x + 56.0, rect.y + 10.5, cw, 15.0),
                theme.track_bg,
                theme.text_muted,
                9.5,
            );
        }
        frame.canvas.text(
            "性能",
            Rect::new(col_score_x, rect.y + 9.5, col_score_w, 17.0),
            10.5,
            false,
            Align::Right,
            theme.text_muted,
        );
        frame.canvas.text(
            "tok/s",
            Rect::new(col_speed_x, rect.y + 9.5, col_speed_w, 17.0),
            10.5,
            false,
            Align::Right,
            theme.text_muted,
        );
        frame.canvas.line(
            rect.x + 12.0,
            rect.y + 32.0,
            rect.right() - 12.0,
            rect.y + 32.0,
            theme.divider,
            1.0,
        );

        let mut ry = rect.y + 35.0;
        if rows.is_empty() {
            frame.canvas.text(
                "暂无活跃 Agent",
                Rect::new(rect.x + 12.0, ry, rect.w - 24.0, 26.0),
                11.5,
                false,
                Align::Left,
                theme.text_muted,
            );
            return;
        }

        for (row_idx, row) in rows.iter().enumerate() {
            let node = row.node;
            let row_h = 27.0;
            let cy = ry + row_h * 0.5;
            let row_action_id = ACTION_AGENT_ROW_BASE + row_idx as u32;
            let row_hit = Rect::new(rect.x + 5.0, ry + 1.0, rect.w - 10.0, row_h - 2.0);
            register_hit_if_visible(frame, row_hit, row_action_id);
            if frame.is_hovered(row_action_id) {
                frame
                    .canvas
                    .fill_round_rect(row_hit, 6.0, theme.pill_hover);
            }

            let depth = row.depth.min(3);
            let indent = depth as f32 * 14.0;
            let base_x = rect.x + 12.0 + indent;

            // 子 Agent 细竖线缩进指引线（Swarm 父→子层级）
            if depth > 0 {
                let guide_x = rect.x + 12.0 + (depth as f32 - 1.0) * 14.0 + 5.5;
                let v_end = if row.is_last_sibling { cy } else { ry + row_h };
                frame
                    .canvas
                    .line(guide_x, ry, guide_x, v_end, theme.divider, 1.0);
                frame
                    .canvas
                    .line(guide_x, cy, base_x - 3.0, cy, theme.divider, 1.0);
            }

            // 活跃生成态粉色三点脉冲 `•••`，工具运行态琥珀点，空闲态柔和灰点
            let indicator_w = if node.is_generating {
                for k in 0..3 {
                    let dx = base_x + 2.5 + k as f32 * 4.5;
                    let wave = 0.45 + 0.55 * (0.5 + 0.5 * (anim_time * 5.2 - k as f32 * 1.1).sin());
                    frame
                        .canvas
                        .fill_circle(dx, cy, 1.8, with_alpha(theme.pink, wave));
                }
                17.0
            } else if node.active_tools > 0 {
                frame
                    .canvas
                    .fill_circle(base_x + 3.5, cy, 2.5, theme.amber);
                11.0
            } else {
                frame.canvas.fill_circle(
                    base_x + 3.5,
                    cy,
                    2.2,
                    with_alpha(theme.text_muted, 0.55),
                );
                11.0
            };

            // 右侧预留 1:1 `EffortCapsule`（18 DIP 胶囊 + 5 根底对齐递增信号柱 + 短模型·努力度词文）
            let effort_lvl = node.effort.as_deref().and_then(effort_signal_level);
            let badge_info =
                format_model_effort_badge(&node.model, node.effort.as_deref(), theme.dark).map(
                    |(label, bg_hex, fg_hex)| {
                        let meter_w = if effort_lvl.is_some() { 18.5 + 5.0 } else { 0.0 };
                        let text_w = frame.canvas.measure_text_width(&label, 10.5, true).ceil();
                        let bw = (12.0 + meter_w + text_w).clamp(34.0, 108.0);
                        (label, bg_hex, fg_hex, bw)
                    },
                );
            let badge_reserve = badge_info.as_ref().map(|(_, _, _, bw)| bw + 5.0).unwrap_or(0.0);

            let name_x = base_x + indicator_w;
            let name_max_w = (col_score_x - 6.0 - badge_reserve - name_x).max(34.0);
            let name_measured = frame
                .canvas
                .measure_text_width(&node.display_name, 11.5, node.is_generating)
                .min(name_max_w);
            frame.canvas.text(
                &node.display_name,
                Rect::new(name_x, ry, name_max_w, row_h),
                11.5,
                node.is_generating,
                Align::Left,
                if node.is_generating || node.live_tok_s > 0.05 {
                    theme.text_primary
                } else {
                    theme.text_secondary
                },
            );

            // 上游 1:1 EffortCapsule（高 18 DIP，左 5 根递增信号柱 + 短模型·努力度文本）
            if let Some((label, bg_hex, fg_hex, bw)) = badge_info {
                let ex = (name_x + name_measured + 5.0).min(col_score_x - 6.0 - bw);
                if ex > name_x + 12.0 {
                    draw_effort_capsule(
                        frame.canvas,
                        Rect::new(ex, cy - 9.0, bw, 18.0),
                        effort_lvl,
                        &label,
                        bg_hex,
                        fg_hex,
                        &theme,
                    );
                }
            }

            // 透明性能评分（<3 笔有效样本无评分显示 `–`；3..=9 笔初步评分下方绘制细腻虚线提示）
            let score_str = if node.score > 0 {
                format_commas(node.score as u64)
            } else {
                "–".to_string()
            };
            frame.canvas.text_mono(
                &score_str,
                Rect::new(col_score_x, ry, col_score_w, row_h),
                11.0,
                false,
                Align::Right,
                theme.text_secondary,
            );
            if node.score > 0 && node.perf_detail.as_ref().is_some_and(|d| d.preliminary) {
                let sw = frame
                    .canvas
                    .context()
                    .measure_mono_width(&score_str, 11.0, false)
                    .min(col_score_w);
                frame.canvas.dashed_line(
                    col_score_x + col_score_w - sw,
                    ry + 21.5,
                    col_score_x + col_score_w,
                    ry + 21.5,
                    with_alpha(theme.amber, 0.72),
                    1.0,
                );
            }

            // 实时 tok/s
            let speed_str = format_speed_number(node.live_tok_s);
            let speed_col = if node.is_generating {
                theme.pink
            } else if node.live_tok_s > 0.05 {
                theme.accent
            } else {
                theme.text_muted
            };
            frame.canvas.text_mono(
                &speed_str,
                Rect::new(col_speed_x, ry, col_speed_w, row_h),
                11.5,
                node.is_generating || node.live_tok_s > 0.05,
                Align::Right,
                speed_col,
            );

            ry += row_h;
        }

        // 超过 6 条时底部可点击折叠/展开行
        if total_agents > DEFAULT_VISIBLE_AGENTS {
            let toggle_rect = Rect::new(rect.x + 8.0, ry + 2.0, rect.w - 16.0, 24.0);
            register_hit_if_visible(frame, toggle_rect, ACTION_TOGGLE_AGENTS);
            let hovered = frame.is_hovered(ACTION_TOGGLE_AGENTS);
            if hovered {
                frame
                    .canvas
                    .fill_round_rect(toggle_rect, 6.0, theme.pill_hover);
            }
            let remaining = total_agents.saturating_sub(DEFAULT_VISIBLE_AGENTS);
            let label = if expanded {
                "收起 ▴".to_string()
            } else {
                format!("+{remaining} 个 agent ▾")
            };
            frame.canvas.text(
                &label,
                toggle_rect,
                11.0,
                hovered,
                Align::Center,
                if hovered {
                    theme.text_primary
                } else {
                    theme.accent
                },
            );
        }
    }

    /// 1:1 复刻上游 `EffortCapsule.cs`（高 18 DIP + 左 5 根底对齐递增信号柱 `BarHeights=[4,5.5,7,8.5,10]` + 短模型·努力度词文）。
    fn draw_effort_capsule(
        c: &Canvas<'_>,
        rect: Rect,
        level: Option<usize>,
        label: &str,
        bg_hex: u32,
        fg_hex: u32,
        theme: &Theme,
    ) {
        let rad = rect.h * 0.5;
        let bg_a = if theme.dark { 0.20 } else { 0.12 };
        c.fill_round_rect(rect, rad, rgba(bg_hex, bg_a));
        c.stroke_round_rect(
            rect.inset(0.5),
            (rad - 0.5).max(0.0),
            rgba(bg_hex, if theme.dark { 0.30 } else { 0.22 }),
            0.8,
        );

        let fg = rgb(fg_hex);
        let mut tx = rect.x + 6.0;
        if let Some(lit) = level {
            const BAR_H: [f32; 5] = [4.0, 5.5, 7.0, 8.5, 10.0];
            const BAR_W: f32 = 2.5;
            const BAR_GAP: f32 = 1.5;
            const BAR_RAD: f32 = 0.75;
            let base_bottom = rect.y + (rect.h + 10.0) * 0.5;
            let dim_col = with_alpha(fg, if theme.dark { 0.22 } else { 0.20 });
            for (i, &bh) in BAR_H.iter().enumerate() {
                let bx = tx + i as f32 * (BAR_W + BAR_GAP);
                let by = base_bottom - bh;
                c.fill_round_rect(
                    Rect::new(bx, by, BAR_W, bh),
                    BAR_RAD,
                    if i < lit { fg } else { dim_col },
                );
            }
            tx += 5.0 * BAR_W + 4.0 * BAR_GAP + 5.0;
        }

        let avail = (rect.right() - 5.0 - tx).max(8.0);
        c.text(
            label,
            Rect::new(tx, rect.y, avail, rect.h),
            10.5,
            true,
            Align::Left,
            fg,
        );
    }

    // ---- 6. 今日汇总区（无套娃外框，直接铺在 Acrylic 玻璃底面 + 22.5 DIP 粗体比例大字 + 轻磨砂汇总条） ----
    fn draw_today_section(frame: &mut PopupFrame<'_>, rect: Rect, snap: &DashboardSnapshot) {
        let theme = frame.theme;
        let today = &snap.today;

        // 标题行：左粗体「今天」(14 DIP, 700)，右柔和日期 (11.5 DIP)
        frame.canvas.text_weighted(
            "今天",
            Rect::new(rect.x, rect.y, 80.0, 22.0),
            14.0,
            700,
            Align::Left,
            theme.text_primary,
        );
        if !today.date.is_empty() {
            frame.canvas.text(
                &today.date,
                Rect::new(rect.right() - 104.0, rect.y + 2.0, 104.0, 18.0),
                11.5,
                false,
                Align::Right,
                theme.text_muted,
            );
        }

        // 2×2 无框通透大字指标区
        let grid_x = rect.x;
        let grid_y = rect.y + 30.0;
        let col_gap = 16.0;
        let row_gap = 14.0;
        let cell_w = (rect.w - col_gap) * 0.5;
        let cell_h = 58.0;

        let out_sub = if today.thinking_tokens > 0 {
            format!("思考 {}", format_compact_tokens(today.thinking_tokens))
        } else {
            "总输出 Token".to_string()
        };
        draw_metric_cell(
            frame.canvas,
            Rect::new(grid_x, grid_y, cell_w, cell_h),
            "输出",
            &format_compact_tokens(today.output_tokens),
            None,
            &out_sub,
            theme.text_muted,
            &theme,
        );

        let hit_pct = (today.cache_hit_rate * 100.0).clamp(0.0, 100.0);
        let in_sub = format!(
            "缓存 {} · {:.0}%",
            format_compact_tokens(today.cached_input_tokens),
            hit_pct
        );
        let in_sub_col = if hit_pct >= 70.0 && today.input_tokens > 0 {
            theme.green
        } else {
            theme.text_muted
        };
        draw_metric_cell(
            frame.canvas,
            Rect::new(grid_x + cell_w + col_gap, grid_y, cell_w, cell_h),
            "输入",
            &format_compact_tokens(today.input_tokens),
            None,
            &in_sub,
            in_sub_col,
            &theme,
        );

        let req_sub = if today.tool_calls > 0 {
            if today.tool_failures > 0 {
                format!(
                    "工具 {} · 失败 {}",
                    format_commas(today.tool_calls),
                    today.tool_failures
                )
            } else {
                format!("工具调用 {}", format_commas(today.tool_calls))
            }
        } else {
            "已完成请求".to_string()
        };
        draw_metric_cell(
            frame.canvas,
            Rect::new(grid_x, grid_y + cell_h + row_gap, cell_w, cell_h),
            "请求数",
            &format_commas(today.requests),
            None,
            &req_sub,
            theme.text_muted,
            &theme,
        );

        let avg_sub = if today.avg_ttft_ms > 0.0 {
            if today.avg_ttft_ms >= 1000.0 {
                format!("均首字 {:.1}s", today.avg_ttft_ms / 1000.0)
            } else {
                format!("均首字 {:.0}ms", today.avg_ttft_ms)
            }
        } else {
            "端到端均速".to_string()
        };
        draw_metric_cell(
            frame.canvas,
            Rect::new(
                grid_x + cell_w + col_gap,
                grid_y + cell_h + row_gap,
                cell_w,
                cell_h,
            ),
            "平均速度",
            &format_speed_number(today.avg_tok_s),
            Some("tok/s"),
            &avg_sub,
            theme.text_muted,
            &theme,
        );

        // 底部两条无硬描边轻磨砂汇总条（34 DIP 高，圆角 8 DIP）
        let mut bar_y = grid_y + cell_h * 2.0 + row_gap + 12.0;
        let peak_num = if today.day_peak_tok_s > 0.05 {
            format_speed(today.day_peak_tok_s)
        } else {
            "0 tok/s".to_string()
        };
        let peak_time = if today.day_peak_tok_s > 0.05 {
            today.day_peak_time_hhmm.as_deref()
        } else {
            None
        };
        draw_summary_strip(
            frame.canvas,
            Rect::new(grid_x, bar_y, rect.w, 34.0),
            "今日峰值",
            &peak_num,
            peak_time,
            today.day_peak_tok_s <= 0.05,
            &theme,
        );

        if snap.show_cost {
            bar_y += 41.0;
            let cost_val = format_cost_label(today.cost_usd, today.unpriced_requests);
            draw_summary_strip(
                frame.canvas,
                Rect::new(grid_x, bar_y, rect.w, 34.0),
                "今日费用 API 等值",
                &cost_val,
                None,
                false,
                &theme,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_metric_cell(
        c: &Canvas<'_>,
        rect: Rect,
        title: &str,
        value: &str,
        unit: Option<&str>,
        sub: &str,
        sub_color: Color,
        theme: &Theme,
    ) {
        c.text(
            title,
            Rect::new(rect.x, rect.y, rect.w, 15.0),
            11.5,
            false,
            Align::Left,
            theme.text_secondary,
        );
        if let Some(u) = unit {
            let val_w = (c.measure_text_width(value, 22.5, true) * 1.06 + 2.0)
                .clamp(16.0, (rect.w - 42.0).max(40.0));
            c.text_weighted(
                value,
                Rect::new(rect.x, rect.y + 15.0, val_w, 28.0),
                22.5,
                700,
                Align::Left,
                theme.text_primary,
            );
            c.text(
                u,
                Rect::new(rect.x + val_w + 4.0, rect.y + 23.0, 40.0, 18.0),
                12.5,
                false,
                Align::Left,
                theme.text_secondary,
            );
        } else {
            c.text_weighted(
                value,
                Rect::new(rect.x, rect.y + 15.0, rect.w, 28.0),
                22.5,
                700,
                Align::Left,
                theme.text_primary,
            );
        }
        c.text(
            sub,
            Rect::new(rect.x, rect.y + 44.0, rect.w, 14.0),
            11.0,
            false,
            Align::Left,
            sub_color,
        );
    }

    fn draw_summary_strip(
        c: &Canvas<'_>,
        rect: Rect,
        label: &str,
        value: &str,
        time_hint: Option<&str>,
        muted_value: bool,
        theme: &Theme,
    ) {
        let bg = if theme.dark {
            rgba(0xFFFFFF, 0.055)
        } else {
            rgba(0x000000, 0.038)
        };
        c.fill_round_rect(rect, 8.0, bg);
        c.text(
            label,
            Rect::new(rect.x + 12.0, rect.y, 136.0, rect.h),
            12.0,
            false,
            Align::Left,
            theme.text_secondary,
        );

        let val_col = if muted_value {
            theme.text_muted
        } else {
            theme.text_primary
        };
        let right_edge = rect.right() - 12.0;
        if let Some(hhmm) = time_hint.filter(|s| !s.is_empty()) {
            let tw = (c.measure_text_width(hhmm, 11.5, false) + 2.0).clamp(32.0, 56.0);
            c.text(
                hhmm,
                Rect::new(right_edge - tw, rect.y + 0.5, tw, rect.h),
                11.5,
                false,
                Align::Right,
                theme.text_muted,
            );
            let val_right = right_edge - tw - 7.0;
            let val_x = rect.x + 146.0;
            let val_w = (val_right - val_x).max(40.0);
            c.text_weighted(
                value,
                Rect::new(val_x, rect.y, val_w, rect.h),
                13.5,
                650,
                Align::Right,
                val_col,
            );
        } else {
            let val_x = rect.x + 146.0;
            let val_w = (right_edge - val_x).max(40.0);
            c.text_weighted(
                value,
                Rect::new(val_x, rect.y, val_w, rect.h),
                13.5,
                650,
                Align::Right,
                val_col,
            );
        }
    }

    // ========================================================================
    // Agent 性能详情非抢焦点 Acrylic 悬浮侧卡（鼠标悬停 Agent 行弹出）
    // ========================================================================

    /// 绘制 Agent 性能详情悬浮卡，返回实际内容高度（DIP）。
    pub fn paint_perf_hover_card(
        frame: &mut PopupFrame<'_>,
        node: &LiveAgentNode,
        detail: &AgentPerfDetail,
    ) -> f32 {
        let theme = frame.theme;
        let w = frame.width;
        let pad = 12.0;
        let inner_w = (w - pad * 2.0).max(220.0);
        let mut y = 12.0;

        // 1. 顶部标题区：Agent 名称 + 模型·努力度徽章 + 上下文副行
        let badge_info =
            format_model_effort_badge(&detail.full_model, node.effort.as_deref(), theme.dark).map(
                |(lbl, bg, fg)| {
                    let bw = (frame.canvas.measure_text_width(&lbl, 9.5, true).ceil() + 12.0)
                        .clamp(34.0, 96.0);
                    (lbl, bg, fg, bw)
                },
            );
        let badge_w = badge_info.as_ref().map(|(_, _, _, bw)| bw + 6.0).unwrap_or(0.0);
        frame.canvas.text(
            &node.display_name,
            Rect::new(pad, y, (inner_w - badge_w).max(80.0), 20.0),
            13.0,
            true,
            Align::Left,
            theme.text_primary,
        );
        if let Some((lbl, bg, fg, bw)) = badge_info {
            frame.canvas.badge(
                &lbl,
                Rect::new(pad + inner_w - bw, y + 2.0, bw, 16.5),
                rgba(bg, if theme.dark { 0.24 } else { 0.14 }),
                rgb(fg),
                9.5,
            );
        }
        y += 20.0;

        let ctx_line = format!(
            "{} · {} · {} ({} 次)",
            detail.host_name, detail.source_name, detail.window_label, detail.timed_requests
        );
        frame.canvas.text(
            &ctx_line,
            Rect::new(pad, y, inner_w, 15.0),
            10.0,
            false,
            Align::Left,
            theme.text_muted,
        );
        y += 20.0;

        // 2. 总分 Hero 卡片 + 评价摘要行 + 对数圆点标尺（500 / 1000 / 2000 / 4000）
        let hero_h = 98.0;
        let hero_r = Rect::new(pad, y, inner_w, hero_h);
        let score_col = rgb(perf_score_color_hex(detail.total_score, theme.dark));
        draw_frosted_card(
            frame.canvas,
            hero_r,
            &theme,
            Some(with_alpha(score_col, if theme.dark { 0.06 } else { 0.04 })),
        );

        let score_str = format_commas(detail.total_score as u64);
        let score_w = (frame
            .canvas
            .context()
            .measure_mono_width(&score_str, 26.0, true)
            .ceil()
            + 4.0)
            .clamp(36.0, 118.0);
        frame.canvas.text_mono(
            &score_str,
            Rect::new(hero_r.x + 12.0, hero_r.y + 8.0, score_w, 30.0),
            26.0,
            true,
            Align::Left,
            score_col,
        );
        if detail.preliminary {
            // 初步评分虚线下划线 + 「初步」圆角胶囊
            frame.canvas.dashed_line(
                hero_r.x + 12.0,
                hero_r.y + 38.0,
                hero_r.x + 12.0 + (score_w - 4.0).max(24.0),
                hero_r.y + 38.0,
                with_alpha(theme.amber, 0.85),
                1.2,
            );
            frame.canvas.badge(
                "初步",
                Rect::new(hero_r.x + 12.0 + score_w + 4.0, hero_r.y + 14.0, 34.0, 17.0),
                with_alpha(theme.amber, if theme.dark { 0.22 } else { 0.14 }),
                theme.amber,
                9.5,
            );
        }

        // 右上角：比平常 ±X% 胶囊
        if let Some(pct) = detail.vs_usual_pct {
            let txt = format_vs_usual(pct);
            let pw = (frame.canvas.measure_text_width(&txt, 9.5, true).ceil() + 12.0).clamp(54.0, 100.0);
            let pcol = if pct >= 0 { theme.green } else { theme.amber };
            frame.canvas.badge(
                &txt,
                Rect::new(hero_r.right() - 10.0 - pw, hero_r.y + 14.0, pw, 17.5),
                with_alpha(pcol, if theme.dark { 0.20 } else { 0.13 }),
                pcol,
                9.5,
            );
        }

        // 评价摘要行（1:1 原版文案：`极快 · 参考水平的 X.XX 倍 · 最慢的一环：...`）
        let summary_line = if !detail.slowest_dim.is_empty() {
            format!(
                "{} · 参考水平的 {:.2} 倍 · 最慢的一环：{}",
                if detail.verdict.is_empty() { "正常" } else { &detail.verdict },
                detail.multiplier,
                detail.slowest_dim
            )
        } else {
            format!(
                "{} · 参考水平的 {:.2} 倍",
                if detail.verdict.is_empty() { "正常" } else { &detail.verdict },
                detail.multiplier
            )
        };
        frame.canvas.text(
            &summary_line,
            Rect::new(hero_r.x + 12.0, hero_r.y + 43.0, hero_r.w - 24.0, 16.0),
            10.5,
            false,
            Align::Left,
            theme.text_secondary,
        );

        // 对数圆点标尺（250..=4000 映射：500@25% / 1000@50% / 2000@75% / 4000@100%）
        let ruler_x = hero_r.x + 14.0;
        let ruler_w = hero_r.w - 28.0;
        let ruler_y = hero_r.y + 67.0;
        let bar_h = 4.0;
        frame
            .canvas
            .fill_round_rect(Rect::new(ruler_x, ruler_y, ruler_w, bar_h), 2.0, theme.track_bg);
        let pos = log_ruler_pos(detail.total_score);
        if pos > 0.005 {
            let fill_w = (ruler_w * pos).max(4.0);
            frame.canvas.fill_round_rect(
                Rect::new(ruler_x, ruler_y, fill_w, bar_h),
                2.0,
                with_alpha(score_col, 0.85),
            );
        }

        // 标尺锚点刻度与标签：500 / 1000 / 2000 / 4000
        let anchors: [(f32, &str, bool); 4] = [
            (0.25, "500", false),
            (0.50, "1000", true),
            (0.75, "2000", false),
            (1.00, "4000", false),
        ];
        for (frac, lbl, is_ref) in anchors {
            let tx = ruler_x + ruler_w * frac;
            let tick_h = if is_ref { 6.5 } else { 4.0 };
            frame.canvas.line(
                tx,
                ruler_y - 1.5,
                tx,
                ruler_y + bar_h + tick_h * 0.45,
                if is_ref {
                    with_alpha(theme.text_secondary, 0.55)
                } else {
                    theme.divider
                },
                if is_ref { 1.2 } else { 1.0 },
            );
            let align = if frac >= 0.99 {
                Align::Right
            } else {
                Align::Center
            };
            let lx = if frac >= 0.99 { tx - 32.0 } else { tx - 16.0 };
            frame.canvas.text_mono(
                lbl,
                Rect::new(lx, ruler_y + 7.5, 32.0, 12.0),
                9.0,
                is_ref,
                align,
                if is_ref {
                    theme.text_secondary
                } else {
                    theme.text_muted
                },
            );
        }

        // 当前总分发光圆点指示器
        let dot_x = ruler_x + ruler_w * pos;
        let dot_cy = ruler_y + bar_h * 0.5;
        frame
            .canvas
            .fill_circle(dot_x, dot_cy, 6.2, with_alpha(score_col, 0.24));
        frame.canvas.fill_circle(dot_x, dot_cy, 3.6, score_col);
        frame
            .canvas
            .fill_circle(dot_x, dot_cy, 1.5, rgba(0xFFFFFF, 0.90));

        y += hero_h + 8.0;

        // 3. 「速度」分组卡片（1:1 原版 3 项：输出吞吐 / 首段延迟 P50 / 思考速度，无虚拟小计总分）
        if !detail.speed_metrics.is_empty() {
            let h = draw_perf_group_card(
                frame.canvas,
                Rect::new(pad, y, inner_w, 0.0),
                "速度",
                &detail.speed_metrics,
                &theme,
            );
            y += h + 8.0;
        }

        // 4. 「效率」分组卡片（1:1 原版 4 项：行动节奏 / 工具耗时 / 工具成功率 / 缓存命中，无虚拟小计总分）
        if !detail.efficiency_metrics.is_empty() {
            let h = draw_perf_group_card(
                frame.canvas,
                Rect::new(pad, y, inner_w, 0.0),
                "效率",
                &detail.efficiency_metrics,
                &theme,
            );
            y += h + 8.0;
        }

        // 5. 底部简洁参考基准提示条
        let foot_h = 24.0;
        let foot_r = Rect::new(pad, y, inner_w, foot_h);
        let foot_bg = if theme.dark {
            rgba(0xFFFFFF, 0.045)
        } else {
            rgba(0x000000, 0.032)
        };
        frame.canvas.fill_round_rect(foot_r, 8.0, foot_bg);
        frame.canvas.text(
            "1000 = 参考水平",
            Rect::new(foot_r.x + 10.0, foot_r.y, 120.0, foot_h),
            10.0,
            false,
            Align::Left,
            theme.text_muted,
        );
        frame.canvas.text(
            &detail.window_label,
            Rect::new(foot_r.x + 126.0, foot_r.y, foot_r.w - 136.0, foot_h),
            10.0,
            false,
            Align::Right,
            theme.text_muted,
        );

        y + foot_h + 10.0
    }

    fn draw_perf_group_card(
        c: &Canvas<'_>,
        rect_stub: Rect,
        title: &str,
        metrics: &[PerfMetricItem],
        theme: &Theme,
    ) -> f32 {
        let header_h = 26.0;
        let mut total_h = header_h + 6.0;
        for m in metrics {
            let status = perf_item_status(m);
            total_h += match status {
                PerfItemStatus::Recorded => {
                    if m.note.is_empty() {
                        28.0
                    } else {
                        39.0
                    }
                }
                PerfItemStatus::NotRecorded | PerfItemStatus::FewSamples => {
                    if m.note.is_empty() {
                        21.0
                    } else {
                        33.0
                    }
                }
            };
        }
        let rect = Rect::new(rect_stub.x, rect_stub.y, rect_stub.w, total_h);
        draw_frosted_card(c, rect, theme, None);

        // 分组标题（清爽对齐原版，不显示虚拟小计总分）
        c.text(
            title,
            Rect::new(rect.x + 11.0, rect.y + 5.0, 90.0, 17.0),
            11.0,
            true,
            Align::Left,
            theme.text_secondary,
        );
        c.line(
            rect.x + 11.0,
            rect.y + 24.0,
            rect.right() - 11.0,
            rect.y + 24.0,
            theme.divider,
            1.0,
        );

        let mut ry = rect.y + 28.0;
        let bx = rect.x + 11.0;
        let bw = rect.w - 22.0;

        for m in metrics {
            let status = perf_item_status(m);
            match status {
                PerfItemStatus::Recorded => {
                    let sc = m.score.unwrap_or(0);
                    let sc_text = format_commas(sc as u64);
                    let sc_col = rgb(perf_score_color_hex(sc, theme.dark));

                    c.text(
                        &m.label,
                        Rect::new(bx, ry, 108.0, 16.0),
                        11.0,
                        false,
                        Align::Left,
                        theme.text_primary,
                    );
                    c.text_mono(
                        &sc_text,
                        Rect::new(rect.right() - 56.0, ry, 45.0, 16.0),
                        10.5,
                        true,
                        Align::Right,
                        sc_col,
                    );
                    c.text_mono(
                        &m.value_text,
                        Rect::new(bx + 104.0, ry, bw - 154.0, 16.0),
                        10.5,
                        false,
                        Align::Right,
                        theme.text_secondary,
                    );

                    // 水平进度条（带 50% = 1000 参考刻度竖线）
                    let bar_r = Rect::new(bx, ry + 18.0, bw, 4.5);
                    c.progress_bar(bar_r, log_ruler_pos(sc), sc_col, theme.track_bg);
                    let ref_x = bar_r.x + bar_r.w * 0.5;
                    c.line(
                        ref_x,
                        bar_r.y - 1.0,
                        ref_x,
                        bar_r.bottom() + 1.0,
                        with_alpha(theme.text_secondary, 0.35),
                        1.0,
                    );

                    if !m.note.is_empty() {
                        c.text(
                            &m.note,
                            Rect::new(bx, ry + 24.5, bw, 13.0),
                            9.0,
                            false,
                            Align::Left,
                            theme.text_muted,
                        );
                        ry += 39.0;
                    } else {
                        ry += 28.0;
                    }
                }
                PerfItemStatus::NotRecorded | PerfItemStatus::FewSamples => {
                    // 1:1 原版「不记录」/「样本不足」行：左维度名 | 右 灰字「不记录」 + 5 颗极淡灰点 ••••• + 「–」
                    c.text(
                        &m.label,
                        Rect::new(bx, ry, 110.0, 16.0),
                        11.0,
                        false,
                        Align::Left,
                        theme.text_secondary,
                    );
                    let dash_w = 18.0;
                    let dash_x = rect.right() - 11.0 - dash_w;
                    c.text(
                        "–",
                        Rect::new(dash_x, ry, dash_w, 16.0),
                        11.0,
                        false,
                        Align::Right,
                        theme.text_muted,
                    );
                    // 5 颗极淡灰点 `•••••`
                    let dot_spacing = 4.4;
                    let dots_right = dash_x - 6.0;
                    let dots_left = dots_right - 4.0 * dot_spacing;
                    let dot_cy = ry + 8.5;
                    let dot_col = with_alpha(theme.text_muted, if theme.dark { 0.30 } else { 0.26 });
                    for k in 0..5 {
                        c.fill_circle(dots_left + k as f32 * dot_spacing, dot_cy, 1.15, dot_col);
                    }
                    let val_txt = if status == PerfItemStatus::NotRecorded {
                        "不记录"
                    } else if m.value_text.is_empty() {
                        "样本不足"
                    } else {
                        m.value_text.as_str()
                    };
                    let val_right = dots_left - 8.0;
                    let val_x = bx + 108.0;
                    let val_w = (val_right - val_x).max(40.0);
                    c.text(
                        val_txt,
                        Rect::new(val_x, ry + 0.5, val_w, 15.0),
                        10.5,
                        false,
                        Align::Right,
                        theme.text_muted,
                    );

                    if !m.note.is_empty() {
                        c.text(
                            &m.note,
                            Rect::new(bx, ry + 17.0, bw, 13.5),
                            9.2,
                            false,
                            Align::Left,
                            with_alpha(theme.text_muted, 0.88),
                        );
                        ry += 33.0;
                    } else {
                        ry += 21.0;
                    }
                }
            }
        }
        total_h
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_speed::metrics::{ChartPoint, MetricsConfig, MetricsEngine};
    use agent_speed::source::SpeedTier;

    fn sample_snapshot() -> DashboardSnapshot {
        let engine = MetricsEngine::new(MetricsConfig::default());
        let mut snap = engine.snapshot(1_700_000_000_000);
        snap.live_tok_s = 321.4;
        snap.estimated_live_tok_s = 321.4;
        snap.tier = SpeedTier::from_speed(321.4, 2000.0);
        snap.generating_count = 2;
        snap.active_tools = 1;
        snap.today.day_peak_tok_s = 1460.0;
        snap.today.day_peak_time_hhmm = Some("09:21".to_string());
        snap.chart_points = vec![
            ChartPoint {
                epoch_sec: 100,
                solid_tok_s: 120.0,
                estimated_tok_s: 120.0,
                is_estimated_tail: false,
            },
            ChartPoint {
                epoch_sec: 101,
                solid_tok_s: 260.0,
                estimated_tok_s: 260.0,
                is_estimated_tail: false,
            },
            ChartPoint {
                epoch_sec: 102,
                solid_tok_s: 260.0,
                estimated_tok_s: 321.4,
                is_estimated_tail: true,
            },
        ];
        snap
    }

    #[test]
    fn capsule_view_reflects_speed_tier_and_idle() {
        let snap = sample_snapshot();
        let v = compute_capsule_view(&snap);
        assert_eq!(v.text, "321");
        assert_eq!(v.sub_text, "tok/s");
        assert_eq!(v.dot_rgb, None);
        assert_eq!(v.ring_rgb, snap.tier.color_rgb);
        assert!((v.ring_ratio - dial_arc_ratio(321.4, 2000.0)).abs() < 1e-4);
        assert!(v.highlight_bg_rgb.is_none());

        let mut idle = snap;
        idle.live_tok_s = 0.0;
        idle.estimated_live_tok_s = 0.0;
        idle.generating_count = 0;
        idle.tier = SpeedTier::from_speed(0.0, 2000.0);
        let iv = compute_capsule_view(&idle);
        assert_eq!(iv.text, "0");
        assert_eq!(iv.dot_rgb, None);
        assert_eq!(iv.ring_ratio, 0.0);
        assert_eq!(iv.ring_rgb, 0x6B7280);
    }

    #[test]
    fn formatting_helpers_cover_commas_cost_and_peak() {
        assert_eq!(format_commas(999), "999");
        assert_eq!(format_commas(1668), "1,668");
        assert_eq!(format_commas(1_234_567), "1,234,567");
        assert_eq!(format_cost_label(40.96, 0), "US$40.96");
        assert_eq!(format_cost_label(40.96, 3), "≥US$40.96");
        assert_eq!(format_cost_label(0.0, 5), "未定价");
        assert_eq!(
            format_peak_banner(1460.0, Some("09:21")),
            "1.46k tok/s · 09:21"
        );
        assert_eq!(
            format_host_mid(172_000, 18, 13.4, 0, true),
            "172.00k · US$13.40"
        );
        assert_eq!(effort_badge_colors("high", true).0, 0x389BFF);
        assert_eq!(effort_signal_level("off"), Some(0));
        assert_eq!(effort_signal_level("low"), Some(1));
        assert_eq!(effort_signal_level("medium"), Some(2));
        assert_eq!(effort_signal_level("high"), Some(3));
        assert_eq!(effort_signal_level("xhigh"), Some(4));
        assert_eq!(effort_signal_level("max"), Some(5));
        assert_eq!(effort_signal_level("unknown"), None);
        assert_eq!(
            format_model_effort_badge("gemini-4-neon-xhigh", Some("xhigh"), false)
                .map(|(s, _, _)| s),
            Some("Neon·xhigh".to_string())
        );
        assert_eq!(
            format_model_effort_badge("gemini-helium-high", Some("high"), true).map(|(s, _, _)| s),
            Some("Helium·high".to_string())
        );
        assert_eq!(
            format_model_effort_badge("claude-opus-5-5-high", None, false).map(|(s, _, _)| s),
            Some("Opus".to_string())
        );
        assert_eq!(
            format_model_effort_badge("unknown", Some("high"), false).map(|(s, _, _)| s),
            Some("high".to_string())
        );
        assert_eq!(host_status_badge(&HostConnectionState::Connected), None);
        assert_eq!(
            host_status_badge(&HostConnectionState::Offline {
                last_error: "timeout".into()
            }),
            Some("离线")
        );
    }

    #[test]
    fn flatten_agent_tree_preserves_swarm_depth() {
        use agent_speed::source::AgentPhase;
        let child = LiveAgentNode {
            id: "w1".into(),
            parent_id: Some("root".into()),
            root_id: Some("root".into()),
            source_id: "antigravity".into(),
            host: "local".into(),
            display_name: "worker-1".into(),
            role: Some("worker".into()),
            model: "gemini-helium-high".into(),
            effort: Some("high".into()),
            phase: AgentPhase::Generating,
            in_flight_start_ms: Some(900),
            last_line_ms: Some(1000),
            is_generating: true,
            generating_count: 1,
            active_tools: 0,
            active_tool_names: vec![],
            live_tok_s: 110.0,
            avg_tok_s: 95.0,
            today_output_tokens: 12000,
            today_input_tokens: 50000,
            today_cached_tokens: 40000,
            today_requests: 5,
            today_tool_calls: 2,
            today_tool_failures: 0,
            score: 1668,
            perf_detail: None,
            last_active_ms: 1000,
            children: vec![],
        };
        let root = LiveAgentNode {
            id: "root".into(),
            parent_id: None,
            root_id: None,
            display_name: "主对话".into(),
            children: vec![child],
            ..LiveAgentNode {
                id: String::new(),
                parent_id: None,
                root_id: None,
                source_id: "antigravity".into(),
                host: "local".into(),
                display_name: String::new(),
                role: None,
                model: "gemini-4-neon-high".into(),
                effort: Some("high".into()),
                phase: AgentPhase::Idle,
                in_flight_start_ms: None,
                last_line_ms: Some(1000),
                is_generating: false,
                generating_count: 0,
                active_tools: 0,
                active_tool_names: vec![],
                live_tok_s: 40.0,
                avg_tok_s: 60.0,
                today_output_tokens: 30000,
                today_input_tokens: 100000,
                today_cached_tokens: 80000,
                today_requests: 10,
                today_tool_calls: 5,
                today_tool_failures: 0,
                score: 1500,
                perf_detail: None,
                last_active_ms: 1000,
                children: vec![],
            }
        };

        let roots = [root];
        let flat = flatten_agent_tree(&roots);
        assert_eq!(flat.len(), 2);
        assert_eq!(flat[0].depth, 0);
        assert_eq!(flat[0].node.display_name, "主对话");
        assert_eq!(flat[1].depth, 1);
        assert_eq!(flat[1].node.display_name, "worker-1");
        assert!(flat[1].is_last_sibling);
        assert_eq!(
            find_agent_by_id(&roots, "w1").map(|n| n.display_name.as_str()),
            Some("worker-1")
        );
        assert!(find_agent_by_id(&roots, "missing").is_none());
    }

    #[test]
    fn extract_sparkline_series_splits_solid_and_tail() {
        let snap = sample_snapshot();
        let (solid, tail, y_max, has_est) = extract_sparkline_series(&snap);
        assert_eq!(solid.len(), 2);
        assert_eq!(tail.len(), 1);
        assert!(has_est);
        assert!((y_max - 2000.0).abs() < 1.0);

        let (measured, total_with_est, est_from, live_ymax, live_has_est) =
            extract_live_sparkline_series(&snap);
        assert_eq!(measured.len(), 3);
        assert_eq!(total_with_est.len(), 3);
        assert_eq!(est_from, Some(2));
        assert!(live_has_est);
        assert!(live_ymax >= 1460.0);
    }

    #[test]
    fn animation_phase_scales_with_speed_and_stops_when_idle() {
        let mut snap = sample_snapshot();
        assert!(should_animate(&snap));

        let mut st_slow = PanelUiState::default();
        let mut st_fast = PanelUiState::default();
        st_slow.advance_animation(0.033, 60.0, 2000.0);
        st_fast.advance_animation(0.033, 1200.0, 2000.0);
        assert!(st_slow.anim_phase > 0.0);
        assert!(st_fast.anim_phase > st_slow.anim_phase);

        // 验证非线性 powf(0.45) 36 格刻度映射（与 draw_tachometer_dial 精确一致）
        assert_eq!((dial_arc_ratio(99.0, 2000.0) * 36.0).round() as u32, 9);
        assert_eq!((dial_arc_ratio(152.0, 2000.0) * 36.0).round() as u32, 11);
        assert_eq!((dial_arc_ratio(321.0, 2000.0) * 36.0).round() as u32, 16);
        assert_eq!((dial_arc_ratio(571.0, 2000.0) * 36.0).ceil() as u32, 21);
        assert_eq!((dial_arc_ratio(2000.0, 2000.0) * 36.0).round() as u32, 36);

        // 验证指数阻尼插值 + 300ms 换档防抖 + 350ms 交叉淡入淡出
        let mut damp = PanelUiState::default();
        damp.ensure_display_initialized(321.0, 2000.0);
        assert_eq!(damp.active_vehicle_id, "bulletTrain");
        damp.advance_animation(0.033, 571.0, 2000.0);
        assert!(damp.display_tps > 321.0 && damp.display_tps < 571.0);
        assert!(damp.is_settling(571.0));
        for _ in 0..45 {
            damp.advance_animation(0.033, 571.0, 2000.0);
        }
        assert!((damp.display_tps - 571.0).abs() < 0.5);
        assert_eq!(damp.active_vehicle_id, "maglev");
        assert!(!damp.is_settling(571.0));
        assert!(damp.stand < 0.01);

        // 验证 idle ↔ walk 站立过渡 (`HeroStage.cs` exp(-dt/0.18)) 顺滑归位至 stand = 1.0
        for _ in 0..120 {
            damp.advance_animation(0.016, 0.0, 2000.0);
        }
        assert_eq!(damp.active_vehicle_id, "idle");
        assert!((damp.stand - 1.0).abs() < 0.01);
        assert!(!damp.is_settling(0.0));

        snap.live_tok_s = 0.0;
        snap.estimated_live_tok_s = 0.0;
        snap.generating_count = 0;
        assert!(!should_animate(&snap));
    }

    #[test]
    fn perf_hover_card_ruler_and_helpers_match_anchors() {
        assert!((log_ruler_pos(500) - 0.25).abs() < 1e-4);
        assert!((log_ruler_pos(1000) - 0.50).abs() < 1e-4);
        assert!((log_ruler_pos(2000) - 0.75).abs() < 1e-4);
        assert!((log_ruler_pos(4000) - 1.00).abs() < 1e-4);
        assert!((log_ruler_pos(0) - 0.0).abs() < 1e-4);
        assert_eq!(format_vs_usual(4), "比平常 +4%");
        assert_eq!(format_vs_usual(-12), "比平常 -12%");
        assert_eq!(perf_score_color_hex(2156, false), 0x9333EA);
        assert_eq!(perf_score_color_hex(1250, true), 0x34D399);
    }

    #[test]
    fn comet_phase_is_strictly_monotonic_under_speed_fluctuations() {
        let mut st = PanelUiState::default();
        st.anim_time = 240.0;
        st.ensure_display_initialized(130.0, 2000.0);
        let speeds = [130.0, 155.0, 110.0, 148.0, 95.0, 180.0, 125.0, 132.0];
        let mut prev = st.comet_deg;
        for step in 0..80 {
            let tgt = speeds[step % speeds.len()];
            st.advance_animation(1.0 / 60.0, tgt, 2000.0);
            let delta = (st.comet_deg - prev).rem_euclid(360.0);
            assert!(
                delta > 0.5 && delta < 6.0,
                "comet_deg jumped abnormally: prev={prev} next={} delta={delta}",
                st.comet_deg
            );
            prev = st.comet_deg;
        }
    }
}
