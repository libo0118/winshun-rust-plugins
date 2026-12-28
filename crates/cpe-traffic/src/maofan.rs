//! OpenWrt 路由器主机流量按需采集层。
//!
//! 优先通过 `ws_plugin_kit::win32::WinHttpClient` 请求 `<cpeUrl>/api/widget/maofan`
//! （100% 纯 WinHTTP 零子进程）；仅当 `routerSsh` 非空且 HTTP 不可用时，
//! 才回退通过免密 `ssh.exe`（Windows 下 `CREATE_NO_WINDOW = 0x08000000` 零黑框）
//! 调用路由器精简 `ucode` 快照。平时零执行，仅在面板打开或 WinShun `cpe` 查询时按需触发。

use std::cmp::Ordering;
use std::process::Command;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use ws_plugin_kit::win32::{HttpCancel, WinHttpClient};

use crate::data::{sanitize_ssh_alias, widget_maofan_url};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 与先前验证通过的 3KB JSON 输出完全一致的精简 `ucode` 表达式。
pub const MAOFAN_UCODE_EXPR: &str = "import * as u from 'ubus';let s=u.connect().call('maofan','snapshot',{history:false});let a=s.accounting||{},td=a.today||{},wt=a.totals||{},hs=[],sn={};let f=(l,o)=>{for(let x in(l||[])){let m=lc(x.mac||'');if(!m||sn[m])continue;sn[m]=1;let t=td[m]||{},w=wt[m]||{};push(hs,{name:x.name||x.hostname||x.ip||m,ip:x.ip||'',icon:x.icon||'',access:x.access||'',online:!!o,conns:x.conns||0,trx:t.rx||0,ttx:t.tx||0,wrx:w.rx||0,wtx:w.tx||0});}};f(s.clients,1);f(s.offline_clients,0);let ts=s.traffic_stats||{};print(sprintf('%J', {cpu:s.cpu_percent,temp:s.temperature,conns:(s.connections||{}).count||0,rate:s.latest_rate||{},online:length(s.clients||[]),offline:length(s.offline_clients||[]),dates:ts.dates||[],daily:ts.daily||[],hosts:hs}));";

fn de_string_or_null<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(d)?.unwrap_or_default())
}

fn de_i64_or_null<'de, D: Deserializer<'de>>(d: D) -> Result<i64, D::Error> {
    Ok(Option::<i64>::deserialize(d)?.unwrap_or(0))
}

fn de_f64_or_null<'de, D: Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
    Ok(Option::<f64>::deserialize(d)?.unwrap_or(0.0))
}

fn de_usize_or_null<'de, D: Deserializer<'de>>(d: D) -> Result<usize, D::Error> {
    Ok(Option::<usize>::deserialize(d)?.unwrap_or(0))
}

fn de_bool_or_null<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    Ok(Option::<bool>::deserialize(d)?.unwrap_or(false))
}

/// 主机流量排行时间范围。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HostRange {
    #[default]
    Today,
    Week,
}

impl HostRange {
    pub fn label(self) -> &'static str {
        match self {
            HostRange::Today => "今日流量",
            HostRange::Week => "近 7 天",
        }
    }
}

/// 路由器瞬时速率（结构宽松兼容 `ucode` `latest_rate`）。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct MaofanRate {
    #[serde(default, deserialize_with = "de_f64_or_null")]
    pub rx: f64,
    #[serde(default, deserialize_with = "de_f64_or_null")]
    pub tx: f64,
}

/// 单个局域网主机的流量与连接信息。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MaofanHost {
    #[serde(default, deserialize_with = "de_string_or_null")]
    pub name: String,
    #[serde(default, deserialize_with = "de_string_or_null")]
    pub ip: String,
    #[serde(default, deserialize_with = "de_string_or_null")]
    pub icon: String,
    #[serde(default, deserialize_with = "de_string_or_null")]
    pub access: String,
    #[serde(default, deserialize_with = "de_bool_or_null")]
    pub online: bool,
    #[serde(default, deserialize_with = "de_i64_or_null")]
    pub conns: i64,
    #[serde(default, deserialize_with = "de_i64_or_null")]
    pub trx: i64,
    #[serde(default, deserialize_with = "de_i64_or_null")]
    pub ttx: i64,
    #[serde(default, deserialize_with = "de_i64_or_null")]
    pub wrx: i64,
    #[serde(default, deserialize_with = "de_i64_or_null")]
    pub wtx: i64,
}

impl MaofanHost {
    pub fn today_bytes(&self) -> i64 {
        self.trx.saturating_add(self.ttx)
    }

    pub fn week_bytes(&self) -> i64 {
        self.wrx.saturating_add(self.wtx)
    }

    pub fn rx_for(&self, range: HostRange) -> i64 {
        match range {
            HostRange::Today => self.trx,
            HostRange::Week => self.wrx,
        }
    }

    pub fn tx_for(&self, range: HostRange) -> i64 {
        match range {
            HostRange::Today => self.ttx,
            HostRange::Week => self.wtx,
        }
    }

    pub fn bytes_for(&self, range: HostRange) -> i64 {
        match range {
            HostRange::Today => self.today_bytes(),
            HostRange::Week => self.week_bytes(),
        }
    }
}

/// OpenWrt 路由器主机流量精简快照。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct MaofanSnapshot {
    /// 服务端返回的快照时间戳（兼容 Unix 秒整数或 ISO 字符串）。
    #[serde(default)]
    pub time: Option<Value>,
    #[serde(default, deserialize_with = "de_f64_or_null")]
    pub cpu: f64,
    #[serde(default, deserialize_with = "de_f64_or_null")]
    pub temp: f64,
    #[serde(default, deserialize_with = "de_i64_or_null")]
    pub conns: i64,
    #[serde(default)]
    pub rate: MaofanRate,
    #[serde(default, deserialize_with = "de_usize_or_null")]
    pub online: usize,
    #[serde(default, deserialize_with = "de_usize_or_null")]
    pub offline: usize,
    #[serde(default)]
    pub dates: Vec<String>,
    #[serde(default)]
    pub daily: Vec<Vec<i64>>,
    #[serde(default)]
    pub hosts: Vec<MaofanHost>,
}

impl MaofanSnapshot {
    /// 按指定范围（今日 / 近 7 天）排序全部主机：流量降序 -> 在线优先 -> 连接数降序 -> 名称升序。
    pub fn sorted_hosts(&self, range: HostRange) -> Vec<&MaofanHost> {
        let mut list: Vec<&MaofanHost> = self.hosts.iter().collect();
        list.sort_by(|a, b| {
            let cmp_bytes = b.bytes_for(range).cmp(&a.bytes_for(range));
            if cmp_bytes != Ordering::Equal {
                return cmp_bytes;
            }
            let cmp_online = b.online.cmp(&a.online);
            if cmp_online != Ordering::Equal {
                return cmp_online;
            }
            let cmp_conns = b.conns.cmp(&a.conns);
            if cmp_conns != Ordering::Equal {
                return cmp_conns;
            }
            a.name.cmp(&b.name)
        });
        list
    }

    /// 过滤在线或有流量的主机并截取前 `limit` 条。
    pub fn active_hosts(&self, range: HostRange, limit: usize) -> Vec<&MaofanHost> {
        self.sorted_hosts(range)
            .into_iter()
            .filter(|h| h.online || h.bytes_for(range) > 0)
            .take(limit)
            .collect()
    }

    /// 指定范围内所有主机流量总计（字节）。
    pub fn total_bytes(&self, range: HostRange) -> i64 {
        self.hosts
            .iter()
            .fold(0_i64, |acc, h| acc.saturating_add(h.bytes_for(range)))
    }

    /// 近 7 天每日总流量 `(MM/DD, total_bytes)`，供柱状图渲染。
    pub fn daily_totals(&self) -> Vec<(String, i64)> {
        self.daily
            .iter()
            .enumerate()
            .map(|(i, pair)| {
                let rx = pair.first().copied().unwrap_or(0);
                let tx = pair.get(1).copied().unwrap_or(0);
                let label = self
                    .dates
                    .get(i)
                    .map(|d| short_chart_date(d))
                    .unwrap_or_default();
                (label, rx.saturating_add(tx))
            })
            .collect()
    }
}

fn short_chart_date(raw: &str) -> String {
    let t = raw.trim();
    if t.len() >= 10 {
        t[5..10].replace('-', "/")
    } else {
        t.replace('-', "/")
    }
}

/// 解析路由器返回的主机流量精简 JSON。
pub fn parse_maofan_json(raw: &str) -> Result<MaofanSnapshot, String> {
    serde_json::from_str(raw.trim()).map_err(|e| format!("解析路由器流量 JSON 失败: {e}"))
}

/// 优先通过纯 WinHTTP 请求 `<cpeUrl>/api/widget/maofan` 拉取路由器主机流量精简快照。
pub fn fetch_maofan_http(
    http: &WinHttpClient,
    cpe_base_url: &str,
    timeout_ms: u32,
    cancel: Option<&HttpCancel>,
) -> Result<MaofanSnapshot, String> {
    let url = widget_maofan_url(cpe_base_url);
    let (status, body) = http.get_text(&url, timeout_ms, cancel)?;
    if !(200..300).contains(&status) {
        return Err(format!("路由器流量接口 HTTP {status}"));
    }
    if body.trim().is_empty() {
        return Err("路由器流量接口返回空响应".to_string());
    }
    parse_maofan_json(&body)
}

/// 通过免密 `ssh.exe`（Windows 无黑框）/ `ssh` 回退拉取路由器主机流量精简快照。
pub fn fetch_maofan_ssh(ssh_alias: &str) -> Result<MaofanSnapshot, String> {
    if ssh_alias.trim().is_empty() {
        return Err("未配置路由器 SSH 兜底别名".to_string());
    }
    let alias = sanitize_ssh_alias(ssh_alias, "openwrt-router");
    let remote_cmd = format!("ucode -e \"{MAOFAN_UCODE_EXPR}\"");

    #[cfg(windows)]
    let mut cmd = {
        use std::os::windows::process::CommandExt;
        let mut c = Command::new("ssh.exe");
        c.creation_flags(CREATE_NO_WINDOW);
        c
    };
    #[cfg(not(windows))]
    let mut cmd = Command::new("ssh");

    cmd.args([
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=3",
        "-o",
        "ServerAliveInterval=2",
        "-o",
        "ServerAliveCountMax=1",
        &alias,
        &remote_cmd,
    ]);

    let output = cmd
        .output()
        .map_err(|e| format!("调用 ssh 执行路由器采集失败: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let msg = stderr.trim();
        return Err(if msg.is_empty() {
            format!("路由器数据获取失败（检查 ssh {alias}）")
        } else {
            format!("路由器数据获取失败：{msg}")
        });
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    if stdout.trim().is_empty() {
        return Err("路由器返回空响应".to_string());
    }
    parse_maofan_json(&stdout)
}

/// 统一按需拉取路由器主机流量快照：
/// 1. 优先纯 WinHTTP 请求 `<cpeUrl>/api/widget/maofan`（零子进程）；
/// 2. 仅当 HTTP 失败且 `ssh_alias` 非空（且未取消）时回退 `ssh.exe`。
pub fn fetch_maofan(
    http: &WinHttpClient,
    cpe_base_url: &str,
    ssh_alias: &str,
    cancel: Option<&HttpCancel>,
) -> Result<MaofanSnapshot, String> {
    match fetch_maofan_http(http, cpe_base_url, 6_000, cancel) {
        Ok(snap) => Ok(snap),
        Err(http_err) => {
            let cancelled = cancel.is_some_and(|c| c.is_aborted());
            if cancelled || ssh_alias.trim().is_empty() {
                Err(http_err)
            } else {
                fetch_maofan_ssh(ssh_alias)
                    .map_err(|ssh_err| format!("{http_err}；SSH 兜底亦失败：{ssh_err}"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_and_sort_maofan_snapshot() {
        let raw = r#"{
            "cpu": 12.5,
            "temp": 51.0,
            "conns": 148,
            "rate": {"rx": 1024, "tx": 256},
            "online": 2,
            "offline": 2,
            "dates": ["2026-12-27", "2026-12-28"],
            "daily": [[1000, 500], [3000, 1000]],
            "hosts": [
                {"name": "idle-off", "ip": "192.168.1.50", "icon": "", "access": "有线", "online": false, "conns": 0, "trx": 0, "ttx": 0, "wrx": 0, "wtx": 0},
                {"name": "pc-a", "ip": "192.168.1.100", "icon": "desktop", "access": "有线", "online": true, "conns": 40, "trx": 200, "ttx": 100, "wrx": 500, "wtx": 100},
                {"name": "phone-b", "ip": "192.168.1.120", "icon": "phone", "access": "5 GHz", "online": true, "conns": 10, "trx": 400, "ttx": 100, "wrx": 400, "wtx": 100},
                {"name": "nas-off", "ip": "192.168.1.99", "icon": "server", "access": "有线", "online": false, "conns": 0, "trx": 50, "ttx": 0, "wrx": 2000, "wtx": 500}
            ]
        }"#;

        let snap = parse_maofan_json(raw).unwrap();
        assert_eq!(snap.online, 2);
        assert_eq!(snap.conns, 148);
        assert_eq!(snap.total_bytes(HostRange::Today), 850);
        assert_eq!(snap.total_bytes(HostRange::Week), 3600);

        let today_sorted: Vec<&str> = snap
            .sorted_hosts(HostRange::Today)
            .into_iter()
            .map(|h| h.name.as_str())
            .collect();
        assert_eq!(today_sorted, vec!["phone-b", "pc-a", "nas-off", "idle-off"]);

        let week_sorted: Vec<&str> = snap
            .sorted_hosts(HostRange::Week)
            .into_iter()
            .map(|h| h.name.as_str())
            .collect();
        assert_eq!(week_sorted, vec!["nas-off", "pc-a", "phone-b", "idle-off"]);

        let active_today: Vec<&str> = snap
            .active_hosts(HostRange::Today, 10)
            .into_iter()
            .map(|h| h.name.as_str())
            .collect();
        assert_eq!(active_today, vec!["phone-b", "pc-a", "nas-off"]);

        let chart = snap.daily_totals();
        assert_eq!(
            chart,
            vec![("12/27".to_string(), 1500), ("12/28".to_string(), 4000)]
        );
    }

    #[test]
    fn test_parse_maofan_tolerates_nulls() {
        let raw = r#"{"cpu":null,"temp":null,"conns":null,"rate":{},"online":0,"offline":0,"dates":[],"daily":[],"hosts":[]}"#;
        let snap = parse_maofan_json(raw).unwrap();
        assert_eq!(snap.cpu, 0.0);
        assert_eq!(snap.temp, 0.0);
        assert_eq!(snap.conns, 0);
        assert!(snap.hosts.is_empty());
    }
}
