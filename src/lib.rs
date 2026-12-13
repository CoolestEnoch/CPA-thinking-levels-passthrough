pub mod abi;
pub mod config;
pub mod cpa_config;
pub mod transform;
pub mod upstream;

use crate::abi::{
    clear_host, free_owned_buffer, host_log, store_host, write_buffer, CliproxyBuffer,
    CliproxyHostApi, CliproxyPluginApi, ABI_VERSION, PROBE_DEPTH_HEADER,
};
use crate::config::{PluginConfig, DEFAULT_CACHE_TTL_SECONDS, DEFAULT_UPSTREAM_TIMEOUT_MS};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::ffi::{c_void, CStr};
use std::os::raw::c_char;
use std::ptr;
use std::sync::RwLock;

const PLUGIN_NAME: &str = "thinking-levels-passthrough";
const PLUGIN_VERSION: &str = env!("CARGO_PKG_VERSION");
const MAX_SCHEMA_VERSION: u32 = 13;
const SCHEMA_VERSION_OMIT_RESPONSE_REQUEST_BODIES: u32 = 13;
const MAX_PROBE_DEPTH: u8 = 4;

static CONFIG: RwLock<Option<PluginConfig>> = RwLock::new(None);

#[derive(Deserialize, Default)]
struct LifecycleRequest {
    #[serde(default)]
    config_yaml: Option<String>,
    #[serde(default)]
    schema_version: u32,
}

#[derive(Deserialize)]
struct ResponseInterceptRequest {
    #[serde(rename = "Kind", default)]
    kind: String,
    #[serde(rename = "RequestHeaders", default)]
    request_headers: BTreeMap<String, Vec<String>>,
    #[serde(rename = "Body", default)]
    body: Option<String>,
    #[serde(default)]
    host_callback_id: Option<String>,
}

#[derive(Serialize)]
struct ResponseInterceptResult {
    #[serde(rename = "Body", skip_serializing_if = "Option::is_none")]
    body: Option<String>,
}

#[no_mangle]
pub extern "C" fn cliproxy_plugin_init(
    host: *const CliproxyHostApi,
    plugin: *mut CliproxyPluginApi,
) -> i32 {
    if plugin.is_null() {
        return 1;
    }
    store_host(host);
    unsafe {
        (*plugin).abi_version = ABI_VERSION;
        (*plugin).call = Some(plugin_call);
        (*plugin).free_buffer = Some(plugin_free);
        (*plugin).shutdown = Some(plugin_shutdown);
    }
    0
}

unsafe extern "C" fn plugin_call(
    method: *const c_char,
    request: *const u8,
    request_len: usize,
    response: *mut CliproxyBuffer,
) -> i32 {
    if !response.is_null() {
        (*response).ptr = ptr::null_mut();
        (*response).len = 0;
    }
    if method.is_null() {
        let err = error_envelope("invalid_method", "method is required");
        write_buffer(response, err.as_bytes());
        return 1;
    }
    let method = match CStr::from_ptr(method).to_str() {
        Ok(m) => m,
        Err(_) => {
            let err = error_envelope("invalid_method", "method is not valid UTF-8");
            write_buffer(response, err.as_bytes());
            return 1;
        }
    };
    let req_slice = if request.is_null() || request_len == 0 {
        &[]
    } else {
        std::slice::from_raw_parts(request, request_len)
    };

    let out = dispatch_method(method, req_slice);
    write_buffer(response, out.as_bytes());
    0
}

unsafe extern "C" fn plugin_free(ptr: *mut c_void, len: usize) {
    free_owned_buffer(ptr, len);
}

unsafe extern "C" fn plugin_shutdown() {
    upstream::invalidate_cache();
    if let Ok(mut guard) = CONFIG.write() {
        *guard = None;
    }
    clear_host();
}

pub fn dispatch_method(method: &str, request: &[u8]) -> String {
    match method {
        "plugin.register" | "plugin.reconfigure" => handle_register_or_reconfigure(request),
        "plugin.quiesce" | "plugin.shutdown" => {
            upstream::invalidate_cache();
            r#"{"ok":true,"result":{}}"#.to_string()
        }
        "response.intercept_after" => handle_response_intercept_after(request),
        _ => error_envelope("unknown_method", &format!("unknown method: {method}")),
    }
}

fn negotiate_schema_version(host_schema_version: u32) -> u32 {
    if host_schema_version == 0 {
        1
    } else {
        host_schema_version.min(MAX_SCHEMA_VERSION)
    }
}

fn handle_register_or_reconfigure(request: &[u8]) -> String {
    let (parsed_cfg, host_schema_version) = if request.is_empty() {
        (PluginConfig::default(), 0)
    } else {
        let lifecycle: LifecycleRequest = match serde_json::from_slice(request) {
            Ok(v) => v,
            Err(e) => {
                return error_envelope(
                    "invalid_config",
                    &format!("failed to decode lifecycle request: {e}"),
                );
            }
        };
        let yaml_bytes = match lifecycle.config_yaml {
            Some(ref b64) if !b64.is_empty() => match BASE64.decode(b64.as_bytes()) {
                Ok(bytes) => bytes,
                Err(e) => {
                    return error_envelope(
                        "invalid_config",
                        &format!("failed to base64-decode config_yaml: {e}"),
                    );
                }
            },
            _ => Vec::new(),
        };
        match PluginConfig::from_yaml_bytes(&yaml_bytes) {
            Ok(cfg) => (cfg, lifecycle.schema_version),
            Err(e) => return error_envelope("invalid_config", &e),
        }
    };

    if let Ok(mut guard) = CONFIG.write() {
        *guard = Some(parsed_cfg);
    }
    upstream::invalidate_cache();

    let negotiated_schema = negotiate_schema_version(host_schema_version);
    let mut capabilities = serde_json::Map::new();
    capabilities.insert("response_interceptor".to_string(), json!(true));
    if negotiated_schema >= SCHEMA_VERSION_OMIT_RESPONSE_REQUEST_BODIES {
        capabilities.insert(
            "response_interceptor_omit_request_bodies".to_string(),
            json!(true),
        );
    }

    let registration = json!({
        "ok": true,
        "result": {
            "schema_version": negotiated_schema,
            "metadata": {
                "Name": PLUGIN_NAME,
                "Version": PLUGIN_VERSION,
                "Author": "hytorc-agent",
                "GitHubRepository": "https://github.com/router-for-me/CLIProxyAPI",
                "ConfigFields": [
                    {
                        "Name": "cache_ttl_seconds",
                        "Type": "integer",
                        "Default": DEFAULT_CACHE_TTL_SECONDS,
                        "Description": "Cache TTL in seconds for upstream model thinking capabilities (0 disables caching; stale cache is served while refreshing in background)."
                    },
                    {
                        "Name": "upstream_timeout_ms",
                        "Type": "integer",
                        "Default": DEFAULT_UPSTREAM_TIMEOUT_MS,
                        "Description": "Per-upstream timeout in milliseconds when probing /v1/models (500-60000)."
                    },
                    {
                        "Name": "toggle_levels",
                        "Type": "array",
                        "Default": [],
                        "Description": "Optional effort levels to expose for binary toggle-only models (for example [\"none\", \"high\"]); empty keeps levels empty."
                    },
                    {
                        "Name": "passthrough_meta",
                        "Type": "boolean",
                        "Default": true,
                        "Description": "Preserves upstream meta object on standard /v1/models model entries."
                    },
                    {
                        "Name": "config_path",
                        "Type": "string",
                        "Default": "",
                        "Description": "Optional override path to CPA config.yaml; leave empty to auto-detect from CPA process arguments or working directory."
                    }
                ]
            },
            "capabilities": capabilities
        }
    });

    registration.to_string()
}

/// 利用 CPA ABI 保证 `Kind` 位于 `ResponseInterceptRequest` 首个 JSON 字段的特性，
/// 在反序列化大响应体之前以零分配方式快速识别并放行非 `model_list` 响应。
fn fast_peek_kind(raw: &[u8]) -> Option<&str> {
    let mut idx = 0;
    let skip_ws = |i: &mut usize| {
        while *i < raw.len() && matches!(raw[*i], b' ' | b'\t' | b'\r' | b'\n') {
            *i += 1;
        }
    };
    skip_ws(&mut idx);
    if raw.get(idx) != Some(&b'{') {
        return None;
    }
    idx += 1;
    skip_ws(&mut idx);
    const KEY: &[u8] = b"\"Kind\"";
    if !raw.get(idx..)?.starts_with(KEY) {
        return None;
    }
    idx += KEY.len();
    skip_ws(&mut idx);
    if raw.get(idx) != Some(&b':') {
        return None;
    }
    idx += 1;
    skip_ws(&mut idx);
    if raw.get(idx) != Some(&b'"') {
        return None;
    }
    idx += 1;
    let start = idx;
    while idx < raw.len() {
        let b = raw[idx];
        if b == b'\\' {
            return None;
        }
        if b == b'"' {
            return std::str::from_utf8(&raw[start..idx]).ok();
        }
        idx += 1;
    }
    None
}

fn extract_probe_depth(headers: &BTreeMap<String, Vec<String>>) -> u8 {
    for (k, vals) in headers {
        if k.eq_ignore_ascii_case(PROBE_DEPTH_HEADER) {
            if let Some(v) = vals.first().and_then(|s| s.trim().parse::<u8>().ok()) {
                return v;
            }
        }
    }
    0
}

fn handle_response_intercept_after(request: &[u8]) -> String {
    if let Some(kind) = fast_peek_kind(request) {
        if !kind.is_empty() && kind != "model_list" {
            return r#"{"ok":true,"result":{}}"#.to_string();
        }
    }

    let req: ResponseInterceptRequest = match serde_json::from_slice(request) {
        Ok(v) => v,
        Err(e) => {
            host_log(
                "warn",
                &format!("failed to decode response.intercept_after request: {e}"),
            );
            return r#"{"ok":true,"result":{}}"#.to_string();
        }
    };

    // 只拦截模型列表响应，非 model_list 直接放行，避免影响正常推理性能。
    if !req.kind.is_empty() && req.kind != "model_list" {
        return r#"{"ok":true,"result":{}}"#.to_string();
    }

    let inbound_depth = extract_probe_depth(&req.request_headers);
    if inbound_depth >= MAX_PROBE_DEPTH {
        host_log(
            "warn",
            &format!(
                "skipping upstream probe because {}={} reached limit {}",
                PROBE_DEPTH_HEADER, inbound_depth, MAX_PROBE_DEPTH
            ),
        );
        return r#"{"ok":true,"result":{}}"#.to_string();
    }

    let Some(body_b64) = req.body.as_deref().filter(|s| !s.is_empty()) else {
        return r#"{"ok":true,"result":{}}"#.to_string();
    };

    let body_bytes = match BASE64.decode(body_b64.as_bytes()) {
        Ok(b) => b,
        Err(e) => {
            host_log("warn", &format!("failed to base64-decode model list body: {e}"));
            return r#"{"ok":true,"result":{}}"#.to_string();
        }
    };

    let cfg = match CONFIG.read() {
        Ok(guard) => guard.clone().unwrap_or_default(),
        Err(_) => PluginConfig::default(),
    };

    let catalog = match upstream::fetch_catalog(
        &cfg,
        req.host_callback_id.as_deref(),
        inbound_depth.saturating_add(1),
    ) {
        Ok(cat) => cat,
        Err(e) => {
            host_log("warn", &format!("upstream thinking catalog fetch failed: {e}"));
            return r#"{"ok":true,"result":{}}"#.to_string();
        }
    };

    match transform::rewrite_model_list_body(&body_bytes, &catalog, &cfg) {
        Ok(Some(rewritten)) => {
            let result = ResponseInterceptResult {
                body: Some(BASE64.encode(rewritten)),
            };
            json!({ "ok": true, "result": result }).to_string()
        }
        Ok(None) => r#"{"ok":true,"result":{}}"#.to_string(),
        Err(e) => {
            host_log("warn", &format!("failed to rewrite model list body: {e}"));
            r#"{"ok":true,"result":{}}"#.to_string()
        }
    }
}

fn error_envelope(code: &str, message: &str) -> String {
    json!({
        "ok": false,
        "error": {
            "code": code,
            "message": message
        }
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_peeks_kind_without_full_parse() {
        assert_eq!(
            fast_peek_kind(br#"{"Kind":"execution","Body":"HUGE_BASE64"}"#),
            Some("execution")
        );
        assert_eq!(
            fast_peek_kind(br#" { "Kind" : "model_list" , "Body" : "abc" } "#),
            Some("model_list")
        );
        assert_eq!(fast_peek_kind(br#"{"Body":"abc","Kind":"execution"}"#), None);
    }

    #[test]
    fn negotiates_schema_version_safely_across_hosts() {
        assert_eq!(negotiate_schema_version(0), 1);
        assert_eq!(negotiate_schema_version(11), 11);
        assert_eq!(negotiate_schema_version(13), 13);
        assert_eq!(negotiate_schema_version(99), MAX_SCHEMA_VERSION);
    }
}
