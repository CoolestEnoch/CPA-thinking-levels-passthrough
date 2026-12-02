pub mod abi;
pub mod config;
pub mod cpa_config;
pub mod transform;
pub mod upstream;

use crate::abi::{
    clear_host, free_owned_buffer, host_log, store_host, write_buffer, CliproxyBuffer,
    CliproxyHostApi, CliproxyPluginApi, ABI_VERSION,
};
use crate::config::PluginConfig;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::ffi::{c_void, CStr};
use std::os::raw::c_char;
use std::ptr;
use std::sync::RwLock;

const PLUGIN_NAME: &str = "thinking-levels-passthrough";
const PLUGIN_VERSION: &str = env!("CARGO_PKG_VERSION");
const SCHEMA_VERSION: u32 = 1;

static CONFIG: RwLock<Option<PluginConfig>> = RwLock::new(None);

#[derive(Deserialize, Default)]
struct LifecycleRequest {
    #[serde(default)]
    config_yaml: Option<String>,
}

#[derive(Deserialize)]
struct ResponseInterceptRequest {
    #[serde(rename = "Kind", default)]
    kind: String,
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

fn handle_register_or_reconfigure(request: &[u8]) -> String {
    let parsed_cfg = if request.is_empty() {
        PluginConfig::default()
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
            Ok(cfg) => cfg,
            Err(e) => return error_envelope("invalid_config", &e),
        }
    };

    if let Ok(mut guard) = CONFIG.write() {
        *guard = Some(parsed_cfg);
    }
    upstream::invalidate_cache();

    let registration = json!({
        "ok": true,
        "result": {
            "schema_version": SCHEMA_VERSION,
            "metadata": {
                "Name": PLUGIN_NAME,
                "Version": PLUGIN_VERSION,
                "Author": "hytorc-agent",
                "GitHubRepository": "https://github.com/router-for-me/CLIProxyAPI",
                "ConfigFields": [
                    {
                        "Name": "cache_ttl_seconds",
                        "Type": "integer",
                        "Default": 30,
                        "Description": "Cache TTL in seconds for upstream model thinking capabilities (0 disables caching)."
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
            "capabilities": {
                "response_interceptor": true
            }
        }
    });

    registration.to_string()
}

fn handle_response_intercept_after(request: &[u8]) -> String {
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

    let catalog = match upstream::fetch_catalog(&cfg, req.host_callback_id.as_deref()) {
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
