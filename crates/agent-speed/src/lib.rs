//! `agent-speed` 核心库（`libo0118.agent-speed`）。
//!
//! 采用可扩展的 [`source::AgentSource`] 抽象：首版内置并启用 Antigravity 源，
//! 后续新增 Claude Code / Codex / DeepSeek 等仅需实现 `AgentSource` 并注册到聚合引擎。

pub mod metrics;
pub mod pricing;
pub mod proto;
pub mod quota;
pub mod source;
pub mod sources;
