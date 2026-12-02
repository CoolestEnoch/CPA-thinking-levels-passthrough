use crate::config::PluginConfig;
use crate::upstream::{UpstreamCatalog, UpstreamModelInfo};
use serde_json::{json, Map, Value};

pub fn rewrite_model_list_body(
    body: &[u8],
    catalog: &UpstreamCatalog,
    config: &PluginConfig,
) -> Result<Option<Vec<u8>>, String> {
    if catalog.is_empty() || body.is_empty() {
        return Ok(None);
    }

    let mut root: Value = serde_json::from_slice(body)
        .map_err(|e| format!("failed to parse CPA model list JSON: {e}"))?;

    let mut modified = false;

    if let Some(models) = root.get_mut("models").and_then(Value::as_array_mut) {
        for entry in models {
            if let Some(obj) = entry.as_object_mut() {
                if rewrite_codex_entry(obj, catalog, config) {
                    modified = true;
                }
            }
        }
    }

    if let Some(data) = root.get_mut("data").and_then(Value::as_array_mut) {
        for entry in data {
            if let Some(obj) = entry.as_object_mut() {
                if is_grok_entry(obj) {
                    if rewrite_grok_entry(obj, catalog, config) {
                        modified = true;
                    }
                } else if rewrite_openai_entry(obj, catalog, config) {
                    modified = true;
                }
            }
        }
    }

    if !modified {
        return Ok(None);
    }

    let encoded = serde_json::to_vec(&root)
        .map_err(|e| format!("failed to serialize rewritten model list JSON: {e}"))?;
    Ok(Some(encoded))
}

fn is_grok_entry(obj: &Map<String, Value>) -> bool {
    obj.contains_key("reasoning_efforts") || obj.contains_key("api_backend")
}

fn lookup_upstream<'a>(
    obj: &Map<String, Value>,
    catalog: &'a UpstreamCatalog,
) -> Option<&'a UpstreamModelInfo> {
    let key = obj
        .get("id")
        .and_then(Value::as_str)
        .or_else(|| obj.get("slug").and_then(Value::as_str))
        .or_else(|| obj.get("model").and_then(Value::as_str))?;
    catalog.get(key)
}

fn rewrite_codex_entry(
    obj: &mut Map<String, Value>,
    catalog: &UpstreamCatalog,
    config: &PluginConfig,
) -> bool {
    let Some(info) = lookup_upstream(obj, catalog) else {
        return false;
    };

    let mut changed = false;

    if let Some(thinking) = &info.thinking {
        let (levels, default_level) = thinking.resolve_effective_levels(config);
        let encoded_levels: Vec<Value> = levels
            .iter()
            .map(|lvl| {
                json!({
                    "effort": lvl,
                    "description": codex_reasoning_description(lvl),
                })
            })
            .collect();

        obj.insert(
            "supported_reasoning_levels".to_string(),
            Value::Array(encoded_levels),
        );

        match default_level {
            Some(default_lvl) => {
                obj.insert(
                    "default_reasoning_level".to_string(),
                    Value::String(default_lvl),
                );
            }
            None => {
                obj.remove("default_reasoning_level");
            }
        }
        changed = true;
    }

    if let Some(max_len) = info.max_model_len {
        obj.insert("context_window".to_string(), json!(max_len));
        obj.insert("max_context_window".to_string(), json!(max_len));
        obj.insert("max_model_len".to_string(), json!(max_len));
        changed = true;
    }

    changed
}

fn rewrite_grok_entry(
    obj: &mut Map<String, Value>,
    catalog: &UpstreamCatalog,
    config: &PluginConfig,
) -> bool {
    let Some(info) = lookup_upstream(obj, catalog) else {
        return false;
    };

    let mut changed = false;

    if let Some(thinking) = &info.thinking {
        let (levels, _) = thinking.resolve_effective_levels(config);
        let encoded_efforts: Vec<Value> = levels
            .iter()
            .map(|lvl| json!({ "value": lvl }))
            .collect();

        obj.insert(
            "reasoning_efforts".to_string(),
            Value::Array(encoded_efforts),
        );
        changed = true;
    }

    if let Some(max_len) = info.max_model_len {
        obj.insert("context_length".to_string(), json!(max_len));
        obj.insert("max_model_len".to_string(), json!(max_len));
        changed = true;
    }

    changed
}

fn rewrite_openai_entry(
    obj: &mut Map<String, Value>,
    catalog: &UpstreamCatalog,
    config: &PluginConfig,
) -> bool {
    let Some(info) = lookup_upstream(obj, catalog) else {
        return false;
    };

    let mut changed = false;

    // 透传上游（如 vLLM / llama-swap）的扩展字段（max_model_len、context_length、max_output_tokens、root、parent、permission 等）
    for (k, v) in &info.extra_fields {
        if !obj.contains_key(k) {
            obj.insert(k.clone(), v.clone());
            changed = true;
        }
    }

    // 若通过 config.yaml 或嵌套 meta 提取到了 max_model_len 但顶层尚未携带，补齐 max_model_len
    if let Some(max_len) = info.max_model_len {
        if !obj.contains_key("max_model_len") {
            obj.insert("max_model_len".to_string(), json!(max_len));
            changed = true;
        }
    }

    if let Some(thinking) = &info.thinking {
        let (levels, default_level) = thinking.resolve_effective_levels(config);
        let mut thinking_obj = Map::new();
        thinking_obj.insert(
            "control".to_string(),
            Value::String(thinking.control.as_str().to_string()),
        );
        thinking_obj.insert(
            "levels".to_string(),
            Value::Array(levels.into_iter().map(Value::String).collect()),
        );
        if let Some(default_lvl) = default_level {
            thinking_obj.insert("default_level".to_string(), Value::String(default_lvl));
        }
        if let Some(enabled) = thinking.thinking_enabled_by_default {
            thinking_obj.insert("enabled_by_default".to_string(), Value::Bool(enabled));
        }
        if let Some(param) = &thinking.thinking_toggle_parameter {
            thinking_obj.insert(
                "toggle_parameter".to_string(),
                Value::String(param.clone()),
            );
        }

        obj.insert("thinking".to_string(), Value::Object(thinking_obj));
        changed = true;
    }

    if config.passthrough_meta {
        if let Some(meta) = &info.raw_meta {
            obj.insert("meta".to_string(), meta.clone());
            changed = true;
        }
    }

    changed
}

fn codex_reasoning_description(level: &str) -> &'static str {
    match level {
        "none" => "No reasoning",
        "minimal" => "Fastest responses with minimal reasoning",
        "low" => "Fast responses with lighter reasoning",
        "medium" => "Balances speed and reasoning depth for everyday tasks",
        "high" => "Greater reasoning depth for complex problems",
        "xhigh" => "Extra high reasoning depth for complex problems",
        "max" => "Maximum available reasoning depth for complex problems",
        "ultra" => "Ultra reasoning depth for complex problems",
        _ => "Custom reasoning level",
    }
}
