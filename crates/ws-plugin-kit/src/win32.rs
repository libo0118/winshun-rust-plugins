//! Win32 OS primitives for pure-Rust WinShun plugins (zero child processes).
//!
//! Includes:
//! - Clipboard UTF-16 writing ([`copy_to_clipboard`]) with short retry on contention.
//! - IPv4 subnet detection ([`is_on_subnet`], [`routes_match_subnet`]) and event-driven
//!   [`SubnetWatcher`] via `NotifyIpInterfaceChange` + `NotifyRouteChange2` + `GetIpForwardTable2`.
//! - Proxy-bypassing WinHTTP client ([`WinHttpClient`]) with immediate cross-thread
//!   cancellation ([`HttpCancel`]) via `WinHttpCloseHandle`.
//! - System taskbar light/dark theme detection ([`system_uses_light_theme`]).
//! - Plugin data directory resolution ([`resolve_data_dir`]).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
#[cfg(windows)]
use std::sync::Mutex;

// ============================================================================
// 1. Clipboard
// ============================================================================

/// Encodes `text` into a NUL-terminated UTF-16 buffer for `CF_UNICODETEXT`.
#[cfg(any(windows, test))]
fn encode_utf16_nul(text: &str) -> Vec<u16> {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    wide.push(0);
    wide
}

/// Copies UTF-8 `text` to the Windows clipboard (`CF_UNICODETEXT`) with brief retry on contention.
#[cfg(windows)]
pub fn copy_to_clipboard(text: &str) -> Result<(), String> {
    use std::ffi::c_void;
    use std::thread;
    use std::time::Duration;
    use windows::Win32::Foundation::{GlobalFree, HANDLE};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};

    const CF_UNICODETEXT: u32 = 13;

    let wide = encode_utf16_nul(text);
    let byte_len = wide.len() * std::mem::size_of::<u16>();

    // Retry briefly when another app temporarily holds the clipboard.
    let mut opened = false;
    for attempt in 0..10 {
        if unsafe { OpenClipboard(None) }.is_ok() {
            opened = true;
            break;
        }
        if attempt < 9 {
            thread::sleep(Duration::from_millis(15));
        }
    }
    if !opened {
        return Err("OpenClipboard failed after retries".to_string());
    }

    struct ClipboardGuard;
    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }
    let _guard = ClipboardGuard;

    unsafe {
        EmptyClipboard().map_err(|e| format!("EmptyClipboard failed: {e}"))?;

        let hmem = GlobalAlloc(GMEM_MOVEABLE, byte_len)
            .map_err(|e| format!("GlobalAlloc failed: {e}"))?;
        let ptr = GlobalLock(hmem);
        if ptr.is_null() {
            let _ = GlobalFree(Some(hmem));
            return Err("GlobalLock returned null".to_string());
        }

        std::ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, ptr as *mut u8, byte_len);
        let _ = GlobalUnlock(hmem);

        if let Err(e) = SetClipboardData(CF_UNICODETEXT, Some(HANDLE(hmem.0 as *mut c_void))) {
            let _ = GlobalFree(Some(hmem));
            return Err(format!("SetClipboardData failed: {e}"));
        }
    }

    Ok(())
}

/// Non-Windows stub for [`copy_to_clipboard`] so cross-platform unit tests compile cleanly.
#[cfg(not(windows))]
pub fn copy_to_clipboard(_text: &str) -> Result<(), String> {
    Ok(())
}

// ============================================================================
// 2. IPv4 Subnet Detection & Event-Driven Watcher
// ============================================================================

/// Cross-platform representation of an IPv4 routing table row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ipv4Route {
    pub dest: [u8; 4],
    pub prefix_len: u8,
    pub next_hop: [u8; 4],
    pub is_loopback: bool,
}

/// Parses an IPv4 subnet prefix string into `(network_bytes, prefix_len)`.
///
/// Supported formats:
/// - `"192.168.1."` or `"192.168.1"` -> `([192, 168, 1, 0], 24)`
/// - `"192.168.1.0/24"` -> `([192, 168, 1, 0], 24)`
/// - `"172.16."` or `"10.89"` -> `([172, 16, 0, 0], 16)`
/// - `"10."` -> `([10, 0, 0, 0], 8)`
/// - `"192.168.1.1"` or `"192.168.1.1/32"` -> `([192, 168, 1, 1], 32)`
pub fn parse_ipv4_prefix(prefix: &str) -> Option<([u8; 4], u8)> {
    let s = prefix.trim();
    if s.is_empty() {
        return None;
    }

    if let Some((ip_part, len_part)) = s.split_once('/') {
        let prefix_len: u8 = len_part.trim().parse().ok()?;
        if prefix_len > 32 {
            return None;
        }
        let octets = parse_dotted_octets(ip_part.trim(), true)?;
        let masked = apply_ipv4_mask(octets, prefix_len);
        return Some((masked, prefix_len));
    }

    let trimmed = s.trim_end_matches('.');
    if trimmed.is_empty() {
        return None;
    }
    let parts: Vec<&str> = trimmed.split('.').collect();
    if parts.is_empty() || parts.len() > 4 {
        return None;
    }
    let mut octets = [0u8; 4];
    for (i, part) in parts.iter().enumerate() {
        octets[i] = part.parse::<u8>().ok()?;
    }
    let prefix_len = (parts.len() as u8) * 8;
    Some((octets, prefix_len))
}

fn parse_dotted_octets(ip_str: &str, require_four: bool) -> Option<[u8; 4]> {
    let parts: Vec<&str> = ip_str.split('.').collect();
    if require_four && parts.len() != 4 {
        return None;
    }
    if parts.is_empty() || parts.len() > 4 {
        return None;
    }
    let mut out = [0u8; 4];
    for (i, p) in parts.iter().enumerate() {
        out[i] = p.parse::<u8>().ok()?;
    }
    Some(out)
}

fn ipv4_mask(prefix_len: u8) -> u32 {
    if prefix_len == 0 {
        0
    } else if prefix_len >= 32 {
        u32::MAX
    } else {
        !0u32 << (32 - prefix_len)
    }
}

fn apply_ipv4_mask(ip: [u8; 4], prefix_len: u8) -> [u8; 4] {
    let v = u32::from_be_bytes(ip) & ipv4_mask(prefix_len);
    v.to_be_bytes()
}

/// Returns `true` if `ip` belongs to the CIDR block `net/prefix_len`.
pub fn ipv4_in_cidr(ip: [u8; 4], net: [u8; 4], prefix_len: u8) -> bool {
    let mask = ipv4_mask(prefix_len);
    (u32::from_be_bytes(ip) & mask) == (u32::from_be_bytes(net) & mask)
}

/// Pure cross-platform matcher checking whether any non-loopback route indicates presence
/// on `prefix`:
/// 1. A direct subnet route matching `target_net/target_len` (e.g. `192.168.1.0/24`), OR
/// 2. A default route (`0.0.0.0/0`) whose `next_hop` falls within `target_net/target_len`
///    (handles both `192.168.1.254` bypass router and `192.168.1.1` main router).
pub fn routes_match_subnet(routes: &[Ipv4Route], prefix: &str) -> bool {
    let Some((target_net, target_len)) = parse_ipv4_prefix(prefix) else {
        return false;
    };

    for r in routes {
        if r.is_loopback || r.dest[0] == 127 || r.next_hop[0] == 127 {
            continue;
        }
        // Condition 1: direct route to the target subnet (same prefix length, matching network).
        if r.prefix_len == target_len && ipv4_in_cidr(r.dest, target_net, target_len) {
            return true;
        }
        // Condition 2: default route 0.0.0.0/0 with NextHop inside target subnet.
        if r.prefix_len == 0
            && r.dest == [0, 0, 0, 0]
            && r.next_hop != [0, 0, 0, 0]
            && ipv4_in_cidr(r.next_hop, target_net, target_len)
        {
            return true;
        }
    }
    false
}

/// Checks whether the current host is on the specified IPv4 subnet (e.g. `"192.168.1."` or `"192.168.1.0/24"`).
#[cfg(windows)]
pub fn is_on_subnet(prefix: &str) -> bool {
    use windows::Win32::NetworkManagement::IpHelper::{
        FreeMibTable, GetIpForwardTable2, MIB_IPFORWARD_TABLE2,
    };
    use windows::Win32::Networking::WinSock::AF_INET;

    const IF_TYPE_SOFTWARE_LOOPBACK: u64 = 24;

    let mut table: *mut MIB_IPFORWARD_TABLE2 = std::ptr::null_mut();
    let err = unsafe { GetIpForwardTable2(AF_INET, &mut table) };
    if err.is_err() || table.is_null() {
        return false;
    }

    let mut routes = Vec::new();
    unsafe {
        let count = (*table).NumEntries as usize;
        let rows = std::slice::from_raw_parts((*table).Table.as_ptr(), count);
        routes.reserve(count);
        for row in rows {
            let dest_b = row.DestinationPrefix.Prefix.Ipv4.sin_addr.S_un.S_un_b;
            let hop_b = row.NextHop.Ipv4.sin_addr.S_un.S_un_b;
            let if_type = (row.InterfaceLuid.Value >> 48) & 0xFFFF;
            let is_loopback = if_type == IF_TYPE_SOFTWARE_LOOPBACK || row.InterfaceIndex == 1;
            routes.push(Ipv4Route {
                dest: [dest_b.s_b1, dest_b.s_b2, dest_b.s_b3, dest_b.s_b4],
                prefix_len: row.DestinationPrefix.PrefixLength,
                next_hop: [hop_b.s_b1, hop_b.s_b2, hop_b.s_b3, hop_b.s_b4],
                is_loopback,
            });
        }
        FreeMibTable(table as *const _);
    }

    routes_match_subnet(&routes, prefix)
}

/// Non-Windows stub for [`is_on_subnet`]. Use [`routes_match_subnet`] for unit tests.
#[cfg(not(windows))]
pub fn is_on_subnet(_prefix: &str) -> bool {
    false
}

/// Event-driven network interface & route change watcher with built-in debouncing.
///
/// Automatically unregisters Win32 notifications and joins its debounce worker on `Drop`.
#[cfg(windows)]
pub struct SubnetWatcher {
    iface_handle: windows::Win32::Foundation::HANDLE,
    route_handle: Option<windows::Win32::Foundation::HANDLE>,
    ctx: Arc<WatcherSignal>,
    raw_ctx_ptr: *const WatcherSignal,
    worker: Option<std::thread::JoinHandle<()>>,
}

#[cfg(windows)]
unsafe impl Send for SubnetWatcher {}
#[cfg(windows)]
unsafe impl Sync for SubnetWatcher {}

#[cfg(windows)]
struct WatcherSignal {
    lock: Mutex<(bool, bool)>, // (dirty, stopped)
    cv: std::sync::Condvar,
}

#[cfg(windows)]
impl WatcherSignal {
    fn trigger(&self) {
        if let Ok(mut guard) = self.lock.lock() {
            guard.0 = true;
            self.cv.notify_one();
        }
    }
}

#[cfg(windows)]
impl SubnetWatcher {
    /// Starts watching IP interface and IPv4 route changes, invoking `on_change` after
    /// coalescing bursts for `debounce_ms` milliseconds.
    pub fn start<F>(debounce_ms: u64, on_change: F) -> Result<Self, String>
    where
        F: Fn() + Send + Sync + 'static,
    {
        use std::ffi::c_void;
        use std::time::Duration;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::NetworkManagement::IpHelper::{
            NotifyIpInterfaceChange, NotifyRouteChange2, MIB_IPFORWARD_ROW2, MIB_IPINTERFACE_ROW,
            MIB_NOTIFICATION_TYPE,
        };
        use windows::Win32::Networking::WinSock::{AF_INET, AF_UNSPEC};

        unsafe extern "system" fn iface_cb(
            caller_context: *const c_void,
            _row: *const MIB_IPINTERFACE_ROW,
            _notification_type: MIB_NOTIFICATION_TYPE,
        ) {
            if !caller_context.is_null() {
                let sig = &*(caller_context as *const WatcherSignal);
                sig.trigger();
            }
        }

        unsafe extern "system" fn route_cb(
            caller_context: *const c_void,
            _row: *const MIB_IPFORWARD_ROW2,
            _notification_type: MIB_NOTIFICATION_TYPE,
        ) {
            if !caller_context.is_null() {
                let sig = &*(caller_context as *const WatcherSignal);
                sig.trigger();
            }
        }

        let ctx = Arc::new(WatcherSignal {
            lock: Mutex::new((false, false)),
            cv: std::sync::Condvar::new(),
        });
        let worker_ctx = Arc::clone(&ctx);
        let debounce = Duration::from_millis(debounce_ms.max(20));

        let worker = std::thread::Builder::new()
            .name("ws-subnet-watch".to_string())
            .stack_size(128 * 1024)
            .spawn(move || loop {
                let mut guard = match worker_ctx.lock.lock() {
                    Ok(g) => g,
                    Err(_) => break,
                };
                while !guard.0 && !guard.1 {
                    guard = match worker_ctx.cv.wait(guard) {
                        Ok(g) => g,
                        Err(_) => return,
                    };
                }
                if guard.1 {
                    break;
                }
                guard.0 = false;
                drop(guard);

                // Coalesce rapid interface/route events during debounce window.
                std::thread::sleep(debounce);
                if let Ok(mut g) = worker_ctx.lock.lock() {
                    if g.1 {
                        break;
                    }
                    g.0 = false;
                }
                on_change();
            })
            .map_err(|e| format!("failed to spawn SubnetWatcher thread: {e}"))?;

        // Keep an Arc strong count alive across OS callbacks until Drop cancels them.
        let raw_ctx_ptr = Arc::into_raw(Arc::clone(&ctx));
        let mut iface_handle = HANDLE::default();
        let err = unsafe {
            NotifyIpInterfaceChange(
                AF_UNSPEC,
                Some(iface_cb),
                Some(raw_ctx_ptr as *const c_void),
                false,
                &mut iface_handle,
            )
        };
        if err.is_err() {
            unsafe {
                let _ = Arc::from_raw(raw_ctx_ptr);
            }
            if let Ok(mut g) = ctx.lock.lock() {
                g.1 = true;
                ctx.cv.notify_one();
            }
            let _ = worker.join();
            return Err(format!("NotifyIpInterfaceChange failed: {err:?}"));
        }

        let mut route_handle = HANDLE::default();
        let route_ok = unsafe {
            NotifyRouteChange2(
                AF_INET,
                Some(route_cb),
                raw_ctx_ptr as *const c_void,
                false,
                &mut route_handle,
            )
        }
        .is_ok();

        Ok(Self {
            iface_handle,
            route_handle: if route_ok { Some(route_handle) } else { None },
            ctx,
            raw_ctx_ptr,
            worker: Some(worker),
        })
    }
}

#[cfg(windows)]
impl Drop for SubnetWatcher {
    fn drop(&mut self) {
        use windows::Win32::NetworkManagement::IpHelper::CancelMibChangeNotify2;

        // Cancel OS callbacks first; CancelMibChangeNotify2 waits for in-flight callbacks to finish.
        unsafe {
            let _ = CancelMibChangeNotify2(self.iface_handle);
            if let Some(rh) = self.route_handle.take() {
                let _ = CancelMibChangeNotify2(rh);
            }
        }
        if let Ok(mut g) = self.ctx.lock.lock() {
            g.1 = true;
            self.ctx.cv.notify_one();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        unsafe {
            let _ = Arc::from_raw(self.raw_ctx_ptr);
        }
    }
}

/// Non-Windows no-op [`SubnetWatcher`] stub for cross-platform compilation/tests.
#[cfg(not(windows))]
pub struct SubnetWatcher;

#[cfg(not(windows))]
impl SubnetWatcher {
    pub fn start<F>(_debounce_ms: u64, _on_change: F) -> Result<Self, String>
    where
        F: Fn() + Send + Sync + 'static,
    {
        Ok(Self)
    }
}

// ============================================================================
// 3. WinHTTP Client + Immediate Cancellation
// ============================================================================

/// Parsed HTTP/HTTPS URL components.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedHttpUrl {
    pub https: bool,
    pub host: String,
    pub port: u16,
    pub path_and_query: String,
}

/// Parses an `http://` or `https://` URL into host, port, and path+query.
pub fn parse_http_url(url: &str) -> Result<ParsedHttpUrl, String> {
    let trimmed = url.trim();
    let (https, rest) = if let Some(r) = trimmed.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(format!("unsupported URL scheme: {url}"));
    };

    let (authority, path_and_query) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].to_string()),
        None => match rest.find('?') {
            Some(idx) => (&rest[..idx], format!("/{}", &rest[idx..])),
            None => (rest, "/".to_string()),
        },
    };
    if authority.is_empty() {
        return Err(format!("missing host in URL: {url}"));
    }

    let default_port = if https { 443 } else { 80 };
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        // IPv6 literal [::1]:8090
        let end = stripped
            .find(']')
            .ok_or_else(|| format!("unclosed IPv6 bracket in URL: {url}"))?;
        let host_str = &stripped[..end];
        let after = &stripped[end + 1..];
        let port = if let Some(p_str) = after.strip_prefix(':') {
            p_str
                .parse::<u16>()
                .map_err(|_| format!("invalid port in URL: {url}"))?
        } else if after.is_empty() {
            default_port
        } else {
            return Err(format!("invalid authority in URL: {url}"));
        };
        (host_str.to_string(), port)
    } else if let Some((h, p_str)) = authority.rsplit_once(':') {
        let port = p_str
            .parse::<u16>()
            .map_err(|_| format!("invalid port in URL: {url}"))?;
        (h.to_string(), port)
    } else {
        (authority.to_string(), default_port)
    };

    if host.is_empty() {
        return Err(format!("empty host in URL: {url}"));
    }

    Ok(ParsedHttpUrl {
        https,
        host,
        port,
        path_and_query,
    })
}

struct HttpCancelInner {
    aborted: AtomicBool,
    #[cfg(windows)]
    active_request: Mutex<Option<isize>>,
}

/// Thread-safe cancellation token for [`WinHttpClient::get_text`].
///
/// Calling [`HttpCancel::abort`] immediately closes the active WinHTTP request handle
/// (`WinHttpCloseHandle`), interrupting blocked long-polling requests without waiting for timeout.
#[derive(Clone)]
pub struct HttpCancel {
    inner: Arc<HttpCancelInner>,
}

impl Default for HttpCancel {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpCancel {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(HttpCancelInner {
                aborted: AtomicBool::new(false),
                #[cfg(windows)]
                active_request: Mutex::new(None),
            }),
        }
    }

    /// Marks this token aborted and immediately closes any active WinHTTP request handle.
    pub fn abort(&self) {
        self.inner.aborted.store(true, Ordering::SeqCst);
        #[cfg(windows)]
        {
            use std::ffi::c_void;
            use windows::Win32::Networking::WinHttp::WinHttpCloseHandle;

            if let Ok(mut slot) = self.inner.active_request.lock() {
                if let Some(raw) = slot.take() {
                    unsafe {
                        let _ = WinHttpCloseHandle(raw as *mut c_void);
                    }
                }
            }
        }
    }

    /// Resets the aborted flag so this token can be reused for a subsequent request.
    pub fn reset(&self) {
        self.inner.aborted.store(false, Ordering::SeqCst);
    }

    /// Returns `true` if [`HttpCancel::abort`] has been called.
    pub fn is_aborted(&self) -> bool {
        self.inner.aborted.load(Ordering::SeqCst)
    }
}

/// Lightweight, zero-proxy WinHTTP client (`WINHTTP_ACCESS_TYPE_NO_PROXY`).
///
/// Safe to share across threads (`Send + Sync`).
pub struct WinHttpClient {
    #[cfg(windows)]
    session: isize,
}

impl WinHttpClient {
    /// Creates a new WinHTTP session bypassing any system/PAC proxy (`WINHTTP_ACCESS_TYPE_NO_PROXY`).
    #[cfg(windows)]
    pub fn new() -> Result<Self, String> {
        use windows::core::{w, PCWSTR};
        use windows::Win32::Networking::WinHttp::{WinHttpOpen, WINHTTP_ACCESS_TYPE_NO_PROXY};

        let session = unsafe {
            WinHttpOpen(
                w!("WinShunPlugin/1.0"),
                WINHTTP_ACCESS_TYPE_NO_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            )
        };
        if session.is_null() {
            return Err(format!(
                "WinHttpOpen failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(Self {
            session: session as isize,
        })
    }

    /// Non-Windows stub constructor.
    #[cfg(not(windows))]
    pub fn new() -> Result<Self, String> {
        Ok(Self {})
    }

    /// Performs an HTTP(S) GET request, returning `(status_code, body_text)`.
    ///
    /// - Handles `204 No Content` immediately with an empty body.
    /// - Supports long-polling via `timeout_ms` (receive timeout) while keeping connect timeout
    ///   bounded (`min(timeout_ms, 5000)`).
    /// - Passing `Some(cancel)` lets another thread call `cancel.abort()` to immediately interrupt
    ///   the blocking WinHTTP call via `WinHttpCloseHandle`.
    #[cfg(windows)]
    pub fn get_text(
        &self,
        url: &str,
        timeout_ms: u32,
        cancel: Option<&HttpCancel>,
    ) -> Result<(u16, String), String> {
        self.request_text("GET", url, &[], None, timeout_ms, cancel)
    }

    /// Execute an HTTP request with optional custom headers and body via WinHTTP.
    #[cfg(windows)]
    pub fn request_text(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        req_body: Option<&[u8]>,
        timeout_ms: u32,
        cancel: Option<&HttpCancel>,
    ) -> Result<(u16, String), String> {
        use std::ffi::c_void;
        use windows::core::{HSTRING, PCWSTR};
        use windows::Win32::Networking::WinHttp::{
            WinHttpCloseHandle, WinHttpConnect, WinHttpOpenRequest, WinHttpQueryDataAvailable,
            WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
            WinHttpSetTimeouts, WINHTTP_FLAG_SECURE, WINHTTP_OPEN_REQUEST_FLAGS,
            WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
        };

        const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

        if cancel.is_some_and(|c| c.is_aborted()) {
            return Err("request cancelled".to_string());
        }

        let parsed = parse_http_url(url)?;
        let host_w = HSTRING::from(&parsed.host);
        let path_w = HSTRING::from(&parsed.path_and_query);

        struct HandleGuard(*mut c_void);
        impl Drop for HandleGuard {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    unsafe {
                        let _ = WinHttpCloseHandle(self.0);
                    }
                }
            }
        }

        let connect = unsafe {
            WinHttpConnect(
                self.session as *mut c_void,
                PCWSTR(host_w.as_ptr()),
                parsed.port,
                0,
            )
        };
        if connect.is_null() {
            return Err(format!(
                "WinHttpConnect failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        let _connect_guard = HandleGuard(connect);

        let flags = if parsed.https {
            WINHTTP_FLAG_SECURE
        } else {
            WINHTTP_OPEN_REQUEST_FLAGS(0)
        };
        let method_w = HSTRING::from(method);
        let request = unsafe {
            WinHttpOpenRequest(
                connect,
                PCWSTR(method_w.as_ptr()),
                PCWSTR(path_w.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                flags,
            )
        };
        if request.is_null() {
            return Err(format!(
                "WinHttpOpenRequest failed: {}",
                std::io::Error::last_os_error()
            ));
        }

        // Guard ensuring request handle is closed exactly once even if `cancel.abort()` races.
        struct RequestGuard<'a> {
            raw: isize,
            cancel: Option<&'a HttpCancel>,
        }
        impl Drop for RequestGuard<'_> {
            fn drop(&mut self) {
                if let Some(c) = self.cancel {
                    if let Ok(mut slot) = c.inner.active_request.lock() {
                        if slot.take().is_some() {
                            unsafe {
                                let _ = WinHttpCloseHandle(self.raw as *mut c_void);
                            }
                        }
                    }
                } else {
                    unsafe {
                        let _ = WinHttpCloseHandle(self.raw as *mut c_void);
                    }
                }
            }
        }

        if let Some(c) = cancel {
            let mut slot = c
                .inner
                .active_request
                .lock()
                .map_err(|_| "HttpCancel mutex poisoned".to_string())?;
            if c.is_aborted() {
                drop(slot);
                unsafe {
                    let _ = WinHttpCloseHandle(request);
                }
                return Err("request cancelled".to_string());
            }
            *slot = Some(request as isize);
        }
        let _req_guard = RequestGuard {
            raw: request as isize,
            cancel,
        };

        let recv_ms = timeout_ms.min(i32::MAX as u32) as i32;
        let conn_ms = timeout_ms.min(5000) as i32;
        unsafe {
            let _ = WinHttpSetTimeouts(request, conn_ms, conn_ms, conn_ms, recv_ms);
        }

        let hdr_u16: Vec<u16> = if headers.is_empty() {
            Vec::new()
        } else {
            let mut s = String::new();
            for (k, v) in headers {
                s.push_str(k);
                s.push_str(": ");
                s.push_str(v);
                s.push_str("\r\n");
            }
            s.encode_utf16().collect()
        };
        let hdr_slice = if hdr_u16.is_empty() {
            None
        } else {
            Some(hdr_u16.as_slice())
        };
        let (body_ptr, body_len) = match req_body {
            Some(b) if !b.is_empty() => (Some(b.as_ptr() as *const c_void), b.len() as u32),
            _ => (None, 0u32),
        };

        unsafe {
            WinHttpSendRequest(request, hdr_slice, body_ptr, body_len, body_len, 0).map_err(|e| {
                if cancel.is_some_and(|c| c.is_aborted()) {
                    "request cancelled".to_string()
                } else {
                    format!("WinHttpSendRequest failed: {e}")
                }
            })?;

            WinHttpReceiveResponse(request, std::ptr::null_mut()).map_err(|e| {
                if cancel.is_some_and(|c| c.is_aborted()) {
                    "request cancelled".to_string()
                } else {
                    format!("WinHttpReceiveResponse failed: {e}")
                }
            })?;
        }

        let mut status: u32 = 0;
        let mut status_len: u32 = std::mem::size_of::<u32>() as u32;
        unsafe {
            WinHttpQueryHeaders(
                request,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some(&mut status as *mut u32 as *mut c_void),
                &mut status_len,
                std::ptr::null_mut(),
            )
            .map_err(|e| format!("WinHttpQueryHeaders failed: {e}"))?;
        }

        if status == 204 {
            return Ok((204, String::new()));
        }

        let mut body = Vec::new();
        loop {
            if cancel.is_some_and(|c| c.is_aborted()) {
                return Err("request cancelled".to_string());
            }
            let mut avail: u32 = 0;
            unsafe {
                WinHttpQueryDataAvailable(request, &mut avail).map_err(|e| {
                    if cancel.is_some_and(|c| c.is_aborted()) {
                        "request cancelled".to_string()
                    } else {
                        format!("WinHttpQueryDataAvailable failed: {e}")
                    }
                })?;
            }
            if avail == 0 {
                break;
            }
            let chunk_len = avail as usize;
            if body.len().saturating_add(chunk_len) > MAX_BODY_BYTES {
                return Err("HTTP response exceeded 16MB limit".to_string());
            }
            let start = body.len();
            body.resize(start + chunk_len, 0);
            let mut read: u32 = 0;
            unsafe {
                WinHttpReadData(
                    request,
                    body[start..].as_mut_ptr() as *mut c_void,
                    avail,
                    &mut read,
                )
                .map_err(|e| {
                    if cancel.is_some_and(|c| c.is_aborted()) {
                        "request cancelled".to_string()
                    } else {
                        format!("WinHttpReadData failed: {e}")
                    }
                })?;
            }
            body.truncate(start + read as usize);
            if read == 0 {
                break;
            }
        }

        Ok((status as u16, String::from_utf8_lossy(&body).into_owned()))
    }

    /// Non-Windows stub for [`WinHttpClient::get_text`].
    #[cfg(not(windows))]
    pub fn get_text(
        &self,
        url: &str,
        timeout_ms: u32,
        cancel: Option<&HttpCancel>,
    ) -> Result<(u16, String), String> {
        self.request_text("GET", url, &[], None, timeout_ms, cancel)
    }

    #[cfg(not(windows))]
    pub fn request_text(
        &self,
        _method: &str,
        url: &str,
        _headers: &[(&str, &str)],
        _req_body: Option<&[u8]>,
        _timeout_ms: u32,
        cancel: Option<&HttpCancel>,
    ) -> Result<(u16, String), String> {
        if cancel.is_some_and(|c| c.is_aborted()) {
            return Err("request cancelled".to_string());
        }
        let _ = parse_http_url(url)?;
        Err("WinHttpClient::request_text is only available on Windows".to_string())
    }
}

#[cfg(windows)]
impl Drop for WinHttpClient {
    fn drop(&mut self) {
        use std::ffi::c_void;
        use windows::Win32::Networking::WinHttp::WinHttpCloseHandle;

        if self.session != 0 {
            unsafe {
                let _ = WinHttpCloseHandle(self.session as *mut c_void);
            }
        }
    }
}

// ============================================================================
// 4. System Theme & Data Directory Resolution
// ============================================================================

/// Returns `true` if the Windows shell/taskbar uses light theme
/// (`HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize\SystemUsesLightTheme != 0`).
#[cfg(windows)]
pub fn system_uses_light_theme() -> bool {
    use std::ffi::c_void;
    use windows::core::w;
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};

    let mut val: u32 = 1;
    let mut size: u32 = std::mem::size_of::<u32>() as u32;
    let ok = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("SystemUsesLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut val as *mut u32 as *mut c_void),
            Some(&mut size),
        )
    }
    .is_ok();
    if ok {
        val != 0
    } else {
        true
    }
}

/// Non-Windows stub for [`system_uses_light_theme`].
#[cfg(not(windows))]
pub fn system_uses_light_theme() -> bool {
    true
}

/// Resolves the plugin's persistent data directory using priority:
/// 1. `WS_DATA_DIR` environment variable
/// 2. `init_dir` (from WinShun `initialize.params.dataDir`)
/// 3. `%LOCALAPPDATA%\WinShun\plugins\<plugin_id>.data`
pub fn resolve_data_dir(plugin_id: &str, init_dir: Option<&str>) -> PathBuf {
    let env_ws = std::env::var("WS_DATA_DIR").ok();
    let env_local = std::env::var("LOCALAPPDATA")
        .ok()
        .or_else(|| std::env::var("XDG_DATA_HOME").ok())
        .or_else(|| std::env::var("HOME").ok());
    resolve_data_dir_with(
        plugin_id,
        env_ws.as_deref(),
        init_dir,
        env_local.as_deref(),
    )
}

/// Pure helper backing [`resolve_data_dir`] for deterministic cross-platform unit testing.
pub fn resolve_data_dir_with(
    plugin_id: &str,
    env_ws_data_dir: Option<&str>,
    init_dir: Option<&str>,
    local_app_data: Option<&str>,
) -> PathBuf {
    if let Some(dir) = env_ws_data_dir.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(dir);
    }
    if let Some(dir) = init_dir.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(dir);
    }
    let mut base = match local_app_data.map(str::trim).filter(|s| !s.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from("."),
    };
    base.push("WinShun");
    base.push("plugins");
    base.push(format!("{plugin_id}.data"));
    base
}


/// Clamp every pixel's alpha channel in a premultiplied 32-bit BGRA buffer to at least
/// `min_alpha`.
///
/// Used on `WS_EX_LAYERED` (`UpdateLayeredWindow(..., ULW_ALPHA)`) taskbar capsules so
/// transparent idle backgrounds and top/bottom Fitts's-law margins (`alpha == 0`) remain
/// 100% hit-testable (`alpha = 1`, ~0.39% opacity, visually indistinguishable) instead of
/// passing mouse hover/clicks through to `Shell_TrayWnd`.
pub fn clamp_bgra_min_alpha(bgra_bytes: &mut [u8], min_alpha: u8) {
    if min_alpha == 0 {
        return;
    }
    for px in bgra_bytes.chunks_exact_mut(4) {
        if px[3] < min_alpha {
            px[3] = min_alpha;
        }
    }
}


/// Which horizontal side of the Win11 taskbar our capsule group should dock onto.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskbarDockSide {
    /// Right-anchored beside `TrayNotifyWnd` (default on wide screens & left-aligned taskbars).
    Right,
    /// Left-anchored in the empty space left of centered icons (narrow laptop centered taskbar).
    Left,
}

/// Pure geometric decision for choosing [`TaskbarDockSide::Right`] vs [`TaskbarDockSide::Left`]
/// deterministically across independent WinShun taskbar plugin processes.
///
/// Returns `(dock_side, left_origin_px, center_right_px)`.
pub fn decide_taskbar_dock_side(
    tray_w: i32,
    notify_left: i32,
    rebar_right: i32,
    start_left: Option<i32>,
    centered_taskbar: bool,
    widgets_enabled: bool,
    scale: f32,
    gap: i32,
    total_widgets_w: i32,
    already_left: bool,
) -> (TaskbarDockSide, i32, i32) {
    let left_origin = if widgets_enabled {
        (160.0 * scale).round() as i32
    } else {
        (10.0 * scale).round() as i32
    };
    let is_centered = centered_taskbar
        && start_left.is_some_and(|sl| sl > (80.0 * scale).round() as i32);
    if !is_centered {
        return (TaskbarDockSide::Right, left_origin, rebar_right);
    }

    let sl = start_left.unwrap_or(0);
    // Win11 centers the icon strip symmetrically around `tray_w / 2`, so its right edge
    // mirrors `Start.left` across the taskbar midpoint.
    let center_right = (tray_w - sl).max(rebar_right);
    let right_avail = notify_left - center_right - gap * 2;
    let left_avail = sl - left_origin - gap;
    // Small hysteresis prevents width changes (e.g. "0 tok/s" <-> "1.74k tok/s") from
    // flipping between Left and Right when `right_avail` sits right on the boundary.
    let hysteresis = if already_left {
        (24.0 * scale).round() as i32
    } else {
        0
    };

    if right_avail < total_widgets_w + hysteresis && left_avail >= total_widgets_w {
        (TaskbarDockSide::Left, left_origin, center_right)
    } else {
        (TaskbarDockSide::Right, left_origin, center_right)
    }
}

/// Compute desired Windows 11 `TaskbarGlomLevel` (`0` = always combine, `2` = never combine)
/// from the primary taskbar's physical width and DPI:
/// - External 4K / wide display (`phys_w >= 3200` or logical width `>= 1700 DIP`) -> `2` (never combine);
/// - Built-in laptop / narrower display -> `0` (always combine).
pub fn desired_taskbar_combine_level(phys_w: i32, dpi: u32) -> u32 {
    let scale = dpi.max(96) as f32 / 96.0;
    let dip_w = phys_w as f32 / scale;
    if phys_w >= 3200 || dip_w >= 1700.0 {
        2
    } else {
        0
    }
}

/// Read a `REG_DWORD` value under `HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced`.
#[cfg(windows)]
pub fn read_explorer_advanced_dword(name: &str) -> Option<u32> {
    use windows::core::{w, HSTRING, PCWSTR};
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, REG_DWORD,
        REG_VALUE_TYPE,
    };

    let mut hkey = HKEY::default();
    let ok = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Advanced"),
            Some(0),
            KEY_READ,
            &mut hkey,
        )
    };
    if ok.is_err() {
        return None;
    }
    let val_w = HSTRING::from(name);
    let mut val_type = REG_VALUE_TYPE(0);
    let mut data: u32 = 0;
    let mut data_len: u32 = std::mem::size_of::<u32>() as u32;
    let res = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(val_w.as_ptr()),
            None,
            Some(&mut val_type),
            Some(&mut data as *mut u32 as *mut u8),
            Some(&mut data_len),
        )
    };
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    if res.is_ok() && val_type == REG_DWORD {
        Some(data)
    } else {
        None
    }
}

#[cfg(not(windows))]
pub fn read_explorer_advanced_dword(_name: &str) -> Option<u32> {
    None
}

/// Returns `true` when Windows 11 taskbar alignment is centered (`TaskbarAl != 0`, default `true`).
pub fn taskbar_is_centered() -> bool {
    read_explorer_advanced_dword("TaskbarAl")
        .map(|v| v != 0)
        .unwrap_or(true)
}

/// Returns `true` when the Windows 11 far-left Widgets button is enabled (`TaskbarDa == 1`).
pub fn taskbar_widgets_enabled() -> bool {
    read_explorer_advanced_dword("TaskbarDa") == Some(1)
}

/// Update `TaskbarGlomLevel` (`0` = always combine on laptop, `2` = never combine on 4K/wide)
/// and broadcast `WM_SETTINGCHANGE("TraySettings")` asynchronously on a background thread so
/// Win11 updates live without restarting `explorer.exe` or blocking the UI WndProc.
///
/// Returns `true` if the value actually changed and a live broadcast was scheduled.
#[cfg(windows)]
pub fn sync_taskbar_combine_for_display(phys_w: i32, dpi: u32) -> bool {
    if phys_w <= 0 {
        return false;
    }
    let want = desired_taskbar_combine_level(phys_w, dpi);
    if read_explorer_advanced_dword("TaskbarGlomLevel") == Some(want) {
        return false;
    }
    let _ = std::thread::Builder::new()
        .name("ws-taskbar-combine".to_string())
        .spawn(move || {
            use windows::core::{w, PCWSTR};
            use windows::Win32::Foundation::{LPARAM, WPARAM};
            use windows::Win32::System::Registry::{
                RegCloseKey, RegOpenKeyExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
                KEY_SET_VALUE, REG_DWORD,
            };
            use windows::Win32::UI::WindowsAndMessaging::{
                SendMessageTimeoutW, HWND_BROADCAST, SMTO_ABORTIFHUNG, WM_SETTINGCHANGE,
            };

            let mut hkey = HKEY::default();
            if unsafe {
                RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Advanced"),
                    Some(0),
                    KEY_SET_VALUE,
                    &mut hkey,
                )
            }
            .is_ok()
            {
                let bytes = want.to_le_bytes();
                let set_ok = unsafe {
                    RegSetValueExW(hkey, w!("TaskbarGlomLevel"), Some(0), REG_DWORD, Some(&bytes))
                }
                .is_ok();
                unsafe {
                    let _ = RegCloseKey(hkey);
                }
                if set_ok {
                    let param = w!("TraySettings");
                    let mut _out: usize = 0;
                    unsafe {
                        let _ = SendMessageTimeoutW(
                            HWND_BROADCAST,
                            WM_SETTINGCHANGE,
                            WPARAM(0),
                            LPARAM(PCWSTR(param.as_ptr()).0 as isize),
                            SMTO_ABORTIFHUNG,
                            1000,
                            Some(&mut _out),
                        );
                    }
                }
            }
        });
    true
}

#[cfg(not(windows))]
pub fn sync_taskbar_combine_for_display(_phys_w: i32, _dpi: u32) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_encoding_appends_nul() {
        let encoded = encode_utf16_nul("A中");
        assert_eq!(encoded, vec![0x0041, 0x4E2D, 0x0000]);
    }

    #[test]
    fn parse_prefix_variants() {
        assert_eq!(parse_ipv4_prefix("192.168.1."), Some(([192, 168, 1, 0], 24)));
        assert_eq!(parse_ipv4_prefix("192.168.1"), Some(([192, 168, 1, 0], 24)));
        assert_eq!(
            parse_ipv4_prefix("192.168.1.0/24"),
            Some(([192, 168, 1, 0], 24))
        );
        assert_eq!(
            parse_ipv4_prefix("192.168.1.100/24"),
            Some(([192, 168, 1, 0], 24))
        );
        assert_eq!(parse_ipv4_prefix("172.16."), Some(([172, 16, 0, 0], 16)));
        assert_eq!(parse_ipv4_prefix("10."), Some(([10, 0, 0, 0], 8)));
        assert_eq!(parse_ipv4_prefix(""), None);
        assert_eq!(parse_ipv4_prefix("192.168.1.0/33"), None);
    }

    #[test]
    fn subnet_matching_direct_and_bypass_and_main_gateway() {
        // Case 1: direct /24 route on non-loopback WLAN + bypass router 192.168.1.254
        let office_bypass = vec![
            Ipv4Route {
                dest: [192, 168, 1, 0],
                prefix_len: 24,
                next_hop: [0, 0, 0, 0],
                is_loopback: false,
            },
            Ipv4Route {
                dest: [0, 0, 0, 0],
                prefix_len: 0,
                next_hop: [192, 168, 1, 254],
                is_loopback: false,
            },
        ];
        assert!(routes_match_subnet(&office_bypass, "192.168.1."));
        assert!(routes_match_subnet(&office_bypass, "192.168.1.0/24"));
        assert!(!routes_match_subnet(&office_bypass, "10.0.0."));

        // Case 2: only default route via main router 192.168.1.1 (no explicit /24 row)
        let main_gw_only = vec![Ipv4Route {
            dest: [0, 0, 0, 0],
            prefix_len: 0,
            next_hop: [192, 168, 1, 1],
            is_loopback: false,
        }];
        assert!(routes_match_subnet(&main_gw_only, "192.168.1."));

        // Case 3: only default route via bypass router 192.168.1.254
        let bypass_gw_only = vec![Ipv4Route {
            dest: [0, 0, 0, 0],
            prefix_len: 0,
            next_hop: [192, 168, 1, 254],
            is_loopback: false,
        }];
        assert!(routes_match_subnet(&bypass_gw_only, "192.168.1."));

        // Case 4: home LAN + a single /32 static host route to 192.168.1.1 must NOT match /24!
        let home_with_host_route = vec![
            Ipv4Route {
                dest: [10, 0, 0, 0],
                prefix_len: 24,
                next_hop: [0, 0, 0, 0],
                is_loopback: false,
            },
            Ipv4Route {
                dest: [0, 0, 0, 0],
                prefix_len: 0,
                next_hop: [10, 0, 0, 1],
                is_loopback: false,
            },
            Ipv4Route {
                dest: [192, 168, 1, 1],
                prefix_len: 32,
                next_hop: [10, 0, 0, 2],
                is_loopback: false,
            },
        ];
        assert!(!routes_match_subnet(&home_with_host_route, "192.168.1."));
        assert!(routes_match_subnet(&home_with_host_route, "10.0.0."));

        // Case 5: loopback route is ignored
        let loopback_only = vec![Ipv4Route {
            dest: [192, 168, 1, 0],
            prefix_len: 24,
            next_hop: [0, 0, 0, 0],
            is_loopback: true,
        }];
        assert!(!routes_match_subnet(&loopback_only, "192.168.1."));
    }

    #[test]
    fn parse_http_url_cases() {
        let u = parse_http_url("http://192.168.1.1:8090/api/widget/wait?rev=42&timeout=25").unwrap();
        assert!(!u.https);
        assert_eq!(u.host, "192.168.1.1");
        assert_eq!(u.port, 8090);
        assert_eq!(u.path_and_query, "/api/widget/wait?rev=42&timeout=25");

        let u2 = parse_http_url("https://example.com").unwrap();
        assert!(u2.https);
        assert_eq!(u2.host, "example.com");
        assert_eq!(u2.port, 443);
        assert_eq!(u2.path_and_query, "/");

        assert!(parse_http_url("ftp://example.com").is_err());
    }

    #[test]
    fn http_cancel_state_transitions() {
        let c = HttpCancel::new();
        assert!(!c.is_aborted());
        c.abort();
        assert!(c.is_aborted());
        let client = WinHttpClient::new().unwrap();
        let err = client
            .get_text("http://192.168.1.1:8090/api/widget/summary", 1000, Some(&c))
            .unwrap_err();
        assert!(err.contains("cancelled"));
        c.reset();
        assert!(!c.is_aborted());
    }

    #[test]
    fn data_dir_resolution_priority() {
        let p1 = resolve_data_dir_with(
            "libo0118.cpe-traffic",
            Some("/env/ws_data"),
            Some("/init/data"),
            Some("/local/app"),
        );
        assert_eq!(p1, PathBuf::from("/env/ws_data"));

        let p2 = resolve_data_dir_with(
            "libo0118.cpe-traffic",
            Some("   "),
            Some("/init/data"),
            Some("/local/app"),
        );
        assert_eq!(p2, PathBuf::from("/init/data"));

        let p3 = resolve_data_dir_with(
            "libo0118.cpe-traffic",
            None,
            None,
            Some("/local/app"),
        );
        assert_eq!(
            p3,
            PathBuf::from("/local/app/WinShun/plugins/libo0118.cpe-traffic.data")
        );
    }

    #[test]
    fn clamp_bgra_min_alpha_raises_transparent_pixels_without_altering_visible_ones() {
        let mut buf = vec![
            0, 0, 0, 0,       // fully transparent -> alpha raised to 1
            10, 20, 30, 128,  // visible premultiplied pixel -> untouched
            5, 5, 5, 1,       // already at floor -> untouched
            0, 0, 0, 0,       // trailing transparent -> alpha raised to 1
        ];
        clamp_bgra_min_alpha(&mut buf, 1);
        assert_eq!(
            buf,
            vec![0, 0, 0, 1, 10, 20, 30, 128, 5, 5, 5, 1, 0, 0, 0, 1]
        );

        let mut untouched = vec![0, 0, 0, 0];
        clamp_bgra_min_alpha(&mut untouched, 0);
        assert_eq!(untouched, vec![0, 0, 0, 0]);
    }

    #[test]
    fn dock_side_moves_left_on_narrow_centered_laptop_and_stays_right_on_4k_or_left_align() {
        // 1. Laptop 2560x1600 @ 200% (1280 DIP), centered icons (Start.left = 463 DIP -> phys 926),
        //    TrayNotifyWnd.left = 896 DIP (phys 1792), 2 widgets total = 192 DIP (phys 384).
        let (side, left_origin, center_right) = decide_taskbar_dock_side(
            2560, 1792, 1280, Some(926), true, false, 2.0, 8, 384, false,
        );
        assert_eq!(side, TaskbarDockSide::Left);
        assert_eq!(left_origin, 20);
        assert_eq!(center_right, 1634);

        // 2. External 4K 3840x2160 @ 175% (2194 DIP), centered (Start.left = 748 DIP -> phys 1309),
        //    TrayNotifyWnd.left = 1820 DIP (phys 3185), 2 widgets total = 192 DIP (phys 336).
        let (side_4k, _, _) = decide_taskbar_dock_side(
            3840, 3185, 1703, Some(1309), true, false, 1.75, 7, 336, false,
        );
        assert_eq!(side_4k, TaskbarDockSide::Right);

        // 3. Left-aligned taskbar (TaskbarAl=0): always Right.
        let (side_left_al, _, _) = decide_taskbar_dock_side(
            2560, 1792, 1280, Some(0), false, false, 2.0, 8, 384, false,
        );
        assert_eq!(side_left_al, TaskbarDockSide::Right);

        // 4. Widgets enabled (TaskbarDa=1) on laptop: left_origin reserves 160 DIP (320 px),
        //    still fits 384 px inside 926 - 320 - 8 = 598 px!
        let (side_w, origin_w, _) = decide_taskbar_dock_side(
            2560, 1792, 1280, Some(926), true, true, 2.0, 8, 384, false,
        );
        assert_eq!(side_w, TaskbarDockSide::Left);
        assert_eq!(origin_w, 320);

        // 5. Boundary hysteresis: when right_avail sits just above total_widgets_w (within 24 DIP),
        //    stay Left if already_left=true, stay Right if already_left=false.
        //    tray=2560, start=1040 -> center_right=1520, notify=1936 -> right_avail = 416 - 16 = 400.
        //    total_widgets_w = 384 -> right_avail (400) >= 384, < 384 + 48 (432).
        let (h_right, _, _) = decide_taskbar_dock_side(
            2560, 1936, 1280, Some(1040), true, false, 2.0, 8, 384, false,
        );
        let (h_left, _, _) = decide_taskbar_dock_side(
            2560, 1936, 1280, Some(1040), true, false, 2.0, 8, 384, true,
        );
        assert_eq!(h_right, TaskbarDockSide::Right);
        assert_eq!(h_left, TaskbarDockSide::Left);
    }

    #[test]
    fn desired_taskbar_combine_level_distinguishes_4k_from_laptop() {
        // Laptop 2560x1600 @ 200% (1280 DIP) -> Always combine (0)
        assert_eq!(desired_taskbar_combine_level(2560, 192), 0);
        // External 4K 3840x2160 @ 175% (2194 DIP) -> Never combine (2)
        assert_eq!(desired_taskbar_combine_level(3840, 168), 2);
        // 4K @ 200% (1920 DIP) -> Never combine (2)
        assert_eq!(desired_taskbar_combine_level(3840, 192), 2);
        // 1920x1080 @ 100% (1920 DIP) -> Never combine (2)
        assert_eq!(desired_taskbar_combine_level(1920, 96), 2);
        // 1920x1080 @ 125% (1536 DIP) -> Always combine (0)
        assert_eq!(desired_taskbar_combine_level(1920, 120), 0);
    }
}
