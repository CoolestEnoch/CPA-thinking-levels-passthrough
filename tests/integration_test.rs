use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::ffi::{c_void, CStr, CString};
use std::fs;
use std::os::raw::c_char;
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};
use thinking_levels_passthrough::abi::{
    free_owned_buffer, write_buffer, CliproxyBuffer, CliproxyHostApi, CliproxyPluginApi,
    ABI_VERSION,
};
use thinking_levels_passthrough::cliproxy_plugin_init;
use thinking_levels_passthrough::upstream::invalidate_cache;

static TEST_LOCK: Mutex<()> = Mutex::new(());
static UPSTREAM_HTTP_CALLS: AtomicUsize = AtomicUsize::new(0);
static UPSTREAM_CANCEL_CALLS: AtomicUsize = AtomicUsize::new(0);
static LAST_AUTH_HEADER: Mutex<Option<String>> = Mutex::new(None);
static LAST_URL: Mutex<Option<String>> = Mutex::new(None);
static NEXT_OP_ID: AtomicU64 = AtomicU64::new(1);
static STALL_URL_SUBSTR: Mutex<Option<String>> = Mutex::new(None);
static SLOW_RESPONSE_DELAY_MS: AtomicU64 = AtomicU64::new(0);
static INFLIGHT_OPS: OnceLock<Mutex<HashMap<String, Arc<(Mutex<bool>, Condvar)>>>> = OnceLock::new();
static ACTIVE_STALL_GUARD: AtomicBool = AtomicBool::new(false);

fn inflight_ops() -> &'static Mutex<HashMap<String, Arc<(Mutex<bool>, Condvar)>>> {
    INFLIGHT_OPS.get_or_init(|| Mutex::new(HashMap::new()))
}

const SAMPLE_VLLM_MODELS: &str = r#"{
  "object": "list",
  "data": [
    {
      "id": "Qwen3-Embedding-0.6B",
      "object": "model",
      "owned_by": "llama-swap",
      "meta": {
        "llamaswap": {
          "reasoning_control": "none",
          "supported_reasoning_efforts": [],
          "type": "model"
        }
      }
    },
    {
      "id": "Qwen3.5-27B",
      "object": "model",
      "owned_by": "llama-swap",
      "meta": {
        "llamaswap": {
          "reasoning_control": "toggle",
          "supported_reasoning_efforts": [],
          "thinking_enabled_by_default": true,
          "thinking_toggle_parameter": "chat_template_kwargs.enable_thinking",
          "type": "model"
        }
      }
    },
    {
      "id": "gemma-4-12B-it",
      "object": "model",
      "owned_by": "llama-swap",
      "meta": {
        "llamaswap": {
          "reasoning_control": "toggle",
          "supported_reasoning_efforts": [],
          "thinking_enabled_by_default": false,
          "thinking_toggle_parameter": "chat_template_kwargs.enable_thinking",
          "type": "model"
        }
      }
    },
    {
      "id": "Qwen3.8-27B",
      "object": "model",
      "owned_by": "llama-swap",
      "meta": {
        "llamaswap": {
          "default_reasoning_effort": "xhigh",
          "reasoning_control": "levels",
          "supported_reasoning_efforts": ["low", "medium", "xhigh"],
          "thinking_enabled_by_default": true,
          "thinking_toggle_parameter": "chat_template_kwargs.enable_thinking",
          "type": "model"
        }
      }
    },
    {
      "id": "Qwen3.8-Flash-Next-Uncensored-ik-llama-GGUF",
      "object": "model",
      "owned_by": "llama-swap",
      "meta": {
        "llamaswap": {
          "reasoning_control": "unknown",
          "supported_reasoning_efforts": null,
          "type": "model"
        }
      }
    },
    {
      "id": "vllm-small-4k",
      "object": "model",
      "owned_by": "vllm",
      "root": "/models/vllm-small",
      "parent": null,
      "max_model_len": 4096,
      "permission": [{"id": "modelperm-1", "allow_sampling": true}]
    }
  ]
}"#;

unsafe extern "C" fn test_host_call(
    _ctx: *mut c_void,
    method: *const c_char,
    req: *const u8,
    req_len: usize,
    resp: *mut CliproxyBuffer,
) -> i32 {
    let method_str = CStr::from_ptr(method).to_str().unwrap_or("");
    let req_bytes = if req.is_null() || req_len == 0 {
        &[]
    } else {
        std::slice::from_raw_parts(req, req_len)
    };
    match method_str {
        "host.http.operation_open" => {
            let op_id = format!("op-{}", NEXT_OP_ID.fetch_add(1, Ordering::SeqCst));
            inflight_ops()
                .lock()
                .unwrap()
                .insert(op_id.clone(), Arc::new((Mutex::new(false), Condvar::new())));
            let envelope = json!({
                "ok": true,
                "result": {
                    "operation_id": op_id
                }
            })
            .to_string();
            write_buffer(resp, envelope.as_bytes());
            0
        }
        "host.http.cancel" => {
            UPSTREAM_CANCEL_CALLS.fetch_add(1, Ordering::SeqCst);
            if let Ok(req_val) = serde_json::from_slice::<Value>(req_bytes) {
                if let Some(op_id) = req_val.get("operation_id").and_then(Value::as_str) {
                    let maybe_sig = { inflight_ops().lock().unwrap().get(op_id).cloned() };
                    if let Some(sig) = maybe_sig {
                        let (lock, cvar) = &*sig;
                        *lock.lock().unwrap() = true;
                        cvar.notify_all();
                    }
                }
            }
            write_buffer(resp, br#"{"ok":true,"result":{}}"#);
            0
        }
        "host.http.do" => {
            UPSTREAM_HTTP_CALLS.fetch_add(1, Ordering::SeqCst);
            let mut req_url = String::new();
            let mut op_id = None;
            if let Ok(req_val) = serde_json::from_slice::<Value>(req_bytes) {
                if let Some(url) = req_val.get("url").and_then(Value::as_str) {
                    req_url = url.to_string();
                    *LAST_URL.lock().unwrap() = Some(url.to_string());
                }
                if let Some(id) = req_val.get("operation_id").and_then(Value::as_str) {
                    op_id = Some(id.to_string());
                }
                if let Some(auth) = req_val
                    .get("headers")
                    .and_then(|h| h.get("Authorization"))
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(Value::as_str)
                {
                    *LAST_AUTH_HEADER.lock().unwrap() = Some(auth.to_string());
                }
            }

            let stall_target = STALL_URL_SUBSTR.lock().unwrap().clone();
            if let Some(substr) = stall_target {
                if req_url.contains(&substr) {
                    ACTIVE_STALL_GUARD.store(true, Ordering::SeqCst);
                    let cancelled = if let Some(ref oid) = op_id {
                        let maybe_sig = { inflight_ops().lock().unwrap().get(oid).cloned() };
                        if let Some(sig) = maybe_sig {
                            let (lock, cvar) = &*sig;
                            let guard = lock.lock().unwrap();
                            let (guard, _) = cvar
                                .wait_timeout_while(guard, Duration::from_secs(5), |c| !*c)
                                .unwrap();
                            *guard
                        } else {
                            false
                        }
                    } else {
                        std::thread::sleep(Duration::from_secs(5));
                        false
                    };
                    ACTIVE_STALL_GUARD.store(false, Ordering::SeqCst);
                    if let Some(oid) = op_id {
                        inflight_ops().lock().unwrap().remove(&oid);
                    }
                    let envelope = if cancelled {
                        json!({
                            "ok": false,
                            "error": { "code": "canceled", "message": "context canceled" }
                        })
                    } else {
                        json!({
                            "ok": false,
                            "error": { "code": "timeout", "message": "stalled without cancel" }
                        })
                    }
                    .to_string();
                    write_buffer(resp, envelope.as_bytes());
                    return 0;
                }
            }

            let delay_ms = SLOW_RESPONSE_DELAY_MS.load(Ordering::SeqCst);
            if delay_ms > 0 {
                std::thread::sleep(Duration::from_millis(delay_ms));
            }
            if let Some(oid) = op_id {
                inflight_ops().lock().unwrap().remove(&oid);
            }

            let envelope = json!({
                "ok": true,
                "result": {
                    "StatusCode": 200,
                    "Headers": { "content-type": ["application/json"] },
                    "Body": BASE64.encode(SAMPLE_VLLM_MODELS.as_bytes())
                }
            })
            .to_string();
            write_buffer(resp, envelope.as_bytes());
            0
        }
        "host.log" => {
            write_buffer(resp, br#"{"ok":true,"result":{}}"#);
            0
        }
        _ => {
            write_buffer(
                resp,
                br#"{"ok":false,"error":{"code":"unknown_method","message":"unsupported"}}"#,
            );
            1
        }
    }
}

unsafe extern "C" fn test_host_free(ptr: *mut c_void, len: usize) {
    free_owned_buffer(ptr, len);
}

fn invoke_plugin(plugin: &CliproxyPluginApi, method: &str, payload: &[u8]) -> Value {
    let method_cstr = CString::new(method).expect("valid CString");
    let mut out = CliproxyBuffer {
        ptr: ptr::null_mut(),
        len: 0,
    };
    let call = plugin.call.expect("plugin.call must be set");
    let free = plugin.free_buffer.expect("plugin.free_buffer must be set");
    let rc = unsafe { call(method_cstr.as_ptr(), payload.as_ptr(), payload.len(), &mut out) };
    assert_eq!(rc, 0, "plugin_call({method}) failed");
    let bytes = unsafe {
        let slice = std::slice::from_raw_parts(out.ptr, out.len);
        let copied = slice.to_vec();
        free(out.ptr as *mut c_void, out.len);
        copied
    };
    serde_json::from_slice(&bytes).expect("plugin returned valid JSON")
}

fn init_with_yaml(yaml: &str) -> CliproxyPluginApi {
    let host = Box::new(CliproxyHostApi {
        abi_version: ABI_VERSION,
        host_ctx: ptr::null_mut(),
        call: Some(test_host_call),
        free_buffer: Some(test_host_free),
    });
    let host_ptr = Box::into_raw(host);

    let mut plugin = CliproxyPluginApi {
        abi_version: 0,
        call: None,
        free_buffer: None,
        shutdown: None,
    };
    let rc = cliproxy_plugin_init(host_ptr, &mut plugin);
    assert_eq!(rc, 0);
    assert_eq!(plugin.abi_version, ABI_VERSION);

    let req = json!({
        "config_yaml": BASE64.encode(yaml.as_bytes()),
        "schema_version": 11
    })
    .to_string();
    let reg = invoke_plugin(&plugin, "plugin.register", req.as_bytes());
    assert_eq!(reg["ok"], true);
    assert_eq!(reg["result"]["capabilities"]["response_interceptor"], true);

    plugin
}

fn intercept_model_list(plugin: &CliproxyPluginApi, cpa_body: &Value) -> Value {
    let req = json!({
        "Kind": "model_list",
        "RequestID": "req-1",
        "SourceFormat": "openai",
        "Body": BASE64.encode(cpa_body.to_string().as_bytes()),
        "StatusCode": 200,
        "host_callback_id": "cb-1"
    })
    .to_string();
    let resp = invoke_plugin(plugin, "response.intercept_after", req.as_bytes());
    assert_eq!(resp["ok"], true);
    let body_b64 = resp["result"]["Body"]
        .as_str()
        .expect("rewritten body expected");
    let decoded = BASE64.decode(body_b64.as_bytes()).expect("valid base64");
    serde_json::from_slice(&decoded).expect("valid rewritten JSON")
}

#[test]
fn auto_discovers_upstreams_from_cpa_config_and_rewrites_all_formats() {
    let _guard = TEST_LOCK.lock().unwrap();
    invalidate_cache();
    UPSTREAM_HTTP_CALLS.store(0, Ordering::SeqCst);
    UPSTREAM_CANCEL_CALLS.store(0, Ordering::SeqCst);
    SLOW_RESPONSE_DELAY_MS.store(0, Ordering::SeqCst);
    *STALL_URL_SUBSTR.lock().unwrap() = None;
    *LAST_AUTH_HEADER.lock().unwrap() = None;
    *LAST_URL.lock().unwrap() = None;

    let test_cfg_path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("cpa_config.yaml");
    let cpa_config_yaml = r#"
openai-compatibility:
  - name: "A6000 vllm"
    base-url: "http://10.21.22.120:13423/v1"
    api-key-entries:
      - api-key: "upstream-secret-token"
    models:
      - name: "Qwen3.8-27B"
        alias: "qwen38-alias"
claude-api-key:
  - api-key: "sk-ant-test"
    models:
      - name: "claude-custom"
        thinking:
          levels: ["max", "xhigh", "high"]
"#;
    fs::write(&test_cfg_path, cpa_config_yaml).expect("write test cpa config.yaml");

    // 插件自身不配置任何 upstream_url 或 api_key，只读取 CPA 的 config.yaml
    let plugin_yaml = format!(
        "enabled: true\nconfig_path: \"{}\"\ncache_ttl_seconds: 60\n",
        test_cfg_path.display()
    );
    let plugin = init_with_yaml(&plugin_yaml);

    // 1. Codex 格式 (/v1/models?client_version=cpa)
    let codex_input = json!({
        "models": [
            {
                "slug": "Qwen3-Embedding-0.6B",
                "default_reasoning_level": "medium",
                "supported_reasoning_levels": [
                    {"effort": "low", "description": "Fast"},
                    {"effort": "medium", "description": "Balanced"},
                    {"effort": "high", "description": "Deep"}
                ]
            },
            {
                "slug": "Qwen3.8-27B",
                "default_reasoning_level": "medium",
                "supported_reasoning_levels": [
                    {"effort": "low", "description": "Fast"},
                    {"effort": "medium", "description": "Balanced"},
                    {"effort": "high", "description": "Deep"}
                ]
            },
            {
                "slug": "qwen38-alias",
                "default_reasoning_level": "medium",
                "supported_reasoning_levels": [
                    {"effort": "low", "description": "Fast"},
                    {"effort": "medium", "description": "Balanced"},
                    {"effort": "high", "description": "Deep"}
                ]
            },
            {
                "slug": "Qwen3.5-27B",
                "default_reasoning_level": "medium",
                "supported_reasoning_levels": [
                    {"effort": "low", "description": "Fast"},
                    {"effort": "medium", "description": "Balanced"},
                    {"effort": "high", "description": "Deep"}
                ]
            },
            {
                "slug": "claude-custom",
                "default_reasoning_level": "medium",
                "supported_reasoning_levels": []
            },
            {
                "slug": "vllm-small-4k",
                "context_window": 272000,
                "max_context_window": 272000,
                "default_reasoning_level": "medium",
                "supported_reasoning_levels": [
                    {"effort": "low", "description": "Fast"}
                ]
            }
        ]
    });

    let codex_out = intercept_model_list(&plugin, &codex_input);
    let models = codex_out["models"].as_array().unwrap();

    // 验证确实自动用 CPA config.yaml 里的 base-url 和 api-key 请求了上游
    assert_eq!(
        LAST_URL.lock().unwrap().as_deref(),
        Some("http://10.21.22.120:13423/v1/models")
    );
    assert_eq!(
        LAST_AUTH_HEADER.lock().unwrap().as_deref(),
        Some("Bearer upstream-secret-token")
    );

    assert_eq!(models[0]["supported_reasoning_levels"], json!([]));
    assert!(models[0].get("default_reasoning_level").is_none());

    let qwen38_efforts: Vec<&str> = models[1]["supported_reasoning_levels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["effort"].as_str().unwrap())
        .collect();
    assert_eq!(qwen38_efforts, vec!["low", "medium", "xhigh"]);
    assert_eq!(models[1]["default_reasoning_level"], "xhigh");

    // 别名模型同样继承真实上游思考等级
    let alias_efforts: Vec<&str> = models[2]["supported_reasoning_levels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["effort"].as_str().unwrap())
        .collect();
    assert_eq!(alias_efforts, vec!["low", "medium", "xhigh"]);
    assert_eq!(models[2]["default_reasoning_level"], "xhigh");

    // toggle 模型默认返回空等级数组
    assert_eq!(models[3]["supported_reasoning_levels"], json!([]));
    assert!(models[3].get("default_reasoning_level").is_none());

    // config.yaml 中显式声明 thinking.levels 的模型同样生效
    let claude_efforts: Vec<&str> = models[4]["supported_reasoning_levels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["effort"].as_str().unwrap())
        .collect();
    assert_eq!(claude_efforts, vec!["max", "xhigh", "high"]);

    // 纯 vLLM 模型（仅返回 max_model_len=4096，无 thinking 元数据）应覆盖 Codex 的 272000 窗口
    assert_eq!(models[5]["context_window"], 4096);
    assert_eq!(models[5]["max_context_window"], 4096);
    assert_eq!(models[5]["max_model_len"], 4096);
    assert_eq!(models[5]["default_reasoning_level"], "medium");

    // 2. 标准 OpenAI 格式 (/v1/models) 命中缓存
    let openai_input = json!({
        "object": "list",
        "data": [
            {"id": "Qwen3.8-27B", "object": "model", "owned_by": "A6000 vllm"},
            {"id": "claude-custom", "object": "model", "owned_by": "anthropic"},
            {"id": "vllm-small-4k", "object": "model", "owned_by": "vllm"}
        ]
    });
    let openai_out = intercept_model_list(&plugin, &openai_input);
    let data = openai_out["data"].as_array().unwrap();
    assert_eq!(data[0]["thinking"]["levels"], json!(["low", "medium", "xhigh"]));
    assert_eq!(data[0]["thinking"]["default_level"], "xhigh");
    assert_eq!(data[1]["thinking"]["levels"], json!(["max", "xhigh", "high"]));
    assert_eq!(data[2]["max_model_len"], 4096);
    assert_eq!(data[2]["root"], "/models/vllm-small");
    assert!(data[2].get("permission").is_some());
    assert!(data[2].get("thinking").is_none());

    // 3. Grok shell 格式
    let grok_input = json!({
        "object": "list",
        "data": [
            {"id": "Qwen3.8-27B", "api_backend": "responses", "reasoning_efforts": [{"value": "low"}, {"value": "medium"}, {"value": "high"}]},
            {"id": "Qwen3-Embedding-0.6B", "api_backend": "responses", "reasoning_efforts": [{"value": "low"}, {"value": "medium"}, {"value": "high"}]},
            {"id": "vllm-small-4k", "api_backend": "responses", "reasoning_efforts": [{"value": "low"}]}
        ]
    });
    let grok_out = intercept_model_list(&plugin, &grok_input);
    let grok_data = grok_out["data"].as_array().unwrap();
    assert_eq!(
        grok_data[0]["reasoning_efforts"],
        json!([{"value": "low"}, {"value": "medium"}, {"value": "xhigh"}])
    );
    assert_eq!(grok_data[1]["reasoning_efforts"], json!([]));
    assert_eq!(grok_data[2]["context_window"], 4096);
    assert_eq!(grok_data[2]["context_length"], 4096);
    assert_eq!(grok_data[2]["max_model_len"], 4096);

    // 缓存命中：上游总共只拉取了 1 次
    assert_eq!(UPSTREAM_HTTP_CALLS.load(Ordering::SeqCst), 1);

    // 4. 非 model_list 响应直接放行
    let exec_req = json!({
        "Kind": "execution",
        "Body": BASE64.encode(br#"{"choices":[]}"#)
    })
    .to_string();
    let exec_resp = invoke_plugin(&plugin, "response.intercept_after", exec_req.as_bytes());
    assert_eq!(exec_resp["ok"], true);
    assert!(exec_resp["result"].get("Body").is_none());
}

#[test]
fn schema_v13_negotiation_and_cpa1_to_cpa2_cascade_via_codex_and_direct_proxy() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let _guard = TEST_LOCK.lock().unwrap();
    invalidate_cache();
    UPSTREAM_HTTP_CALLS.store(0, Ordering::SeqCst);
    UPSTREAM_CANCEL_CALLS.store(0, Ordering::SeqCst);
    SLOW_RESPONSE_DELAY_MS.store(0, Ordering::SeqCst);
    *STALL_URL_SUBSTR.lock().unwrap() = None;

    // 1. 验证 schema_version 13 协商及 response_interceptor_omit_request_bodies 声明
    let host = Box::new(CliproxyHostApi {
        abi_version: ABI_VERSION,
        host_ctx: ptr::null_mut(),
        call: Some(test_host_call),
        free_buffer: Some(test_host_free),
    });
    let host_ptr = Box::into_raw(host);
    let mut plugin = CliproxyPluginApi {
        abi_version: 0,
        call: None,
        free_buffer: None,
        shutdown: None,
    };
    assert_eq!(cliproxy_plugin_init(host_ptr, &mut plugin), 0);

    // 模拟真实 CPA1 返回的 /v1/models（含显式 thinking 覆盖、toggle 无 meta、max_model_len）
    let cpa1_response_json = json!({
        "object": "list",
        "data": [
            {
                "id": "Qwen4-35B-A3B-A6000",
                "object": "model",
                "owned_by": "A6000 vllm",
                "max_model_len": 1048576,
                "meta": {
                    "llamaswap": {
                        "default_reasoning_effort": "high",
                        "max_model_len": 1048576,
                        "reasoning_control": "levels",
                        "supported_reasoning_efforts": ["off", "low", "high", "xhigh"],
                        "thinking_enabled_by_default": true,
                        "thinking_toggle_parameter": "chat_template_kwargs.enable_thinking"
                    }
                },
                "thinking": {
                    "control": "levels",
                    "default_level": "high",
                    "levels": ["high", "none", "low", "xhigh"]
                }
            },
            {
                "id": "gemma-4-12B-it",
                "object": "model",
                "owned_by": "A6000 vllm",
                "max_model_len": 262144,
                "thinking": {
                    "control": "toggle",
                    "enabled_by_default": false,
                    "levels": [],
                    "toggle_parameter": "chat_template_kwargs.enable_thinking"
                }
            },
            {
                "id": "Qwen3.8-27B",
                "object": "model",
                "owned_by": "A6000 vllm",
                "max_model_len": 262144,
                "thinking": {
                    "control": "levels",
                    "default_level": "xhigh",
                    "enabled_by_default": true,
                    "levels": ["low", "medium", "xhigh"],
                    "toggle_parameter": "chat_template_kwargs.enable_thinking"
                }
            },
            {
                "id": "deepseek-flash",
                "object": "model",
                "owned_by": "deepseek-upstream",
                "context_window": 1048576,
                "max_output_tokens": 393216,
                "effort": {
                    "default_level": "high",
                    "supported_levels": ["low", "high", "max"]
                }
            }
        ]
    })
    .to_string();

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock CPA1");
    let cpa1_addr = listener.local_addr().unwrap();
    let seen_requests = Arc::new(AtomicUsize::new(0));
    let seen_clone = Arc::clone(&seen_requests);
    let body_clone = cpa1_response_json.clone();
    let server_handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut req_buf = [0u8; 4096];
        let n = stream.read(&mut req_buf).unwrap_or(0);
        let req_text = String::from_utf8_lossy(&req_buf[..n]);
        assert!(req_text.contains("GET /v1/models HTTP/1.1"), "unexpected request: {req_text}");
        assert!(req_text.contains("Accept-Encoding: identity"));
        assert!(req_text.contains("Authorization: Bearer sk-cpa1-cascade"));
        assert!(req_text.contains("X-CPA-Thinking-Probe-Depth: 1"));
        assert!(!req_text.to_ascii_lowercase().contains("anthropic-version"));
        seen_clone.fetch_add(1, Ordering::SeqCst);

        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body_clone.len(),
            body_clone
        );
        stream.write_all(resp.as_bytes()).unwrap();
    });

    // CPA2 配置：全局代理存在 + 通过 codex 与 openai-compatibility 双渠道指向同一 CPA1（proxy-url: direct）
    let cpa2_cfg_path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("cpa2_cascade.yaml");
    let cpa2_yaml = format!(
        r#"
config-version: 8
requests:
  proxy-url: "http://127.0.0.1:1"
api-keys:
  codex:
    - name: "cpa1-codex"
      base-url: "http://{cpa1_addr}/v1"
      proxy-url: "direct"
      headers:
        Anthropic-Version: "2023-06-01"
        Accept-Encoding: "zstd"
      keys:
        - api-key: "sk-cpa1-cascade"
      models:
        - name: "Qwen4-35B-A3B-A6000"
        - name: "Qwen3.8-27B"
          alias: "qwen38-via-codex"
  openai-compatibility:
    - name: "cpa1-openai"
      base-url: "http://{cpa1_addr}/v1/chat/completions"
      proxy-url: "direct"
      keys:
        - api-key: "sk-cpa1-cascade"
      models:
        - name: "gemma-4-12B-it"
        - name: "deepseek-flash"
"#,
    );
    fs::write(&cpa2_cfg_path, cpa2_yaml).expect("write cpa2 config");

    let plugin_yaml = format!(
        "enabled: true\nconfig_path: \"{}\"\ncache_ttl_seconds: 60\n",
        cpa2_cfg_path.display()
    );
    let reg_req = json!({
        "config_yaml": BASE64.encode(plugin_yaml.as_bytes()),
        "schema_version": 13
    })
    .to_string();
    let reg_resp = invoke_plugin(&plugin, "plugin.register", reg_req.as_bytes());
    assert_eq!(reg_resp["ok"], true);
    assert_eq!(reg_resp["result"]["schema_version"], 13);
    assert_eq!(
        reg_resp["result"]["capabilities"]["response_interceptor_omit_request_bodies"],
        true
    );

    let cpa2_openai_in = json!({
        "object": "list",
        "data": [
            {"id": "Qwen4-35B-A3B-A6000", "object": "model", "owned_by": "cpa1-codex"},
            {"id": "qwen38-via-codex", "object": "model", "owned_by": "cpa1-codex"},
            {"id": "gemma-4-12B-it", "object": "model", "owned_by": "cpa1-openai"},
            {"id": "deepseek-flash", "object": "model", "owned_by": "cpa1-openai"}
        ]
    });
    let cpa2_openai_out = intercept_model_list(&plugin, &cpa2_openai_in);
    server_handle.join().unwrap();

    // 同一 CPA1 URL + key 去重后只请求了一次，且走了 direct TCP 绕过不可达全局代理
    assert_eq!(seen_requests.load(Ordering::SeqCst), 1);
    assert_eq!(UPSTREAM_HTTP_CALLS.load(Ordering::SeqCst), 0);

    let data = cpa2_openai_out["data"].as_array().unwrap();
    // 正确保留 CPA1 的权威 thinking（含 none 而非 raw llamaswap 的 off）并补齐辅助字段
    assert_eq!(
        data[0]["thinking"]["levels"],
        json!(["high", "none", "low", "xhigh"])
    );
    assert_eq!(data[0]["thinking"]["default_level"], "high");
    assert_eq!(data[0]["thinking"]["enabled_by_default"], true);
    assert_eq!(data[0]["max_model_len"], 1048576);

    // 通过 codex 渠道别名的模型也继承了 CPA1 的真实档位
    assert_eq!(
        data[1]["thinking"]["levels"],
        json!(["low", "medium", "xhigh"])
    );
    assert_eq!(data[1]["thinking"]["default_level"], "xhigh");

    // 无 meta 的 toggle 模型在级联后依然保持 control="toggle"
    assert_eq!(data[2]["thinking"]["control"], "toggle");
    assert_eq!(data[2]["thinking"]["levels"], json!([]));
    assert_eq!(data[2]["thinking"]["enabled_by_default"], false);

    // effort 对象格式的模型（如 deepseek-flash）同时透传 thinking 与 max_output_tokens
    assert_eq!(data[3]["thinking"]["control"], "levels");
    assert_eq!(data[3]["thinking"]["levels"], json!(["low", "high", "max"]));
    assert_eq!(data[3]["thinking"]["default_level"], "high");
    assert_eq!(data[3]["max_model_len"], 1048576);
    assert_eq!(data[3]["max_output_tokens"], 393216);

    // 验证同一次缓存下 Codex 输出也能正确改写 deepseek-flash
    let cpa2_codex_in = json!({
        "models": [{
            "slug": "deepseek-flash",
            "context_window": 272000,
            "default_reasoning_level": "medium",
            "supported_reasoning_levels": [{"effort": "low", "description": "Fast"}]
        }]
    });
    let cpa2_codex_out = intercept_model_list(&plugin, &cpa2_codex_in);
    let ds_efforts: Vec<&str> = cpa2_codex_out["models"][0]["supported_reasoning_levels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["effort"].as_str().unwrap())
        .collect();
    assert_eq!(ds_efforts, vec!["low", "high", "max"]);
    assert_eq!(cpa2_codex_out["models"][0]["default_reasoning_level"], "high");
    assert_eq!(cpa2_codex_out["models"][0]["context_window"], 1048576);
    assert_eq!(cpa2_codex_out["models"][0]["max_tokens"], 393216);

    // 验证循环探测防护（X-CPA-Thinking-Probe-Depth: 4 直接放行不改写）
    let loop_req = json!({
        "Kind": "model_list",
        "RequestHeaders": {
            "X-CPA-Thinking-Probe-Depth": ["4"]
        },
        "Body": BASE64.encode(cpa2_openai_in.to_string().as_bytes())
    })
    .to_string();
    let loop_resp = invoke_plugin(&plugin, "response.intercept_after", loop_req.as_bytes());
    assert_eq!(loop_resp["ok"], true);
    assert!(loop_resp["result"].get("Body").is_none());
}

#[test]
fn cancels_stalling_upstream_and_serves_stale_while_revalidating() {
    let _guard = TEST_LOCK.lock().unwrap();
    invalidate_cache();
    UPSTREAM_HTTP_CALLS.store(0, Ordering::SeqCst);
    UPSTREAM_CANCEL_CALLS.store(0, Ordering::SeqCst);
    SLOW_RESPONSE_DELAY_MS.store(0, Ordering::SeqCst);
    *STALL_URL_SUBSTR.lock().unwrap() = Some("198.51.100.99".to_string());

    let test_cfg_path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("cpa_timeout_swr.yaml");
    let cpa_config_yaml = r#"
openai-compatibility:
  - name: "Dead Upstream"
    base-url: "http://198.51.100.99:9999/v1"
    api-key-entries:
      - api-key: "dead-key"
  - name: "Healthy Upstream"
    base-url: "http://10.21.22.120:13423/v1"
    api-key-entries:
      - api-key: "healthy-key"
"#;
    fs::write(&test_cfg_path, cpa_config_yaml).expect("write timeout/swr cpa config");

    // 配置 1 秒缓存 TTL 与 500ms 单上游超时（下限为 500ms）
    let plugin_yaml = format!(
        "enabled: true\nconfig_path: \"{}\"\ncache_ttl_seconds: 1\nupstream_timeout_ms: 500\n",
        test_cfg_path.display()
    );
    let plugin = init_with_yaml(&plugin_yaml);

    let openai_input = json!({
        "object": "list",
        "data": [
            {"id": "Qwen3.8-27B", "object": "model", "owned_by": "Healthy Upstream"}
        ]
    });

    // 首次冷加载：并发请求两个上游，Dead Upstream 在 500ms 被 host.http.cancel 取消，Healthy Upstream 正常返回
    let t0 = Instant::now();
    let first_out = intercept_model_list(&plugin, &openai_input);
    let cold_elapsed = t0.elapsed();
    assert_eq!(
        first_out["data"][0]["thinking"]["levels"],
        json!(["low", "medium", "xhigh"])
    );
    assert!(
        cold_elapsed < Duration::from_secs(2),
        "cold fetch should cancel stalling upstream around 500ms, got {:?} (next_op_id={}, http_calls={}, cancel_calls={})",
        cold_elapsed,
        NEXT_OP_ID.load(Ordering::SeqCst),
        UPSTREAM_HTTP_CALLS.load(Ordering::SeqCst),
        UPSTREAM_CANCEL_CALLS.load(Ordering::SeqCst)
    );
    assert_eq!(UPSTREAM_CANCEL_CALLS.load(Ordering::SeqCst), 1);
    assert_eq!(UPSTREAM_HTTP_CALLS.load(Ordering::SeqCst), 2);

    // 等待 1 秒 TTL 过期，同时模拟后台刷新较慢
    std::thread::sleep(Duration::from_millis(1100));
    *STALL_URL_SUBSTR.lock().unwrap() = None;
    SLOW_RESPONSE_DELAY_MS.store(350, Ordering::SeqCst);

    // 过期后的请求走 stale-while-revalidate，应当在几十毫秒内直接返回旧缓存，不在当前请求里阻塞等待 350ms
    let t1 = Instant::now();
    let stale_out = intercept_model_list(&plugin, &openai_input);
    let stale_elapsed = t1.elapsed();
    assert_eq!(
        stale_out["data"][0]["thinking"]["levels"],
        json!(["low", "medium", "xhigh"])
    );
    assert!(
        stale_elapsed < Duration::from_millis(150),
        "stale-while-revalidate must return immediately without waiting for slow background refresh, got {:?}",
        stale_elapsed
    );

    // 等待后台单飞刷新线程完成，清理测试状态
    let deadline = Instant::now() + Duration::from_secs(3);
    while UPSTREAM_HTTP_CALLS.load(Ordering::SeqCst) < 4 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(UPSTREAM_HTTP_CALLS.load(Ordering::SeqCst) >= 4);

    SLOW_RESPONSE_DELAY_MS.store(0, Ordering::SeqCst);
    *STALL_URL_SUBSTR.lock().unwrap() = None;
}
