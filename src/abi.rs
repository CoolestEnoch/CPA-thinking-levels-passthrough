use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::{c_void, CString};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::raw::c_char;
use std::ptr;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub const ABI_VERSION: u32 = 1;
pub const PROBE_DEPTH_HEADER: &str = "X-CPA-Thinking-Probe-Depth";

const MAX_DIRECT_HEADER_BYTES: usize = 64 * 1024;
const MAX_DIRECT_BODY_BYTES: usize = 16 * 1024 * 1024;

#[repr(C)]
pub struct CliproxyBuffer {
    pub ptr: *mut u8,
    pub len: usize,
}

pub type HostCall = unsafe extern "C" fn(
    *mut c_void,
    *const c_char,
    *const u8,
    usize,
    *mut CliproxyBuffer,
) -> i32;
pub type HostFree = unsafe extern "C" fn(*mut c_void, usize);
pub type PluginCall =
    unsafe extern "C" fn(*const c_char, *const u8, usize, *mut CliproxyBuffer) -> i32;
pub type PluginFree = unsafe extern "C" fn(*mut c_void, usize);
pub type PluginShutdown = unsafe extern "C" fn();

#[repr(C)]
pub struct CliproxyHostApi {
    pub abi_version: u32,
    pub host_ctx: *mut c_void,
    pub call: Option<HostCall>,
    pub free_buffer: Option<HostFree>,
}

#[repr(C)]
pub struct CliproxyPluginApi {
    pub abi_version: u32,
    pub call: Option<PluginCall>,
    pub free_buffer: Option<PluginFree>,
    pub shutdown: Option<PluginShutdown>,
}

static STORED_HOST: AtomicPtr<CliproxyHostApi> = AtomicPtr::new(ptr::null_mut());

pub fn store_host(host: *const CliproxyHostApi) {
    STORED_HOST.store(host as *mut CliproxyHostApi, Ordering::SeqCst);
}

pub fn clear_host() {
    STORED_HOST.store(ptr::null_mut(), Ordering::SeqCst);
}

pub fn write_buffer(response: *mut CliproxyBuffer, payload: &[u8]) {
    if response.is_null() {
        return;
    }
    let mut owned = payload.to_vec();
    owned.shrink_to_fit();
    let len = owned.len();
    let ptr = owned.as_mut_ptr();
    std::mem::forget(owned);
    unsafe {
        (*response).ptr = ptr;
        (*response).len = len;
    }
}

pub unsafe fn free_owned_buffer(ptr: *mut c_void, len: usize) {
    if !ptr.is_null() {
        let _ = Vec::from_raw_parts(ptr as *mut u8, len, len);
    }
}

#[derive(Deserialize)]
struct HostEnvelope<T> {
    ok: bool,
    result: Option<T>,
    error: Option<HostError>,
}

#[derive(Deserialize)]
struct HostError {
    code: Option<String>,
    message: Option<String>,
}

#[derive(Serialize)]
struct HostHttpRequest<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    host_callback_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    operation_id: Option<&'a str>,
    method: &'a str,
    url: &'a str,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    headers: BTreeMap<String, Vec<String>>,
}

#[derive(Serialize)]
struct HostHttpOperationOpenRequest<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    host_callback_id: Option<&'a str>,
}

#[derive(Deserialize)]
struct HostHttpOperationOpenResult {
    #[serde(alias = "OperationID", alias = "operation_id", default)]
    operation_id: String,
}

#[derive(Serialize)]
struct HostHttpCancelRequest<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    host_callback_id: Option<&'a str>,
    operation_id: &'a str,
}

#[derive(Deserialize)]
struct HostHttpResult {
    #[serde(alias = "StatusCode", alias = "status_code", default)]
    status_code: u16,
    #[serde(alias = "Body", alias = "body", default)]
    body: Option<String>,
}

#[derive(Serialize)]
struct HostLogRequest<'a> {
    level: &'a str,
    message: &'a str,
    fields: BTreeMap<&'static str, String>,
}

pub fn call_host_raw(method: &str, payload: &[u8]) -> Result<Vec<u8>, String> {
    let host_ptr = STORED_HOST.load(Ordering::SeqCst);
    if host_ptr.is_null() {
        return Err("host API is not initialized".to_string());
    }
    let method_cstr = CString::new(method).map_err(|e| format!("invalid host method: {e}"))?;
    let mut out = CliproxyBuffer {
        ptr: ptr::null_mut(),
        len: 0,
    };

    unsafe {
        let host = &*host_ptr;
        let call = host
            .call
            .ok_or_else(|| "host.call callback is missing".to_string())?;
        let rc = call(
            host.host_ctx,
            method_cstr.as_ptr(),
            payload.as_ptr(),
            payload.len(),
            &mut out,
        );
        let bytes = if !out.ptr.is_null() && out.len > 0 {
            let slice = std::slice::from_raw_parts(out.ptr, out.len);
            let copied = slice.to_vec();
            if let Some(free_fn) = host.free_buffer {
                free_fn(out.ptr as *mut c_void, out.len);
            }
            copied
        } else {
            if !out.ptr.is_null() {
                if let Some(free_fn) = host.free_buffer {
                    free_fn(out.ptr as *mut c_void, out.len);
                }
            }
            Vec::new()
        };
        if rc != 0 {
            return Err(format!(
                "host callback {method} returned non-zero status {rc}: {}",
                String::from_utf8_lossy(&bytes)
            ));
        }
        Ok(bytes)
    }
}

fn open_http_operation(host_callback_id: Option<&str>) -> Option<String> {
    let req = HostHttpOperationOpenRequest {
        host_callback_id: host_callback_id.filter(|s| !s.is_empty()),
    };
    let payload = serde_json::to_vec(&req).ok()?;
    let resp = call_host_raw("host.http.operation_open", &payload).ok()?;
    let env: HostEnvelope<HostHttpOperationOpenResult> = serde_json::from_slice(&resp).ok()?;
    if !env.ok {
        return None;
    }
    let op_id = env.result?.operation_id.trim().to_string();
    (!op_id.is_empty()).then_some(op_id)
}

fn cancel_http_operation(operation_id: &str, host_callback_id: Option<&str>) {
    let req = HostHttpCancelRequest {
        host_callback_id: host_callback_id.filter(|s| !s.is_empty()),
        operation_id,
    };
    if let Ok(payload) = serde_json::to_vec(&req) {
        let _ = call_host_raw("host.http.cancel", &payload);
    }
}

/// 构造用于上游 `/v1/models` 探测的净化请求头：
/// - 显式要求 `Accept-Encoding: identity`，避免上游 CPA 默认启用 zstd/gzip 压缩造成解码差异；
/// - 过滤 `$HEADER` 动态占位符，以及会改变上游 CPA `/v1/models` 响应格式的 `Anthropic-Version`、`Anthropic-Beta`、
///   `claude-cli`/`grok-shell` User-Agent；
/// - 附带 `X-CPA-Thinking-Probe-Depth` 防止级联成环。
pub fn build_probe_headers(
    api_key: Option<&str>,
    extra_headers: &BTreeMap<String, String>,
    probe_depth: u8,
) -> BTreeMap<String, Vec<String>> {
    let mut headers = BTreeMap::new();
    headers.insert("Accept".to_string(), vec!["application/json".to_string()]);
    headers.insert("Accept-Encoding".to_string(), vec!["identity".to_string()]);

    for (k, v) in extra_headers {
        let key = k.trim();
        let val = v.trim();
        if key.is_empty() || val.is_empty() || val.starts_with('$') {
            continue;
        }
        if key.eq_ignore_ascii_case("accept-encoding")
            || key.eq_ignore_ascii_case("anthropic-version")
            || key.eq_ignore_ascii_case("anthropic-beta")
            || key.eq_ignore_ascii_case("host")
            || key.eq_ignore_ascii_case("connection")
            || key.eq_ignore_ascii_case("content-length")
            || key.eq_ignore_ascii_case("transfer-encoding")
            || key.eq_ignore_ascii_case(PROBE_DEPTH_HEADER)
        {
            continue;
        }
        if key.eq_ignore_ascii_case("user-agent") {
            let lower = val.to_ascii_lowercase();
            if lower.starts_with("claude-cli") || lower.contains("grok-shell") {
                continue;
            }
        }
        headers.insert(key.to_string(), vec![val.to_string()]);
    }

    if let Some(key) = api_key {
        let trimmed = key.trim();
        if !trimmed.is_empty()
            && !headers
                .keys()
                .any(|k| k.eq_ignore_ascii_case("authorization"))
        {
            headers.insert(
                "Authorization".to_string(),
                vec![format!("Bearer {trimmed}")],
            );
        }
    }

    if probe_depth > 0 {
        headers.insert(
            PROBE_DEPTH_HEADER.to_string(),
            vec![probe_depth.to_string()],
        );
    }

    headers
}

pub struct HttpProbeOptions<'a> {
    pub url: &'a str,
    pub api_key: Option<&'a str>,
    pub extra_headers: &'a BTreeMap<String, String>,
    pub host_callback_id: Option<&'a str>,
    pub timeout: Duration,
    pub probe_depth: u8,
    pub prefer_direct_plain_http: bool,
    pub fallback_direct_on_error: bool,
}

pub fn host_http_get(
    url: &str,
    api_key: Option<&str>,
    extra_headers: &BTreeMap<String, String>,
    host_callback_id: Option<&str>,
) -> Result<(u16, Vec<u8>), String> {
    host_http_get_with_timeout(
        url,
        api_key,
        extra_headers,
        host_callback_id,
        Duration::from_secs(8),
    )
}

pub fn host_http_get_with_timeout(
    url: &str,
    api_key: Option<&str>,
    extra_headers: &BTreeMap<String, String>,
    host_callback_id: Option<&str>,
    timeout: Duration,
) -> Result<(u16, Vec<u8>), String> {
    host_http_get_with_options(&HttpProbeOptions {
        url,
        api_key,
        extra_headers,
        host_callback_id,
        timeout,
        probe_depth: 1,
        prefer_direct_plain_http: false,
        fallback_direct_on_error: false,
    })
}

pub fn host_http_get_with_options(opts: &HttpProbeOptions<'_>) -> Result<(u16, Vec<u8>), String> {
    let headers = build_probe_headers(opts.api_key, opts.extra_headers, opts.probe_depth);
    let is_plain_http = opts.url.trim().starts_with("http://");

    if opts.prefer_direct_plain_http && is_plain_http {
        if let Ok(res) = direct_http_get_plain(opts.url, &headers, opts.timeout) {
            return Ok(res);
        }
    }

    match call_host_http_do(opts.url, &headers, opts.host_callback_id, opts.timeout) {
        Ok(res) => Ok(res),
        Err(host_err) => {
            if opts.fallback_direct_on_error && !opts.prefer_direct_plain_http && is_plain_http {
                let fallback_timeout = opts.timeout.min(Duration::from_secs(5));
                if let Ok(res) = direct_http_get_plain(opts.url, &headers, fallback_timeout) {
                    return Ok(res);
                }
            }
            Err(host_err)
        }
    }
}

fn call_host_http_do(
    url: &str,
    headers: &BTreeMap<String, Vec<String>>,
    host_callback_id: Option<&str>,
    timeout: Duration,
) -> Result<(u16, Vec<u8>), String> {
    let cb = host_callback_id.filter(|s| !s.is_empty());
    let op_id = if !timeout.is_zero() {
        open_http_operation(cb)
    } else {
        None
    };

    let done_signal = Arc::new((Mutex::new(false), Condvar::new()));
    let timer_handle = op_id.as_ref().map(|oid| {
        let oid_owned = oid.clone();
        let cb_owned = cb.map(ToOwned::to_owned);
        let sig = Arc::clone(&done_signal);
        std::thread::spawn(move || {
            let (lock, cvar) = &*sig;
            let guard = match lock.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            let (finished, _) = match cvar.wait_timeout_while(guard, timeout, |done| !*done) {
                Ok(res) => res,
                Err(e) => e.into_inner(),
            };
            if !*finished {
                cancel_http_operation(&oid_owned, cb_owned.as_deref());
            }
        })
    });

    let req = HostHttpRequest {
        host_callback_id: cb,
        operation_id: op_id.as_deref(),
        method: "GET",
        url,
        headers: headers.clone(),
    };
    let req_bytes = serde_json::to_vec(&req)
        .map_err(|e| format!("failed to serialize host.http.do request: {e}"))?;
    let resp_result = call_host_raw("host.http.do", &req_bytes);

    {
        let (lock, cvar) = &*done_signal;
        if let Ok(mut done) = lock.lock() {
            *done = true;
            cvar.notify_all();
        }
    }
    if let Some(handle) = timer_handle {
        let _ = handle.join();
    }

    let resp_bytes = resp_result?;
    let env: HostEnvelope<HostHttpResult> = serde_json::from_slice(&resp_bytes)
        .map_err(|e| format!("failed to decode host.http.do envelope: {e}"))?;
    if !env.ok {
        let msg = env
            .error
            .and_then(|err| match (err.code, err.message) {
                (Some(c), Some(m)) => Some(format!("{c}: {m}")),
                (None, Some(m)) => Some(m),
                (Some(c), None) => Some(c),
                (None, None) => None,
            })
            .unwrap_or_else(|| "unknown host.http.do error".to_string());
        return Err(msg);
    }
    let result = env
        .result
        .ok_or_else(|| "host.http.do returned empty result".to_string())?;
    let body = match result.body {
        Some(b64) if !b64.is_empty() => BASE64
            .decode(b64.as_bytes())
            .map_err(|e| format!("failed to base64-decode host.http.do body: {e}"))?,
        _ => Vec::new(),
    };
    Ok((result.status_code, body))
}

/// 纯标准库 HTTP/1.1 直连 GET：用于上游明确配置 `proxy-url: "direct"/"none"`（或全局代理无法访问局域网 CPA1/vLLM）时的回退。
pub fn direct_http_get_plain(
    url: &str,
    headers: &BTreeMap<String, Vec<String>>,
    timeout: Duration,
) -> Result<(u16, Vec<u8>), String> {
    let rest = url
        .trim()
        .strip_prefix("http://")
        .ok_or_else(|| "direct HTTP fallback only supports http:// URLs".to_string())?;
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let (connect_addr, host_header) = parse_http_host_port(host_port)?;

    let deadline = Instant::now() + timeout.max(Duration::from_millis(200));
    let addrs: Vec<_> = connect_addr
        .to_socket_addrs()
        .map_err(|e| format!("resolve {connect_addr}: {e}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("no addresses resolved for {connect_addr}"));
    }

    let mut stream = None;
    let mut last_err = None;
    for addr in addrs {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(format!("connect timeout to {connect_addr}"));
        }
        match TcpStream::connect_timeout(&addr, remaining) {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let mut stream = stream.ok_or_else(|| {
        format!(
            "connect {connect_addr} failed: {}",
            last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "unknown error".to_string())
        )
    })?;

    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(format!("timeout before writing request to {connect_addr}"));
    }
    let _ = stream.set_write_timeout(Some(remaining));
    let _ = stream.set_read_timeout(Some(remaining));

    let mut wire = String::with_capacity(256);
    wire.push_str("GET ");
    wire.push_str(path);
    wire.push_str(" HTTP/1.1\r\nHost: ");
    wire.push_str(&host_header);
    wire.push_str("\r\nConnection: close\r\n");
    for (k, vals) in headers {
        if k.contains('\r') || k.contains('\n') {
            continue;
        }
        for v in vals {
            if v.contains('\r') || v.contains('\n') {
                continue;
            }
            wire.push_str(k);
            wire.push_str(": ");
            wire.push_str(v);
            wire.push_str("\r\n");
        }
    }
    wire.push_str("\r\n");

    stream
        .write_all(wire.as_bytes())
        .map_err(|e| format!("write direct HTTP request: {e}"))?;

    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let header_end;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("direct HTTP read timeout".to_string());
        }
        let _ = stream.set_read_timeout(Some(remaining));
        let n = stream
            .read(&mut tmp)
            .map_err(|e| format!("read direct HTTP headers: {e}"))?;
        if n == 0 {
            return Err("unexpected EOF while reading direct HTTP headers".to_string());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_crlf_crlf(&buf) {
            header_end = pos;
            break;
        }
        if buf.len() > MAX_DIRECT_HEADER_BYTES {
            return Err("direct HTTP headers exceed maximum size".to_string());
        }
    }

    let header_str = std::str::from_utf8(&buf[..header_end])
        .map_err(|_| "direct HTTP headers are not valid UTF-8".to_string())?;
    let mut lines = header_str.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| "empty direct HTTP status line".to_string())?;
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("invalid direct HTTP status line: {status_line}"))?;

    let mut is_chunked = false;
    let mut content_length: Option<usize> = None;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("transfer-encoding")
                && value.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            } else if name.trim().eq_ignore_ascii_case("content-length") {
                if let Ok(len) = value.trim().parse::<usize>() {
                    content_length = Some(len);
                }
            }
        }
    }

    let mut raw_body = buf[header_end + 4..].to_vec();
    if let Some(expected) = content_length {
        if expected > MAX_DIRECT_BODY_BYTES {
            return Err("direct HTTP response body exceeds maximum size".to_string());
        }
        while raw_body.len() < expected {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("direct HTTP body read timeout".to_string());
            }
            let _ = stream.set_read_timeout(Some(remaining));
            let n = stream
                .read(&mut tmp)
                .map_err(|e| format!("read direct HTTP body: {e}"))?;
            if n == 0 {
                break;
            }
            raw_body.extend_from_slice(&tmp[..n]);
        }
        raw_body.truncate(expected);
        return Ok((status_code, raw_body));
    }

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("direct HTTP body read timeout".to_string());
        }
        let _ = stream.set_read_timeout(Some(remaining));
        let n = stream
            .read(&mut tmp)
            .map_err(|e| format!("read direct HTTP body: {e}"))?;
        if n == 0 {
            break;
        }
        if raw_body.len() + n > MAX_DIRECT_BODY_BYTES {
            return Err("direct HTTP response body exceeds maximum size".to_string());
        }
        raw_body.extend_from_slice(&tmp[..n]);
    }

    let body = if is_chunked {
        decode_chunked_body(&raw_body)?
    } else {
        raw_body
    };
    Ok((status_code, body))
}

fn parse_http_host_port(host_port: &str) -> Result<(String, String), String> {
    let trimmed = host_port.trim();
    if trimmed.is_empty() {
        return Err("empty host in URL".to_string());
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let close = rest
            .find(']')
            .ok_or_else(|| format!("unclosed IPv6 literal in URL: {trimmed}"))?;
        let host = &rest[..close];
        let after = &rest[close + 1..];
        if let Some(port) = after.strip_prefix(':') {
            Ok((format!("[{host}]:{port}"), format!("[{host}]:{port}")))
        } else {
            Ok((format!("[{host}]:80"), format!("[{host}]")))
        }
    } else if let Some((host, port)) = trimmed.rsplit_once(':') {
        Ok((format!("{host}:{port}"), format!("{host}:{port}")))
    } else {
        Ok((format!("{trimmed}:80"), trimmed.to_string()))
    }
}

fn find_crlf_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn decode_chunked_body(raw: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(raw.len());
    let mut pos = 0;
    while pos < raw.len() {
        let line_end = raw[pos..]
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| "malformed chunked response: missing CRLF".to_string())?;
        let size_line = std::str::from_utf8(&raw[pos..pos + line_end])
            .map_err(|_| "invalid UTF-8 in chunk size".to_string())?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let chunk_size = usize::from_str_radix(size_hex, 16)
            .map_err(|e| format!("invalid chunk size '{size_hex}': {e}"))?;
        pos += line_end + 2;
        if chunk_size == 0 {
            break;
        }
        if pos + chunk_size > raw.len() {
            return Err("truncated chunked response body".to_string());
        }
        out.extend_from_slice(&raw[pos..pos + chunk_size]);
        pos += chunk_size;
        if raw.get(pos..pos + 2) == Some(b"\r\n") {
            pos += 2;
        }
    }
    Ok(out)
}

pub fn host_log(level: &str, message: &str) {
    let mut fields = BTreeMap::new();
    fields.insert("plugin", "thinking-levels-passthrough".to_string());
    let req = HostLogRequest {
        level,
        message,
        fields,
    };
    if let Ok(payload) = serde_json::to_vec(&req) {
        let _ = call_host_raw("host.log", &payload);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn sanitizes_probe_headers_for_cpa_cascade() {
        let mut extra = BTreeMap::new();
        extra.insert("Accept-Encoding".into(), "zstd, gzip".into());
        extra.insert("Anthropic-Version".into(), "2023-06-01".into());
        extra.insert("Anthropic-Beta".into(), "claude-code-2025".into());
        extra.insert("User-Agent".into(), "claude-cli/2.1.0".into());
        extra.insert("X-Dynamic".into(), "$CLIENT_HEADER".into());
        extra.insert("X-Custom".into(), "keep-me".into());

        let headers = build_probe_headers(Some("sk-test"), &extra, 2);
        assert_eq!(headers.get("Accept-Encoding"), Some(&vec!["identity".into()]));
        assert_eq!(headers.get("Authorization"), Some(&vec!["Bearer sk-test".into()]));
        assert_eq!(headers.get("X-Custom"), Some(&vec!["keep-me".into()]));
        assert_eq!(headers.get(PROBE_DEPTH_HEADER), Some(&vec!["2".into()]));
        assert!(!headers.contains_key("Anthropic-Version"));
        assert!(!headers.contains_key("Anthropic-Beta"));
        assert!(!headers.contains_key("User-Agent"));
        assert!(!headers.contains_key("X-Dynamic"));
    }

    #[test]
    fn direct_http_get_reads_chunked_response() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local test server");
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut req_buf = [0u8; 1024];
            let _ = sock.read(&mut req_buf);
            let resp = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Type: application/json\r\n\r\n10\r\n{\"object\":\"list\"\r\n10\r\n,\"data\":[{\"id\":1\r\n3\r\n}]}\r\n0\r\n\r\n";
            sock.write_all(resp.as_bytes()).unwrap();
        });

        let headers = build_probe_headers(Some("sk-local"), &BTreeMap::new(), 1);
        let url = format!("http://{addr}/v1/models");
        let (status, body) = direct_http_get_plain(&url, &headers, Duration::from_secs(2)).unwrap();
        handle.join().unwrap();
        assert_eq!(status, 200);
        assert_eq!(
            String::from_utf8(body).unwrap(),
            r#"{"object":"list","data":[{"id":1}]}"#
        );
    }
}
