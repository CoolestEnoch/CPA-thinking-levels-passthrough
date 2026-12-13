use crate::config::PluginConfig;
use crate::upstream::{lookup_catalog, UpstreamCatalog, UpstreamModelInfo};
use serde_json::{json, Map, Value};

const CLAUDE_DD_MODEL_PREFIX: &str = "claude-fable-5-dd-";

const MUSE_CODE_CANONICAL_ORDER: &[&str] = &[
    "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
];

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
                if is_gemini_entry(obj) {
                    if rewrite_gemini_entry(obj, catalog) {
                        modified = true;
                    }
                } else if rewrite_codex_entry(obj, catalog, config) {
                    modified = true;
                }
            }
        }
    } else if let Some(data) = root.get_mut("data").and_then(Value::as_array_mut) {
        for entry in data {
            if let Some(obj) = entry.as_object_mut() {
                if is_muse_code_entry(obj) {
                    if rewrite_muse_code_entry(obj, catalog, config) {
                        modified = true;
                    }
                } else if is_grok_entry(obj) {
                    if rewrite_grok_entry(obj, catalog, config) {
                        modified = true;
                    }
                } else if rewrite_openai_entry(obj, catalog, config) {
                    modified = true;
                }
            }
        }
    } else if let Some(obj) = root.as_object_mut() {
        // 兼容直接针对单模型详情响应的拦截场景
        if is_gemini_entry(obj) {
            modified = rewrite_gemini_entry(obj, catalog);
        } else if is_muse_code_entry(obj) {
            modified = rewrite_muse_code_entry(obj, catalog, config);
        } else if is_grok_entry(obj) {
            modified = rewrite_grok_entry(obj, catalog, config);
        } else if obj.contains_key("slug") || obj.contains_key("supported_reasoning_levels") {
            modified = rewrite_codex_entry(obj, catalog, config);
        } else if obj.contains_key("id") {
            modified = rewrite_openai_entry(obj, catalog, config);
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

fn is_muse_code_entry(obj: &Map<String, Value>) -> bool {
    obj.get("metadata")
        .and_then(|m| m.get("muse-code"))
        .and_then(Value::as_object)
        .is_some()
}

fn is_gemini_entry(obj: &Map<String, Value>) -> bool {
    !obj.contains_key("slug")
        && !obj.contains_key("supported_reasoning_levels")
        && obj
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|n| n.starts_with("models/"))
}

fn resolve_claude_cloaked_id(id: &str) -> Option<String> {
    let encoded = id.strip_prefix(CLAUDE_DD_MODEL_PREFIX)?;
    if encoded.is_empty() {
        return None;
    }
    Some(encoded.chars().rev().collect())
}

fn lookup_upstream<'a>(
    obj: &Map<String, Value>,
    catalog: &'a UpstreamCatalog,
) -> Option<&'a UpstreamModelInfo> {
    let key = obj
        .get("id")
        .and_then(Value::as_str)
        .or_else(|| obj.get("slug").and_then(Value::as_str))
        .or_else(|| obj.get("model").and_then(Value::as_str))
        .or_else(|| {
            obj.get("name")
                .and_then(Value::as_str)
                .map(|n| n.strip_prefix("models/").unwrap_or(n))
        })?;

    if let Some(found) = lookup_catalog(catalog, key) {
        return Some(found);
    }

    if let Some(uncloaked) = resolve_claude_cloaked_id(key) {
        if let Some(found) = lookup_catalog(catalog, &uncloaked) {
            return Some(found);
        }
    }

    None
}

fn normalize_client_effort(level: &str) -> &str {
    match level {
        "off" => "none",
        other => other,
    }
}

fn normalize_client_levels(levels: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(levels.len());
    for lvl in levels {
        let mapped = normalize_client_effort(lvl);
        if !mapped.is_empty() && !out.iter().any(|x| x == mapped) {
            out.push(mapped.to_string());
        }
    }
    out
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
        let (raw_levels, raw_default) = thinking.resolve_effective_levels(config);
        let levels = normalize_client_levels(&raw_levels);
        let default_level = raw_default.map(|d| normalize_client_effort(&d).to_string());

        let mut encoded_levels: Vec<Value> = levels
            .iter()
            .map(|lvl| {
                json!({
                    "effort": lvl,
                    "description": codex_reasoning_description(lvl),
                })
            })
            .collect();

        // 与 CPA codex/models.go 一致：modes（ultra / persistent）作为额外选择器选项追加，不作为默认档位。
        if !encoded_levels.is_empty() {
            for mode in ["ultra", "persistent"] {
                if thinking.modes.iter().any(|m| m == mode)
                    && !levels.iter().any(|l| l == mode)
                {
                    encoded_levels.push(json!({
                        "effort": mode,
                        "description": codex_reasoning_description(mode),
                    }));
                }
            }
        }

        obj.insert(
            "supported_reasoning_levels".to_string(),
            Value::Array(encoded_levels),
        );

        match default_level.filter(|d| levels.iter().any(|l| l == d)) {
            Some(default_lvl) => {
                obj.insert(
                    "default_reasoning_level".to_string(),
                    Value::String(default_lvl),
                );
            }
            None => {
                if let Some(fallback) = levels
                    .iter()
                    .find(|l| l.as_str() != "none")
                    .or_else(|| levels.first())
                {
                    obj.insert(
                        "default_reasoning_level".to_string(),
                        Value::String(fallback.clone()),
                    );
                } else {
                    obj.remove("default_reasoning_level");
                }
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

    if let Some(max_out) = info.max_output_tokens {
        obj.insert("max_tokens".to_string(), json!(max_out));
        changed = true;
    }

    changed
}

fn rewrite_gemini_entry(obj: &mut Map<String, Value>, catalog: &UpstreamCatalog) -> bool {
    let Some(info) = lookup_upstream(obj, catalog) else {
        return false;
    };

    let mut changed = false;
    if let Some(max_len) = info.max_model_len {
        obj.insert("inputTokenLimit".to_string(), json!(max_len));
        changed = true;
    }
    if let Some(max_out) = info.max_output_tokens {
        obj.insert("outputTokenLimit".to_string(), json!(max_out));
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
        let (raw_levels, _) = thinking.resolve_effective_levels(config);
        let levels = normalize_client_levels(&raw_levels);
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
        obj.insert("context_window".to_string(), json!(max_len));
        obj.insert("context_length".to_string(), json!(max_len));
        obj.insert("max_model_len".to_string(), json!(max_len));
        changed = true;
    }

    changed
}

fn rewrite_muse_code_entry(
    obj: &mut Map<String, Value>,
    catalog: &UpstreamCatalog,
    config: &PluginConfig,
) -> bool {
    let Some(info) = lookup_upstream(obj, catalog) else {
        return false;
    };

    let Some(mc) = obj
        .get_mut("metadata")
        .and_then(|m| m.get_mut("muse-code"))
        .and_then(Value::as_object_mut)
    else {
        return false;
    };

    let mut changed = false;
    let is_hidden = mc
        .get("is_hidden")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let family = mc
        .get("family")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    if let Some(thinking) = &info.thinking {
        let (raw_levels, raw_default) = thinking.resolve_effective_levels(config);
        let mut allowed_levels: Vec<String> = Vec::new();
        if !is_hidden {
            for &canon in MUSE_CODE_CANONICAL_ORDER {
                if raw_levels.iter().any(|l| l == canon)
                    || (canon == "ultra" && thinking.modes.iter().any(|m| m == "ultra"))
                {
                    allowed_levels.push(canon.to_string());
                }
            }
        }

        if allowed_levels.is_empty() {
            mc.insert("reasoning".to_string(), Value::Bool(false));
            mc.insert("temperature".to_string(), Value::Bool(!is_hidden));
            mc.remove("variants");
            if let Some(opts) = mc.get_mut("options").and_then(Value::as_object_mut) {
                opts.remove("reasoningEffort");
                opts.remove("forceReasoning");
                opts.remove("include");
            }
        } else {
            mc.insert("reasoning".to_string(), Value::Bool(true));
            mc.insert("temperature".to_string(), Value::Bool(false));

            let mut variants = Map::new();
            for lvl in &allowed_levels {
                variants.insert(lvl.clone(), json!({ "reasoningEffort": lvl }));
            }
            mc.insert("variants".to_string(), Value::Object(variants));

            let default_effort = raw_default
                .filter(|d| allowed_levels.iter().any(|l| l == d))
                .or_else(|| {
                    let prefs: &[&str] = if family == "avocado" {
                        &["high", "medium"]
                    } else {
                        &["medium", "high"]
                    };
                    prefs
                        .iter()
                        .find(|&&p| allowed_levels.iter().any(|l| l == p))
                        .map(|&s| s.to_string())
                })
                .unwrap_or_else(|| allowed_levels[0].clone());

            let opts = mc
                .entry("options".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(opts_map) = opts.as_object_mut() {
                opts_map.insert(
                    "reasoningEffort".to_string(),
                    Value::String(default_effort),
                );
                opts_map.insert("forceReasoning".to_string(), Value::Bool(true));
                if !opts_map.contains_key("include") {
                    opts_map.insert(
                        "include".to_string(),
                        json!(["reasoning.encrypted_content"]),
                    );
                }
            }
        }
        changed = true;
    }

    if info.max_model_len.is_some() || info.max_output_tokens.is_some() {
        let limit = mc
            .entry("limit".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(limit_map) = limit.as_object_mut() {
            if let Some(max_len) = info.max_model_len {
                limit_map.insert("context".to_string(), json!(max_len));
                changed = true;
            }
            if let Some(max_out) = info.max_output_tokens {
                limit_map.insert("output".to_string(), json!(max_out));
                changed = true;
            }
        }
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

    // 透传上游（如 vLLM / llama-swap / CPA1）的扩展字段（max_model_len、context_length、max_output_tokens、root、parent、permission 等）
    for (k, v) in &info.extra_fields {
        if !obj.contains_key(k) {
            obj.insert(k.clone(), v.clone());
            changed = true;
        }
    }

    // 若通过 config.yaml 或嵌套 meta 提取到了 max_model_len 但顶层尚未携带，补齐 max_model_len；
    // 若是 Anthropic /v1/models 条目同时更新 max_input_tokens。
    if let Some(max_len) = info.max_model_len {
        if !obj.contains_key("max_model_len") {
            obj.insert("max_model_len".to_string(), json!(max_len));
            changed = true;
        }
        if obj.contains_key("max_input_tokens") {
            obj.insert("max_input_tokens".to_string(), json!(max_len));
            changed = true;
        }
    }

    if let Some(max_out) = info.max_output_tokens {
        if obj.contains_key("max_tokens") {
            obj.insert("max_tokens".to_string(), json!(max_out));
            changed = true;
        } else if !obj.contains_key("max_output_tokens") {
            obj.insert("max_output_tokens".to_string(), json!(max_out));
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
        if !thinking.modes.is_empty() {
            thinking_obj.insert(
                "modes".to_string(),
                Value::Array(thinking.modes.iter().cloned().map(Value::String).collect()),
            );
        }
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
        "ultra" => "Maximum reasoning with automatic task delegation",
        "persistent" => "Keep working on long-running tasks",
        _ => "Custom reasoning level",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::upstream::{ReasoningControl, UpstreamThinking};
    use std::collections::HashMap;

    #[test]
    fn rewrites_muse_code_claude_cloaked_gemini_and_codex_off_level() {
        let mut catalog: UpstreamCatalog = HashMap::new();
        catalog.insert(
            "Qwen4-35B-A3B-A6000".to_string(),
            UpstreamModelInfo {
                thinking: Some(UpstreamThinking {
                    control: ReasoningControl::Levels,
                    levels: vec![
                        "off".into(),
                        "low".into(),
                        "high".into(),
                        "xhigh".into(),
                    ],
                    modes: vec!["persistent".into()],
                    default_level: Some("high".into()),
                    thinking_enabled_by_default: Some(true),
                    thinking_toggle_parameter: None,
                }),
                max_model_len: Some(1_048_576),
                max_output_tokens: Some(393_216),
                raw_meta: None,
                extra_fields: Map::new(),
            },
        );
        catalog.insert(
            "Qwen3-VL-8B-Instruct".to_string(),
            UpstreamModelInfo {
                thinking: Some(UpstreamThinking {
                    control: ReasoningControl::None,
                    levels: vec![],
                    modes: vec![],
                    default_level: None,
                    thinking_enabled_by_default: None,
                    thinking_toggle_parameter: None,
                }),
                max_model_len: Some(262_144),
                max_output_tokens: Some(65_536),
                raw_meta: None,
                extra_fields: Map::new(),
            },
        );

        let cfg = PluginConfig::default();

        // 1. Codex: "off" 规范化为 "none"，modes 追加 persistent
        let codex_body = json!({
            "models": [{
                "slug": "Qwen4-35B-A3B-A6000",
                "context_window": 272000,
                "supported_reasoning_levels": [{"effort": "low", "description": "Fast"}],
                "default_reasoning_level": "medium"
            }]
        });
        let rewritten = rewrite_model_list_body(codex_body.to_string().as_bytes(), &catalog, &cfg)
            .unwrap()
            .unwrap();
        let out: Value = serde_json::from_slice(&rewritten).unwrap();
        let efforts: Vec<&str> = out["models"][0]["supported_reasoning_levels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["effort"].as_str().unwrap())
            .collect();
        assert_eq!(efforts, vec!["none", "low", "high", "xhigh", "persistent"]);
        assert_eq!(out["models"][0]["default_reasoning_level"], "high");
        assert_eq!(out["models"][0]["max_tokens"], 393_216);

        // 2. Muse Code: 改写 metadata.muse-code.variants / reasoning / limit.context
        let mc_body = json!({
            "object": "list",
            "data": [
                {
                    "id": "Qwen4-35B-A3B-A6000",
                    "object": "model",
                    "metadata": {
                        "muse-code": {
                            "family": "openai",
                            "is_hidden": false,
                            "reasoning": true,
                            "temperature": false,
                            "options": {"reasoningEffort": "medium", "forceReasoning": true},
                            "variants": {"low": {"reasoningEffort": "low"}, "medium": {"reasoningEffort": "medium"}}
                        }
                    }
                },
                {
                    "id": "Qwen3-VL-8B-Instruct",
                    "object": "model",
                    "metadata": {
                        "muse-code": {
                            "family": "openai",
                            "is_hidden": false,
                            "reasoning": true,
                            "temperature": false,
                            "options": {"reasoningEffort": "medium", "forceReasoning": true},
                            "variants": {"low": {"reasoningEffort": "low"}}
                        }
                    }
                }
            ]
        });
        let mc_out: Value = serde_json::from_slice(
            &rewrite_model_list_body(mc_body.to_string().as_bytes(), &catalog, &cfg)
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        let mc0 = &mc_out["data"][0]["metadata"]["muse-code"];
        assert_eq!(mc0["reasoning"], true);
        assert_eq!(mc0["options"]["reasoningEffort"], "high");
        assert_eq!(mc0["limit"]["context"], 1_048_576);
        assert_eq!(mc0["limit"]["output"], 393_216);
        assert!(mc0["variants"].get("off").is_none());
        assert!(mc0["variants"].get("none").is_none());
        assert_eq!(mc0["variants"]["xhigh"]["reasoningEffort"], "xhigh");
        assert!(mc_out["data"][0].get("thinking").is_none());

        let mc1 = &mc_out["data"][1]["metadata"]["muse-code"];
        assert_eq!(mc1["reasoning"], false);
        assert_eq!(mc1["temperature"], true);
        assert!(mc1.get("variants").is_none());
        assert!(mc1["options"].get("reasoningEffort").is_none());

        // 3. Claude 伪装 ID (claude-fable-5-dd-<reversed>)
        let cloaked_id = format!(
            "{}{}",
            CLAUDE_DD_MODEL_PREFIX,
            "Qwen3-VL-8B-Instruct".chars().rev().collect::<String>()
        );
        let claude_body = json!({
            "data": [{
                "id": cloaked_id,
                "type": "model",
                "display_name": "Qwen3-VL",
                "max_input_tokens": 200000,
                "max_tokens": 64000
            }]
        });
        let claude_out: Value = serde_json::from_slice(
            &rewrite_model_list_body(claude_body.to_string().as_bytes(), &catalog, &cfg)
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(claude_out["data"][0]["max_input_tokens"], 262_144);
        assert_eq!(claude_out["data"][0]["max_tokens"], 65_536);
        assert_eq!(claude_out["data"][0]["thinking"]["control"], "none");

        // 4. Gemini (/v1beta/models)
        let gemini_body = json!({
            "models": [{
                "name": "models/Qwen3-VL-8B-Instruct",
                "inputTokenLimit": 128000
            }]
        });
        let gemini_out: Value = serde_json::from_slice(
            &rewrite_model_list_body(gemini_body.to_string().as_bytes(), &catalog, &cfg)
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(gemini_out["models"][0]["inputTokenLimit"], 262_144);
        assert_eq!(gemini_out["models"][0]["outputTokenLimit"], 65_536);
        assert!(gemini_out["models"][0]
            .get("supported_reasoning_levels")
            .is_none());
    }
}
