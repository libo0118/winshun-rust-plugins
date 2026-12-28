//! WinShun JSON-RPC 2.0 resident plugin protocol layer.
//!
//! Wire format:
//! - UTF-8 without BOM, compact single-line JSON terminated by `\n` (LF only, no CRLF).
//! - `stdout` is strictly reserved for JSON-RPC frames written atomically under a mutex.
//! - Diagnostic logs go to `stderr` (collected by WinShun into `plugins.log`).

use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Standard JSON-RPC 2.0 error code: Method not found.
pub const ERR_METHOD_NOT_FOUND: i32 = -32601;
/// Standard JSON-RPC 2.0 error code: Invalid params.
pub const ERR_INVALID_PARAMS: i32 = -32602;
/// Standard JSON-RPC 2.0 error code: Internal error.
pub const ERR_INTERNAL: i32 = -32603;

/// Write a diagnostic line to `stderr` (never touches `stdout`).
pub fn log_stderr(msg: &str) {
    let mut err = io::stderr().lock();
    let _ = err.write_all(msg.as_bytes());
    let _ = err.write_all(b"\n");
    let _ = err.flush();
}

/// JSON-RPC 2.0 error object.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RpcError {
    pub code: i32,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn method_not_found(method: &str) -> Self {
        Self::new(ERR_METHOD_NOT_FOUND, format!("Method not found: {method}"))
    }
}

/// Parameters for the `initialize` request from WinShun.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeParams {
    #[serde(default)]
    pub protocol_version: Option<String>,
    #[serde(default)]
    pub winshun: Option<String>,
    #[serde(default)]
    pub plugin_dir: Option<String>,
    #[serde(default)]
    pub data_dir: Option<String>,
    #[serde(default)]
    pub locale: Option<String>,
    #[serde(default)]
    pub theme: Option<String>,
    #[serde(default)]
    pub capabilities: Value,
    #[serde(default)]
    pub appearance: Option<AppearanceParams>,
    #[serde(default)]
    pub settings: Value,
}

/// Response payload for `initialize`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResult {
    pub protocol_version: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

impl InitializeResult {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            protocol_version: "1".to_string(),
            name: name.into(),
            version: None,
        }
    }

    pub fn with_version(mut self, version: impl Into<String>) -> Self {
        self.version = Some(version.into());
        self
    }
}

/// Parameters for `query` requests.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryParams {
    #[serde(default)]
    pub query_id: Option<u64>,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub trigger: String,
    #[serde(default)]
    pub keyword: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub raw: String,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default, rename = "match")]
    pub match_groups: Vec<String>,
    #[serde(default)]
    pub filters: Value,
}

/// Action descriptor attached to a [`QueryItem`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QueryItemAction {
    pub id: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

impl QueryItemAction {
    pub fn new(id: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            key: None,
        }
    }

    pub fn with_key(mut self, key: impl Into<String>) -> Self {
        self.key = Some(key.into());
        self
    }
}

/// Optional text preview attached to a [`QueryItem`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QueryItemPreview {
    pub text: String,
}

/// Optional open target attached to a [`QueryItem`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QueryItemOpen {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// Single result item in a `query` response.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct QueryItem {
    pub id: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subtitle_away: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "match")]
    pub match_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub autocomplete: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub copy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<QueryItemPreview>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open: Option<QueryItemOpen>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<QueryItemAction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub valid: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modified: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

impl QueryItem {
    pub fn new(id: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            ..Default::default()
        }
    }

    pub fn with_subtitle(mut self, subtitle: impl Into<String>) -> Self {
        self.subtitle = Some(subtitle.into());
        self
    }

    pub fn with_icon(mut self, icon: impl Into<String>) -> Self {
        self.icon = Some(icon.into());
        self
    }

    pub fn with_score(mut self, score: u32) -> Self {
        self.score = Some(score);
        self
    }

    pub fn with_copy(mut self, text: impl Into<String>) -> Self {
        self.copy = Some(text.into());
        self
    }

    pub fn with_open_url(mut self, url: impl Into<String>) -> Self {
        self.open = Some(QueryItemOpen {
            path: None,
            url: Some(url.into()),
        });
        self
    }

    pub fn with_action(mut self, action: QueryItemAction) -> Self {
        self.actions.push(action);
        self
    }

    pub fn with_valid(mut self, valid: bool) -> Self {
        self.valid = Some(valid);
        self
    }

    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }
}

/// Response payload for `query`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct QueryResult {
    pub items: Vec<QueryItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rerun: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache: Option<u32>,
}

impl QueryResult {
    pub fn new(items: Vec<QueryItem>) -> Self {
        Self {
            items,
            rerun: None,
            cache: None,
        }
    }

    pub fn with_rerun(mut self, seconds: u32) -> Self {
        self.rerun = Some(seconds);
        self
    }

    pub fn with_cache(mut self, seconds: u32) -> Self {
        self.cache = Some(seconds);
        self
    }
}

/// Parameters for `action` requests.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionParams {
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub action_id: Option<String>,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub item: Option<Value>,
    #[serde(default)]
    pub item_id: Option<String>,
    #[serde(default)]
    pub trigger: String,
    #[serde(default)]
    pub files: Vec<String>,
}

impl ActionParams {
    /// Returns the effective action id (`action`, falling back to `actionId`, then `"default"`).
    pub fn effective_action(&self) -> &str {
        if !self.action.is_empty() {
            &self.action
        } else if let Some(ref id) = self.action_id {
            if !id.is_empty() {
                return id;
            }
            "default"
        } else {
            "default"
        }
    }

    /// Returns the effective item id from `item.id` or `itemId`.
    pub fn effective_item_id(&self) -> Option<&str> {
        self.item
            .as_ref()
            .and_then(|v| v.get("id"))
            .and_then(|v| v.as_str())
            .or(self.item_id.as_deref())
    }
}

/// Side-effect returned from `action` or attached to toast `click`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Effect {
    Hide,
    Keep,
    Notify {
        text: String,
    },
    Copy {
        text: String,
    },
    SetQuery {
        text: String,
    },
    Open {
        #[serde(skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        url: Option<String>,
    },
    Reveal {
        path: String,
    },
    Replace {
        items: Vec<QueryItem>,
    },
}

impl Effect {
    pub fn hide() -> Self {
        Self::Hide
    }

    pub fn keep() -> Self {
        Self::Keep
    }

    pub fn notify(text: impl Into<String>) -> Self {
        Self::Notify { text: text.into() }
    }

    pub fn copy(text: impl Into<String>) -> Self {
        Self::Copy { text: text.into() }
    }

    pub fn set_query(text: impl Into<String>) -> Self {
        Self::SetQuery { text: text.into() }
    }

    pub fn open_url(url: impl Into<String>) -> Self {
        Self::Open {
            path: None,
            url: Some(url.into()),
        }
    }

    pub fn open_path(path: impl Into<String>) -> Self {
        Self::Open {
            path: Some(path.into()),
            url: None,
        }
    }

    pub fn reveal(path: impl Into<String>) -> Self {
        Self::Reveal { path: path.into() }
    }

    pub fn replace(items: Vec<QueryItem>) -> Self {
        Self::Replace { items }
    }
}

/// Response payload for `action`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ActionResult {
    pub effects: Vec<Effect>,
}

impl ActionResult {
    pub fn empty() -> Self {
        Self {
            effects: Vec::new(),
        }
    }

    pub fn single(effect: Effect) -> Self {
        Self {
            effects: vec![effect],
        }
    }

    pub fn with_effects(effects: Vec<Effect>) -> Self {
        Self { effects }
    }
}

/// Native look palette passed inside [`AppearanceParams`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeLook {
    #[serde(default)]
    pub dark: Option<bool>,
    #[serde(default)]
    pub rounded: Option<bool>,
    #[serde(default)]
    pub card_radius: Option<f32>,
    #[serde(default)]
    pub control_radius: Option<f32>,
    #[serde(default)]
    pub background: Option<String>,
    #[serde(default)]
    pub layer: Option<String>,
    #[serde(default)]
    pub page: Option<String>,
    #[serde(default)]
    pub window_edge: Option<String>,
    #[serde(default)]
    pub divider: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub subtext: Option<String>,
    #[serde(default)]
    pub faint: Option<String>,
    #[serde(default)]
    pub hover: Option<String>,
    #[serde(default)]
    pub pressed: Option<String>,
    #[serde(default)]
    pub control: Option<String>,
    #[serde(default)]
    pub control_hover: Option<String>,
    #[serde(default)]
    pub control_border: Option<String>,
    #[serde(default)]
    pub input_focused: Option<String>,
    #[serde(default)]
    pub menu_background: Option<String>,
    #[serde(default)]
    pub menu_hover: Option<String>,
    #[serde(default)]
    pub accent: Option<String>,
    #[serde(default)]
    pub accent_fill: Option<String>,
    #[serde(default)]
    pub accent_text: Option<String>,
    #[serde(default)]
    pub danger: Option<String>,
}

/// Parameters for `appearance` notification (and embedded in `initialize`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppearanceParams {
    #[serde(default)]
    pub locale: Option<String>,
    #[serde(default)]
    pub theme: Option<String>,
    #[serde(default)]
    pub corners: Option<String>,
    #[serde(default)]
    pub remember_window_size: Option<bool>,
    #[serde(default)]
    pub theme_setting: Option<String>,
    #[serde(default)]
    pub ui_style: Option<String>,
    #[serde(default)]
    pub ui_size: Option<String>,
    #[serde(default)]
    pub transparency: Option<String>,
    #[serde(default)]
    pub renderer: Option<String>,
    #[serde(default)]
    pub native_look: Option<NativeLook>,
}

impl AppearanceParams {
    /// Resolves whether the host theme is dark (`Some(true)` = dark, `Some(false)` = light).
    pub fn is_dark(&self) -> Option<bool> {
        if let Some(ref look) = self.native_look {
            if let Some(d) = look.dark {
                return Some(d);
            }
        }
        match self.theme.as_deref() {
            Some("dark") => Some(true),
            Some("light") => Some(false),
            _ => None,
        }
    }
}

/// Single entry in `trayMenu` response.
///
/// Outputs `title` for regular items and supports separator items (`{"separator":true}`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrayMenuItem {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checked: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub separator: Option<bool>,
}

impl TrayMenuItem {
    pub fn item(id: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            id: Some(id.into()),
            title: Some(title.into()),
            enabled: None,
            checked: None,
            separator: None,
        }
    }

    pub fn separator() -> Self {
        Self {
            id: None,
            title: None,
            enabled: None,
            checked: None,
            separator: Some(true),
        }
    }

    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = Some(enabled);
        self
    }

    pub fn with_checked(mut self, checked: bool) -> Self {
        self.checked = Some(checked);
        self
    }
}

/// Response payload for `trayMenu`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrayMenuResult {
    pub items: Vec<TrayMenuItem>,
}

impl TrayMenuResult {
    pub fn new(items: Vec<TrayMenuItem>) -> Self {
        Self { items }
    }
}

/// Parameters for `details` request.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DetailsParams {
    #[serde(default)]
    pub item: Option<Value>,
    #[serde(default)]
    pub text: Option<String>,
}

/// Response payload for `details`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DetailsResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

struct RpcSenderInner {
    writer: Mutex<Box<dyn Write + Send>>,
    next_id: AtomicU64,
    pending: Mutex<HashMap<u64, mpsc::Sender<Result<Value, RpcError>>>>,
}

/// Thread-safe, clonable sender for emitting JSON-RPC frames to WinShun over `stdout`.
#[derive(Clone)]
pub struct RpcSender {
    inner: Arc<RpcSenderInner>,
}

impl RpcSender {
    /// Creates a sender wrapping any `Write + Send + 'static` sink.
    pub fn from_writer<W: Write + Send + 'static>(writer: W) -> Self {
        Self {
            inner: Arc::new(RpcSenderInner {
                writer: Mutex::new(Box::new(writer)),
                next_id: AtomicU64::new(100_000),
                pending: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// Creates a sender writing raw LF-delimited UTF-8 lines to process `stdout`.
    pub fn stdout() -> Self {
        Self::from_writer(io::stdout())
    }

    /// Serializes `value` as compact UTF-8 JSON + `\n` and flushes atomically under a mutex.
    pub fn write_raw(&self, value: &Value) -> io::Result<()> {
        let mut buf = serde_json::to_vec(value)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        buf.push(b'\n');
        let mut guard = self
            .inner
            .writer
            .lock()
            .map_err(|_| io::Error::new(io::ErrorKind::Other, "stdout mutex poisoned"))?;
        guard.write_all(&buf)?;
        guard.flush()
    }

    /// Sends a JSON-RPC 2.0 notification (`method` + `params`, no `id`).
    pub fn send_notification(&self, method: &str, params: Value) -> io::Result<()> {
        self.write_raw(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))
    }

    fn send_result(&self, id: &Value, result: Value) -> io::Result<()> {
        self.write_raw(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }))
    }

    fn send_error(&self, id: &Value, err: &RpcError) -> io::Result<()> {
        self.write_raw(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": err,
        }))
    }

    /// Sends a footer status hint via `winshun/notify`.
    pub fn notify_footer(&self, text: impl Into<String>) -> io::Result<()> {
        self.send_notification("winshun/notify", json!({ "text": text.into() }))
    }

    /// Sends a system Toast notification via `winshun/notify` (`toast: true`).
    pub fn notify_toast(
        &self,
        title: impl Into<String>,
        text: impl Into<String>,
        click: Vec<Effect>,
    ) -> io::Result<()> {
        let mut params = serde_json::Map::new();
        params.insert("title".to_string(), Value::String(title.into()));
        params.insert("text".to_string(), Value::String(text.into()));
        params.insert("toast".to_string(), Value::Bool(true));
        if !click.is_empty() {
            params.insert(
                "click".to_string(),
                serde_json::to_value(click).unwrap_or_else(|_| Value::Array(Vec::new())),
            );
        }
        self.send_notification("winshun/notify", Value::Object(params))
    }

    /// Sends a structured log entry via `winshun/log` (`level`: `"info"`, `"warn"`, `"error"`).
    pub fn log(&self, level: &str, text: impl Into<String>) -> io::Result<()> {
        self.send_notification(
            "winshun/log",
            json!({
                "level": level,
                "text": text.into(),
            }),
        )
    }

    /// Asks WinShun to refresh the current query view via `winshun/refresh`.
    pub fn refresh(&self) -> io::Result<()> {
        self.send_notification("winshun/refresh", json!({}))
    }

    /// Sends incremental query progress text via `winshun/progress`.
    pub fn progress(&self, query_id: u64, text: impl Into<String>) -> io::Result<()> {
        self.send_notification(
            "winshun/progress",
            json!({
                "queryId": query_id,
                "text": text.into(),
            }),
        )
    }

    /// Streams partial query items via `query/partial`.
    pub fn query_partial(
        &self,
        query_id: u64,
        items: Vec<QueryItem>,
        replace: bool,
    ) -> io::Result<()> {
        self.send_notification(
            "query/partial",
            json!({
                "queryId": query_id,
                "items": items,
                "replace": replace,
            }),
        )
    }

    /// Declares reserved global hotkeys via `winshun/hotkeys`.
    pub fn declare_hotkeys(&self, keys: Vec<String>) -> io::Result<()> {
        self.send_notification("winshun/hotkeys", json!({ "keys": keys }))
    }

    /// Persists updated settings back to WinShun via `winshun/settings/update`.
    pub fn update_settings(&self, settings: Value) -> io::Result<()> {
        self.send_notification("winshun/settings/update", json!({ "settings": settings }))
    }

    /// Sends a `winshun/tool` request without blocking for the response.
    ///
    /// Safe to call from both background threads and inside [`PluginHandler`] callbacks.
    pub fn call_tool_async(&self, name: &str, arguments: Value) -> io::Result<u64> {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        self.write_raw(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "winshun/tool",
            "params": {
                "name": name,
                "arguments": arguments,
            },
        }))?;
        Ok(id)
    }

    /// Sends a `winshun/tool` request and waits up to `timeout` for the host's JSON-RPC response.
    ///
    /// Note: Do NOT call this synchronously from inside a [`PluginHandler`] callback on the
    /// RPC reader thread; use [`RpcSender::call_tool_async`] or call from a background thread.
    pub fn call_tool(
        &self,
        name: &str,
        arguments: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        {
            let mut map = self
                .inner
                .pending
                .lock()
                .map_err(|_| "pending map poisoned".to_string())?;
            map.insert(id, tx);
        }

        let send_res = self.write_raw(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "winshun/tool",
            "params": {
                "name": name,
                "arguments": arguments,
            },
        }));
        if let Err(e) = send_res {
            if let Ok(mut map) = self.inner.pending.lock() {
                map.remove(&id);
            }
            return Err(format!("failed to send winshun/tool '{name}': {e}"));
        }

        match rx.recv_timeout(timeout) {
            Ok(Ok(val)) => Ok(val),
            Ok(Err(err)) => Err(format!(
                "winshun/tool '{name}' error {}: {}",
                err.code, err.message
            )),
            Err(e) => {
                if let Ok(mut map) = self.inner.pending.lock() {
                    map.remove(&id);
                }
                Err(format!("winshun/tool '{name}' wait failed: {e}"))
            }
        }
    }

    /// Requests WinShun to open a URL via `winshun/tool` (`open_url`).
    pub fn open_url(&self, url: &str) -> io::Result<u64> {
        self.call_tool_async("open_url", json!({ "url": url }))
    }

    /// Requests WinShun to open a file or directory via `winshun/tool` (`open_item`).
    pub fn open_item(&self, path: &str) -> io::Result<u64> {
        self.call_tool_async("open_item", json!({ "path": path }))
    }

    /// Requests WinShun to reveal a file in Explorer via `winshun/tool` (`show_in_folder`).
    pub fn show_in_folder(&self, path: &str) -> io::Result<u64> {
        self.call_tool_async("show_in_folder", json!({ "path": path }))
    }

    fn resolve_pending(&self, id_val: &Value, msg: &Value) {
        let Some(id) = id_val.as_u64() else {
            return;
        };
        let tx = self.inner.pending.lock().ok().and_then(|mut m| m.remove(&id));
        if let Some(tx) = tx {
            if let Some(err_val) = msg.get("error") {
                let err = serde_json::from_value::<RpcError>(err_val.clone())
                    .unwrap_or_else(|_| RpcError::new(ERR_INTERNAL, err_val.to_string()));
                let _ = tx.send(Err(err));
            } else {
                let res = msg.get("result").cloned().unwrap_or(Value::Null);
                let _ = tx.send(Ok(res));
            }
        }
    }
}

/// Callback interface implemented by WinShun resident plugins.
pub trait PluginHandler {
    /// Handles `initialize` handshake. Return quickly; spawn background services in
    /// [`PluginHandler::on_initialized`] which runs right after the handshake response is flushed.
    fn on_initialize(&mut self, params: InitializeParams, sender: &RpcSender) -> InitializeResult;

    /// Optional hook invoked immediately after the `initialize` response is written and flushed.
    fn on_initialized(&mut self, _sender: &RpcSender) {}

    /// Handles `query` requests.
    fn on_query(&mut self, _params: QueryParams, _sender: &RpcSender) -> QueryResult {
        QueryResult::default()
    }

    /// Handles `action` requests.
    fn on_action(&mut self, _params: ActionParams, _sender: &RpcSender) -> ActionResult {
        ActionResult::empty()
    }

    /// Handles `settingsChanged` notifications. Receives the unwrapped settings object.
    fn on_settings_changed(&mut self, _settings: Value, _sender: &RpcSender) {}

    /// Handles `appearance` notifications.
    fn on_appearance(&mut self, _appearance: AppearanceParams, _sender: &RpcSender) {}

    /// Handles `trayMenu` requests.
    fn on_tray_menu(&mut self, _sender: &RpcSender) -> TrayMenuResult {
        TrayMenuResult::default()
    }

    /// Handles `menu` notifications when a tray menu entry is clicked.
    fn on_menu(&mut self, _id: &str, _sender: &RpcSender) {}

    /// Handles `shutdown` requests. Cleanup must finish well within WinShun's 2-second grace window.
    fn on_shutdown(&mut self, _sender: &RpcSender) {}

    /// Handles `cancel` notifications for an in-flight query.
    fn on_cancel(&mut self, _query_id: u64, _sender: &RpcSender) {}

    /// Handles `showSettings` requests/notifications.
    fn on_show_settings(&mut self, _sender: &RpcSender) {}

    /// Handles `hotkey` notifications.
    fn on_hotkey(&mut self, _key: &str, _sender: &RpcSender) {}

    /// Optional handler for `details` requests. Returning `None` replies with `-32601`.
    fn on_details(&mut self, _params: DetailsParams, _sender: &RpcSender) -> Option<DetailsResult> {
        None
    }
}

/// Runs the JSON-RPC 2.0 event loop on process `stdin`/`stdout` until `shutdown` or EOF.
pub fn run_stdio_loop<H: PluginHandler>(handler: &mut H) -> io::Result<()> {
    let stdin = io::stdin();
    let reader = stdin.lock();
    let sender = RpcSender::stdout();
    run_loop_with_sender(reader, sender, handler)
}

/// Runs the JSON-RPC 2.0 event loop over arbitrary reader/writer streams (ideal for unit tests).
pub fn run_loop_with_io<R, W, H>(reader: R, writer: W, handler: &mut H) -> io::Result<()>
where
    R: BufRead,
    W: Write + Send + 'static,
    H: PluginHandler,
{
    let sender = RpcSender::from_writer(writer);
    run_loop_with_sender(reader, sender, handler)
}

/// Runs the JSON-RPC 2.0 event loop using a caller-owned [`RpcSender`] so external threads
/// can hold clones of `sender` before the loop starts.
pub fn run_loop_with_sender<R, H>(
    mut reader: R,
    sender: RpcSender,
    handler: &mut H,
) -> io::Result<()>
where
    R: BufRead,
    H: PluginHandler,
{
    let mut raw_line = Vec::with_capacity(4096);
    loop {
        raw_line.clear();
        let bytes_read = reader.read_until(b'\n', &mut raw_line)?;
        if bytes_read == 0 {
            // EOF: host closed stdin pipe.
            handler.on_shutdown(&sender);
            break;
        }

        let trimmed = strip_line_framing(&raw_line);
        if trimmed.is_empty() {
            continue;
        }

        let msg: Value = match serde_json::from_slice(trimmed) {
            Ok(v) => v,
            Err(e) => {
                log_stderr(&format!("[ws-plugin-kit] invalid JSON-RPC line: {e}"));
                continue;
            }
        };

        let id = msg.get("id").cloned();
        let Some(method) = msg.get("method").and_then(|v| v.as_str()) else {
            // Response from host (e.g., reply to our `winshun/tool` request).
            if let Some(ref id_val) = id {
                sender.resolve_pending(id_val, &msg);
            }
            continue;
        };
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        match method {
            "initialize" => {
                let p: InitializeParams = serde_json::from_value(params).unwrap_or_default();
                let res = handler.on_initialize(p, &sender);
                if let Some(ref id_val) = id {
                    let val = serde_json::to_value(res).unwrap_or_else(|_| json!({}));
                    sender.send_result(id_val, val)?;
                }
                handler.on_initialized(&sender);
            }
            "query" => {
                let p: QueryParams = serde_json::from_value(params).unwrap_or_default();
                let res = handler.on_query(p, &sender);
                if let Some(ref id_val) = id {
                    let val = serde_json::to_value(res).unwrap_or_else(|_| json!({"items":[]}));
                    sender.send_result(id_val, val)?;
                }
            }
            "action" => {
                let p: ActionParams = serde_json::from_value(params).unwrap_or_default();
                let res = handler.on_action(p, &sender);
                if let Some(ref id_val) = id {
                    let val = serde_json::to_value(res).unwrap_or_else(|_| json!({"effects":[]}));
                    sender.send_result(id_val, val)?;
                }
            }
            "settingsChanged" => {
                // Accept both {"settings": {...}} and a bare settings object.
                let unwrapped = params.get("settings").cloned().unwrap_or(params);
                handler.on_settings_changed(unwrapped, &sender);
                if let Some(ref id_val) = id {
                    sender.send_result(id_val, json!({}))?;
                }
            }
            "appearance" => {
                let p: AppearanceParams = serde_json::from_value(params).unwrap_or_default();
                handler.on_appearance(p, &sender);
                if let Some(ref id_val) = id {
                    sender.send_result(id_val, json!({}))?;
                }
            }
            "trayMenu" => {
                let res = handler.on_tray_menu(&sender);
                if let Some(ref id_val) = id {
                    let val = serde_json::to_value(res).unwrap_or_else(|_| json!({"items":[]}));
                    sender.send_result(id_val, val)?;
                }
            }
            "menu" => {
                let menu_id = params
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                handler.on_menu(menu_id, &sender);
                if let Some(ref id_val) = id {
                    sender.send_result(id_val, json!({}))?;
                }
            }
            "cancel" => {
                if let Some(qid) = params.get("queryId").and_then(|v| v.as_u64()) {
                    handler.on_cancel(qid, &sender);
                }
                if let Some(ref id_val) = id {
                    sender.send_result(id_val, json!({}))?;
                }
            }
            "showSettings" => {
                handler.on_show_settings(&sender);
                if let Some(ref id_val) = id {
                    sender.send_result(id_val, json!({}))?;
                }
            }
            "hotkey" => {
                let key = params
                    .get("key")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                handler.on_hotkey(key, &sender);
                if let Some(ref id_val) = id {
                    sender.send_result(id_val, json!({}))?;
                }
            }
            "details" => {
                let p: DetailsParams = serde_json::from_value(params).unwrap_or_default();
                let res = handler.on_details(p, &sender);
                if let Some(ref id_val) = id {
                    match res {
                        Some(d) => {
                            let val = serde_json::to_value(d).unwrap_or_else(|_| json!({}));
                            sender.send_result(id_val, val)?;
                        }
                        None => {
                            sender.send_error(id_val, &RpcError::method_not_found("details"))?;
                        }
                    }
                }
            }
            "shutdown" => {
                handler.on_shutdown(&sender);
                if let Some(ref id_val) = id {
                    sender.send_result(id_val, json!({}))?;
                }
                break;
            }
            other => {
                if let Some(ref id_val) = id {
                    sender.send_error(id_val, &RpcError::method_not_found(other))?;
                }
            }
        }
    }
    Ok(())
}

/// Strips optional UTF-8 BOM, leading/trailing whitespace, and `\r`/`\n`.
fn strip_line_framing(raw: &[u8]) -> &[u8] {
    let mut s = raw;
    if s.starts_with(&[0xEF, 0xBB, 0xBF]) {
        s = &s[3..];
    }
    while let Some(&last) = s.last() {
        if last == b'\n' || last == b'\r' || last == b' ' || last == b'\t' {
            s = &s[..s.len() - 1];
        } else {
            break;
        }
    }
    while let Some(&first) = s.first() {
        if first == b' ' || first == b'\t' {
            s = &s[1..];
        } else {
            break;
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[derive(Clone, Default)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    impl SharedBuf {
        fn lines(&self) -> Vec<Value> {
            let bytes = self.0.lock().unwrap().clone();
            let text = String::from_utf8(bytes).expect("valid utf-8");
            assert!(!text.contains('\r'), "stdout must not contain CR");
            assert!(
                !text.starts_with('\u{FEFF}'),
                "stdout must not contain UTF-8 BOM"
            );
            text.lines()
                .map(|line| serde_json::from_str(line).expect("valid json line"))
                .collect()
        }
    }

    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct TestHandler {
        initialized: bool,
        initialized_hook_called: bool,
        last_settings: Value,
        last_dark: Option<bool>,
        last_menu: String,
        cancelled_ids: Vec<u64>,
        show_settings_count: u32,
        last_hotkey: String,
        shutdown_called: bool,
    }

    impl PluginHandler for TestHandler {
        fn on_initialize(
            &mut self,
            params: InitializeParams,
            _sender: &RpcSender,
        ) -> InitializeResult {
            self.initialized = true;
            self.last_settings = params.settings;
            InitializeResult::new("测试插件").with_version("0.1.0")
        }

        fn on_initialized(&mut self, sender: &RpcSender) {
            self.initialized_hook_called = true;
            let _ = sender.log("info", "started");
        }

        fn on_query(&mut self, params: QueryParams, _sender: &RpcSender) -> QueryResult {
            let item = QueryItem::new("item-1", format!("查询: {}", params.text))
                .with_subtitle("副标题")
                .with_icon("glyph:U+E7C9")
                .with_copy("123456")
                .with_action(QueryItemAction::new("default", "复制").with_key("Enter"));
            QueryResult::new(vec![item]).with_rerun(5)
        }

        fn on_action(&mut self, params: ActionParams, _sender: &RpcSender) -> ActionResult {
            let act = params.effective_action();
            let item_id = params.effective_item_id().unwrap_or("");
            ActionResult::with_effects(vec![
                Effect::copy(format!("{act}:{item_id}")),
                Effect::notify("已复制"),
                Effect::hide(),
            ])
        }

        fn on_settings_changed(&mut self, settings: Value, _sender: &RpcSender) {
            self.last_settings = settings;
        }

        fn on_appearance(&mut self, appearance: AppearanceParams, _sender: &RpcSender) {
            self.last_dark = appearance.is_dark();
        }

        fn on_tray_menu(&mut self, _sender: &RpcSender) -> TrayMenuResult {
            TrayMenuResult::new(vec![
                TrayMenuItem::item("open", "打开面板").with_checked(true),
                TrayMenuItem::separator(),
                TrayMenuItem::item("settings", "设置...").with_enabled(true),
            ])
        }

        fn on_menu(&mut self, id: &str, sender: &RpcSender) {
            self.last_menu = id.to_string();
            let _ = sender.open_url("http://192.168.1.1");
        }

        fn on_cancel(&mut self, query_id: u64, _sender: &RpcSender) {
            self.cancelled_ids.push(query_id);
        }

        fn on_show_settings(&mut self, _sender: &RpcSender) {
            self.show_settings_count += 1;
        }

        fn on_hotkey(&mut self, key: &str, _sender: &RpcSender) {
            self.last_hotkey = key.to_string();
        }

        fn on_shutdown(&mut self, _sender: &RpcSender) {
            self.shutdown_called = true;
        }
    }

    #[test]
    fn full_protocol_dispatch_and_framing() {
        let mut input = Vec::new();
        // Leading UTF-8 BOM + CRLF on first line to verify compatibility stripping.
        input.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
        input.extend_from_slice(
            concat!(
                r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"1","dataDir":"C:\\data","settings":{"enabled":true}}}"#, "\r\n",
                r#"{"jsonrpc":"2.0","id":2,"method":"query","params":{"queryId":10,"command":"cpe","trigger":"keyword","keyword":"cpe","text":"流量"}}"#, "\n",
                r#"{"jsonrpc":"2.0","id":3,"method":"action","params":{"command":"cpe","action":"copy","item":{"id":"otp-1"}}}"#, "\n",
                r#"{"jsonrpc":"2.0","method":"settingsChanged","params":{"settings":{"enabled":false,"interval":5}}}"#, "\n",
                r#"{"jsonrpc":"2.0","id":4,"method":"settingsChanged","params":{"bareKey":"ok"}}"#, "\n",
                r##"{"jsonrpc":"2.0","method":"appearance","params":{"theme":"dark","nativeLook":{"dark":true,"accent":"#0078D4"}}}"##, "\n",
                r#"{"jsonrpc":"2.0","id":5,"method":"trayMenu","params":{}}"#, "\n",
                r#"{"jsonrpc":"2.0","method":"menu","params":{"id":"open"}}"#, "\n",
                r#"{"jsonrpc":"2.0","method":"cancel","params":{"queryId":10}}"#, "\n",
                r#"{"jsonrpc":"2.0","id":6,"method":"showSettings","params":{}}"#, "\n",
                r#"{"jsonrpc":"2.0","method":"hotkey","params":{"key":"Alt+1"}}"#, "\n",
                r#"{"jsonrpc":"2.0","id":7,"method":"unknownMethod","params":{}}"#, "\n",
                r#"{"jsonrpc":"2.0","id":8,"method":"shutdown","params":{}}"#, "\n"
            )
            .as_bytes(),
        );

        let buf = SharedBuf::default();
        let mut handler = TestHandler::default();
        run_loop_with_io(Cursor::new(input), buf.clone(), &mut handler).unwrap();

        assert!(handler.initialized);
        assert!(handler.initialized_hook_called);
        assert_eq!(handler.last_settings, json!({"bareKey": "ok"}));
        assert_eq!(handler.last_dark, Some(true));
        assert_eq!(handler.last_menu, "open");
        assert_eq!(handler.cancelled_ids, vec![10]);
        assert_eq!(handler.show_settings_count, 1);
        assert_eq!(handler.last_hotkey, "Alt+1");
        assert!(handler.shutdown_called);

        let lines = buf.lines();
        // 0: initialize response (must come BEFORE on_initialized's log!)
        assert_eq!(lines[0]["id"], 1);
        assert_eq!(lines[0]["result"]["protocolVersion"], "1");
        assert_eq!(lines[0]["result"]["name"], "测试插件");
        // 1: winshun/log from on_initialized
        assert_eq!(lines[1]["method"], "winshun/log");
        assert_eq!(lines[1]["params"]["level"], "info");
        // 2: query response
        assert_eq!(lines[2]["id"], 2);
        assert_eq!(lines[2]["result"]["items"][0]["title"], "查询: 流量");
        assert_eq!(lines[2]["result"]["rerun"], 5);
        // 3: action response
        assert_eq!(lines[3]["id"], 3);
        assert_eq!(lines[3]["result"]["effects"][0]["type"], "copy");
        assert_eq!(lines[3]["result"]["effects"][0]["text"], "copy:otp-1");
        assert_eq!(lines[3]["result"]["effects"][2]["type"], "hide");
        // 4: settingsChanged with id=4 replies {}
        assert_eq!(lines[4]["id"], 4);
        assert_eq!(lines[4]["result"], json!({}));
        // 5: trayMenu response (uses title + separator)
        assert_eq!(lines[5]["id"], 5);
        assert_eq!(lines[5]["result"]["items"][0]["title"], "打开面板");
        assert_eq!(lines[5]["result"]["items"][0]["checked"], true);
        assert_eq!(lines[5]["result"]["items"][1]["separator"], true);
        assert!(lines[5]["result"]["items"][1].get("title").is_none());
        // 6: open_url winshun/tool from on_menu
        assert_eq!(lines[6]["method"], "winshun/tool");
        assert_eq!(lines[6]["params"]["name"], "open_url");
        assert_eq!(
            lines[6]["params"]["arguments"]["url"],
            "http://192.168.1.1"
        );
        // 7: showSettings response
        assert_eq!(lines[7]["id"], 6);
        assert_eq!(lines[7]["result"], json!({}));
        // 8: unknownMethod -> -32601
        assert_eq!(lines[8]["id"], 7);
        assert_eq!(lines[8]["error"]["code"], ERR_METHOD_NOT_FOUND);
        // 9: shutdown response
        assert_eq!(lines[9]["id"], 8);
        assert_eq!(lines[9]["result"], json!({}));
    }

    #[test]
    fn sender_notifications_and_toast_format() {
        let buf = SharedBuf::default();
        let sender = RpcSender::from_writer(buf.clone());

        sender.notify_footer("已刷新").unwrap();
        sender
            .notify_toast("收到验证码", "验证码 123456 已复制", vec![Effect::copy("123456")])
            .unwrap();
        sender.refresh().unwrap();

        let lines = buf.lines();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["method"], "winshun/notify");
        assert_eq!(lines[0]["params"]["text"], "已刷新");
        assert!(lines[0]["params"].get("toast").is_none());

        assert_eq!(lines[1]["method"], "winshun/notify");
        assert_eq!(lines[1]["params"]["title"], "收到验证码");
        assert_eq!(lines[1]["params"]["toast"], true);
        assert_eq!(lines[1]["params"]["click"][0]["type"], "copy");

        assert_eq!(lines[2]["method"], "winshun/refresh");
        assert_eq!(lines[2]["params"], json!({}));
    }
}
