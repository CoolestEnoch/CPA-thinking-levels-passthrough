use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::{c_void, CString};
use std::os::raw::c_char;
use std::ptr;
use std::sync::atomic::{AtomicPtr, Ordering};

pub const ABI_VERSION: u32 = 1;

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
    method: &'a str,
    url: &'a str,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    headers: BTreeMap<String, Vec<String>>,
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

pub fn host_http_get(
    url: &str,
    api_key: Option<&str>,
    extra_headers: &BTreeMap<String, String>,
    host_callback_id: Option<&str>,
) -> Result<(u16, Vec<u8>), String> {
    let mut headers = BTreeMap::new();
    headers.insert("Accept".to_string(), vec!["application/json".to_string()]);
    for (k, v) in extra_headers {
        let key = k.trim();
        let val = v.trim();
        if !key.is_empty() && !val.is_empty() {
            headers.insert(key.to_string(), vec![val.to_string()]);
        }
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

    let req = HostHttpRequest {
        host_callback_id: host_callback_id.filter(|s| !s.is_empty()),
        method: "GET",
        url,
        headers,
    };
    let req_bytes =
        serde_json::to_vec(&req).map_err(|e| format!("failed to serialize host.http.do request: {e}"))?;
    let resp_bytes = call_host_raw("host.http.do", &req_bytes)?;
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
