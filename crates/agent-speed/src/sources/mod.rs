//! 内置及可扩展的 AI Agent 数据源集合。
//!
//! 首版默认启用 [`antigravity::AntigravitySource`]；
//! 后续接入 Claude Code / Codex / DeepSeek 等只需在此模块新增实现 [`crate::source::AgentSource`] 的子模块。

pub mod antigravity;
