# WinShun Rust Plugins

> Pure-Rust, zero-Qt native resident plugins and shared Direct2D / Acrylic / Win11 Taskbar SDK for [WinShun (Win顺)](https://github.com/LingCore/WinShun-plugins).

[![Rust](https://img.shields.io/badge/Rust-2021-orange.svg)](https://www.rust-lang.org/)
[![Platform](https://img.shields.io/badge/Windows-11%2024H2%2F26H2-0078D4.svg)](#)
[![Zero Qt](https://img.shields.io/badge/GUI-Pure%20Direct2D%20%2B%20Acrylic-34C759.svg)](#)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](./LICENSE)

一套面向 **WinShun (Win顺)** 的**纯 Rust、零 Qt 依赖**原生常驻插件套件，包含可复用的 Win11 原生任务栏胶囊 / Acrylic 亚克力弹窗共享工具库 **`ws-plugin-kit`**、两款生产级插件 **`libo0118.agent-speed`** 与 **`libo0118.cpe-traffic`**，以及配套的 Linux `inotify` 零轮询省流远程探针 **`agent-speed-probe`**。

---

## 实机效果展示

### 1. Windows 11 原生任务栏嵌入式双胶囊
自动紧贴系统托盘左侧（支持多胶囊确定性避让、PerMonitorV2 高 DPI、`SystemUsesLightTheme` 深浅色自适应、Explorer 重启自动重挂；离开目标局域网时 `cpe-traffic` 自动彻底隐藏归零占位）：

![Windows 11 任务栏双胶囊](docs/images/taskbar-capsules.png)

### 2. Agent 速率监控 (`libo0118.agent-speed`)

| 3D 珍珠白 Hero 表盘与双层实时曲线 | 完整 Acrylic 监控面板与无框「今天」大字统计 | 方案 A 1:1 七项性能评分悬浮侧卡 |
| :---: | :---: | :---: |
| ![Hero 表盘与实时曲线](docs/images/agent-speed-hero.png) | ![Agent 速率完整面板](docs/images/agent-speed-panel.png) | ![性能详情悬浮侧卡](docs/images/agent-speed-hover-card.png) |

- **14 档官方 MIT SVG 矢量车标 + 2-Bone IK 动画**：36 格平头扇形彩虹 LED 刻度、旋转彗星尾迹、350ms 档位交叉淡入淡出、双骨逆向运动学（IK）步行与骑行蹬踏骨骼；**严格仅在弹窗可见且活跃期以 30 FPS 渲染，关窗即停表 0% CPU**。
- **精准实时速率与多主机聚合**：3.0s 连续滑动窗口 + 本机 `ReadDirectoryChangesW` 事件驱动 + 远端 Linux `inotify` 增量推送（`live_delta` + SSH 压缩），支持 Swarm 父子 Agent 树、5 柱努力度胶囊、今日峰值与基于权威 `prices-schema-2.json` 的 API 等值费用统计。
- **可扩展多源架构**：基于 `AgentSource` trait 设计，首版内置 Antigravity 数据源，扩展 Claude Code / Codex / DeepSeek 等仅需新增一个 trait 实现。

### 3. CPE 与路由器流量监控 (`libo0118.cpe-traffic`)

<p align="center">
  <img src="docs/images/cpe-traffic-overview.png" alt="CPE 与路由器流量监控面板" width="460" />
</p>

- **零子进程纯 WinHTTP 长轮询**：通过 `WINHTTP_ACCESS_TYPE_NO_PROXY` 直连路由器上运行的 `cpe-monitor` 服务，支持 `204 No Content` 省流量长轮询与跨线程 `WinHttpCloseHandle` 秒级中断；新短信验证码毫秒级弹出通知、胶囊高亮并可选自动复制，过期或手动复制后自动收起。
- **网段自动感知与按需采集**：通过 `NotifyIpInterfaceChange` + `GetIpForwardTable2` 实时监听目标局域网段（兼容主路由与旁路由网关），离开网段即刻隐藏胶囊并休眠零流量；路由器各主机与近 7 天流量仅在面板打开或 WinShun `cpe` 查询时按需拉取。

---

## 核心实测性能对比

在 Windows 11（175% DPI，高频并行多 Agent 活跃负载）下与原版 .NET / WPF 方案实测对比：

| 指标 | 原版桌面常驻方案 | **`libo0118.agent-speed` (纯 Rust)** | 优化幅度 |
| --- | :---: | :---: | :---: |
| **常驻 Commit 内存（闭窗）** | `~523 MB` | **`~25 MB`** | **↓ 95%** |
| **常驻线程数（闭窗）** | `114` | **`14`** | **↓ 88%** |
| **活跃期闭窗单核 CPU** | `3.44%` | **`1.48%`** | **↓ 57%** |
| **关窗动画停表 CPU** | — | **`0.00%` (0 FPS)** | 后台零耗电 |
| **远端 SSH 8 小时流量** | `~340 MB` | **`0.72 MB`**（静默 `41 B/20s`） | **省流 472×** |
| **远端监控进程 RSS / CPU** | `~70.5 MB` | **`20.1 MB` / `0.35%`** | **↓ 71% 内存** |
| **GPU / 驱动依赖** | DirectX / 硬件加速 | **纯软件 Direct2D (`CreateDCRenderTarget`)** | **零独立显卡唤醒与驱动加载** |
| **实时 `tok/s` 对齐精度（15s 1 Hz）** | 基准 | **`r(lag=0s) = 0.986` / `mean_ratio = 1.00×`** | 零滞后精准对齐 |

---

## Workspace 架构

```text
winshun-rust-plugins/
├── Cargo.toml                     # Workspace 配置（release: opt-level="s", lto=true, strip=true）
├── .cargo/config.toml             # x86_64-pc-windows-msvc 静态链接 CRT (+crt-static)
├── THIRD_PARTY_NOTICES.md         # 第三方 MIT 开源资产归属声明
├── docs/images/                   # 脱敏实机展示截图
└── crates/
    ├── ws-plugin-kit/             # 共享纯 Rust SDK（所有 WinShun 插件可复用）
    │   └── src/
    │       ├── rpc.rs             # WinShun JSON-RPC 2.0 协议层（UTF-8 无 BOM、原子写、Toast/Tool）
    │       ├── win32.rs           # 剪贴板、IPv4 网段路由监听、可取消 WinHTTP、深浅色与数据目录
    │       ├── d2d.rs             # 纯软件 Direct2D/DirectWrite 画布、3D 表盘、LED 环、双层曲线
    │       ├── svg.rs             # 轻量 SVG 路径解析器 + 2-Bone IK 骨骼与车标动效渲染
    │       ├── taskbar.rs         # Win11 Shell_TrayWnd 原生嵌入胶囊与多胶囊避让引擎
    │       └── popup.rs           # Win11 原生 Acrylic 圆角主弹窗与非抢焦点侧悬浮卡
    ├── agent-speed/               # libo0118.agent-speed（AI Agent 速率监控插件 + Linux 探针）
    │   ├── plugin.json            # WinShun 无 Qt 清单（命令: speed/tok/agy/速率）
    │   ├── assets/                # 内嵌 14 档 MIT 车辆 SVG、vehicles.json 与 prices-schema-2.json
    │   └── src/
    │       ├── main.rs            # Windows 常驻主程序 (AgentSpeedPlugin.exe)
    │       ├── bin/probe.rs       # Linux 原生 inotify 远程探针 (agent-speed-probe)
    │       ├── proto.rs           # 零依赖只读 Protobuf Wire 解码器
    │       ├── source.rs          # 可扩展 AgentSource trait 与 14 档速率模型
    │       ├── sources/           # Antigravity 本机 + 远程 SSH/inotify 增量采集实现
    │       ├── metrics.rs         # 3.0s 滑动窗口、Swarm 建树与 1:1 方案 A 性能评分引擎
    │       ├── pricing.rs         # 权威价格表加载与 24h WinHTTP 异步同步
    │       └── ui.rs              # 任务栏胶囊、Hero 表盘、实时曲线、今日区与 7 项悬浮侧卡
    └── cpe-traffic/               # libo0118.cpe-traffic（5G CPE 与路由器流量监控插件）
        ├── plugin.json            # WinShun 无 Qt 清单（命令: cpe/流量/5g/路由, yzm/验证码/otp）
        └── src/
            ├── main.rs            # Windows 常驻主程序 (CpeTraffic.exe)
            ├── data.rs            # CPE 摘要/长轮询/短信模型与格式化工具
            ├── maofan.rs          # 路由器各主机流量纯 WinHTTP 采集（可选 SSH 兜底）
            ├── state.rs           # 配置热更新、OTP TTL 自动收起、原子持久化与查询构建
            └── ui.rs              # 任务栏胶囊与三标签 Acrylic 弹窗（概览 / 主机 / 短信）
```

---

## 构建、打包与安装

### 1. 环境准备（Linux 交叉编译 Windows 二进制）

```bash
# 安装 Windows MSVC target 与 cargo-xwin
rustup target add x86_64-pc-windows-msvc
cargo install cargo-xwin

# 运行全工作区跨平台单元测试（80+ 项）
cargo test --workspace
```

### 2. 编译 Windows Release 可执行文件

```bash
# 编译 Agent 速率监控插件
cargo xwin build --release --target x86_64-pc-windows-msvc --bin AgentSpeedPlugin

# 编译 CPE 与路由器流量监控插件
cargo xwin build --release --target x86_64-pc-windows-msvc --bin CpeTraffic
```

### 3. 打包 `.wsplugin` 并安装到 WinShun

`.wsplugin` 为标准 DEFLATE ZIP，根目录平铺可执行文件与清单（不含 `.pdb` 或临时文件）：

```bash
mkdir -p dist

# 打包 libo0118.agent-speed
zip -j dist/libo0118.agent-speed-0.1.0.wsplugin \
  target/x86_64-pc-windows-msvc/release/AgentSpeedPlugin.exe \
  crates/agent-speed/plugin.json \
  crates/agent-speed/README.md \
  crates/agent-speed/LICENSE \
  THIRD_PARTY_NOTICES.md

# 打包 libo0118.cpe-traffic
zip -j dist/libo0118.cpe-traffic-0.1.0.wsplugin \
  target/x86_64-pc-windows-msvc/release/CpeTraffic.exe \
  crates/cpe-traffic/plugin.json \
  crates/cpe-traffic/README.md \
  crates/cpe-traffic/LICENSE
```

在 Windows 上通过 WinShun CLI 安装并启用：

```powershell
ws --encoding utf8 plugin install .\dist\libo0118.agent-speed-0.1.0.wsplugin
ws --encoding utf8 plugin enable libo0118.agent-speed

ws --encoding utf8 plugin install .\dist\libo0118.cpe-traffic-0.1.0.wsplugin
ws --encoding utf8 plugin enable libo0118.cpe-traffic
```

### 4. 部署 Linux 远程省流探针 `agent-speed-probe`（可选）

如果需要同时监控远程 Linux 开发机上的 AI Agent 速率，先在远程 Linux 主机编译并安装 `agent-speed-probe`（无需常驻 systemd 服务，由插件按需经 SSH 拉起并在连接断开后 `<10ms` 自动退出）：

```bash
cargo build --release -p agent-speed --bin agent-speed-probe
install -Dm755 target/release/agent-speed-probe ~/.local/bin/agent-speed-probe
```

随后在 WinShun 的 **Agent 速率监控 → 设置** 中，将 `远程 SSH 主机` 填入你的免密 SSH 别名（如 `linux-dev`，多个主机用逗号分隔）即可自动接管。若远端未安装该探针，插件会自动回退至内置轻量只读 Python 探针。

---

## 隐私与安全设计

- **只读元数据解析**：`agent-speed` 严格以 `SQLITE_OPEN_READ_ONLY` 打开会话数据库，只读取时间戳、模型枚举、Token 计数与工具耗时，**绝不读取、存储或上传任何用户对话正文、提示词或密钥**。
- **零代理劫持与零子进程开销**：`ws-plugin-kit` 内置 WinHTTP 明确指定 `WINHTTP_ACCESS_TYPE_NO_PROXY`，避免本地代理工具劫持局域网流量；`cpe-traffic` 与 `agent-speed` 均免提权驱动、零 Qt 运行库依赖。

---

## 开源协议与致谢

- 本仓库原创代码基于 [MIT License](./LICENSE) 开源。
- 14 档车辆矢量 SVG、动画规格（`vehicles.json`）、模型价格表（`prices-schema-2.json`）及表盘/评分算法参考改编自 MIT 开源项目 [**zoefix/agent-speed**](https://github.com/zoefix/agent-speed)，详见 [THIRD_PARTY_NOTICES.md](./THIRD_PARTY_NOTICES.md)。
