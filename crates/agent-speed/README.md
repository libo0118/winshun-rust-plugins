# Agent 速率监控 (`libo0118.agent-speed`)

纯 Rust、无 Qt 依赖的 WinShun 原生常驻插件，用于实时监控本机与远程 Linux 主机（如 `linux-dev`）上运行的 AI Agent Token 输出速率、Swarm 父子代理树、工具调用状态与今日 API 等值费用。

## 核心特性

- **可扩展多源架构 (`AgentSource` trait)**：首版内置并默认启用 Antigravity 数据源，后续扩展 Claude Code / Codex / DeepSeek 等仅需新增一个 `AgentSource` 实现；存在 ≥2 个活跃源时自动展示「来源」拆分栏。
- **高实时性与极低开销**：
  - 本机以 `ReadDirectoryChangesW` 监听会话目录变更，配合 `SQLITE_OPEN_READ_ONLY` + `busy_timeout=1500ms` 增量读取会话 `.db` / `-wal`，按 `f9.f7` `response_id` 跨 Fork 会话严格去重。
  - 远程 Linux 主机支持零轮询原生 Rust `inotify` 探针 `agent-speed-probe`（配合 `live_delta` 增量协议与 SSH 压缩，静默几乎零流量，断线自动退避重连，缺失时自动回退轻量只读 Python 探针）。
  - 纯软件 Direct2D 渲染，30 FPS 矢量动画严格仅在弹窗打开且活跃期运行，关窗即停表 0% CPU。
- **14 档官方 MIT SVG 车标与 1:1 性能评分**：
  - 3.0s 连续滑动速率窗口、3D 珍珠白/暗黑 Hero 表盘、36 格彩虹 LED 刻度、2-Bone IK 步行/骑行骨骼动效、双层实测/估算曲线与 1:1 七项性能悬浮侧卡。
  - 内置权威 `prices-schema-2.json` 并支持 24h 异步更新，退出秒级取消。
- **隐私安全**：严格只解析元数据、模型枚举与 Token/耗时统计，不读取或输出任何对话正文、提示词或密钥。

## 快捷命令

在 WinShun 中输入 `speed`、`tok`、`agy` 或 `速率` 即可查看实时统计：
- `Enter`：复制当前速率与今日汇总
- `Shift+Enter`：打开速率仪表盘面板
- `Ctrl+Enter`：立即刷新

## 远程主机配置

默认 `remoteHosts` 为空（仅监控本机）。在 WinShun 插件设置中填入免密 SSH 别名（如 `linux-dev`，多台以逗号分隔）即可自动启用远程监控；在远端安装 `~/.local/bin/agent-speed-probe` 可获得最低 CPU 与流量开销。

## 许可

MIT License（第三方 MIT 资产归属详见仓库根目录 `THIRD_PARTY_NOTICES.md`）。
