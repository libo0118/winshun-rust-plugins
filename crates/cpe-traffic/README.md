# CPE 与路由器流量监控 (`libo0118.cpe-traffic`)

纯 Rust（无 Qt 依赖）WinShun 原生常驻插件，在目标局域网段（默认 `192.168.1.`，可在设置中自定义或留空常显）自动显示：

- **任务栏原生胶囊**：使用纯软件 Direct2D + DirectWrite 低内存渲染，显示 5G CPE 剩余流量、信号强度与新验证码高亮；离开目标网段自动隐藏并休眠零流量。
- **省流量长轮询**：通过纯 `WinHTTP`（明确绕过系统代理）订阅路由器上的 `cpe-monitor` 服务（默认 `http://192.168.1.1:8090`）的 `/api/widget/wait?since=<rev>&wait=45`（204 空闲零字节，新验证码毫秒级唤醒；退出或切网即时中断）。
- **按需路由器主机流量采集**：优先通过纯 `WinHTTP` 请求 `<cpeUrl>/api/widget/maofan`（零子进程）；仅当用户显式配置 `routerSsh` 且 HTTP 不可用时，才回退免密 `ssh.exe` 调用精简 `ucode` 快照（Windows 下 `CREATE_NO_WINDOW` 零黑框）。平时零执行，仅在面板打开或执行 WinShun `cpe` 查询时按需触发。
- **WinShun 命令**：
  - `cpe` / `流量` / `5g` / `路由`：查看套餐余量、路由器主机流量排行与快捷操作。
  - `yzm` / `验证码` / `otp`：快速检索并复制 CPE 收到的短信验证码。

## 打包内容

- `CpeTraffic.exe`
- `plugin.json`
- `README.md`
- `LICENSE`
