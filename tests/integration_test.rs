use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde_json::{json, Value};
use std::ffi::{c_void, CStr, CString};
use std::fs;
use std::os::raw::c_char;
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use thinking_levels_passthrough::abi::{
    free_owned_buffer, write_buffer, CliproxyBuffer, CliproxyHostApi, CliproxyPluginApi,
    ABI_VERSION,
};
use thinking_levels_passthrough::cliproxy_plugin_init;

static TEST_LOCK: Mutex<()> = Mutex::new(());
static UPSTREAM_HTTP_CALLS: AtomicUsize = AtomicUsize::new(0);
static LAST_AUTH_HEADER: Mutex<Option<String>> = Mutex::new(None);
static LAST_URL: Mutex<Option<String>> = Mutex::new(None);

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
        "host.http.do" => {
            UPSTREAM_HTTP_CALLS.fetch_add(1, Ordering::SeqCst);
            if let Ok(req_val) = serde_json::from_slice::<Value>(req_bytes) {
                if let Some(url) = req_val.get("url").and_then(Value::as_str) {
                    *LAST_URL.lock().unwrap() = Some(url.to_string());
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
    UPSTREAM_HTTP_CALLS.store(0, Ordering::SeqCst);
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
