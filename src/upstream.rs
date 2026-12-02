use crate::abi;
use crate::config::{normalize_models_url, PluginConfig};
use crate::cpa_config::{
    load_cpa_config, resolve_cpa_config_path, CpaModelEntry, CpaThinkingConfig,
};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReasoningControl {
    Levels,
    Toggle,
    None,
    Unknown,
}

impl ReasoningControl {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Levels => "levels",
            Self::Toggle => "toggle",
            Self::None => "none",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct UpstreamThinking {
    pub control: ReasoningControl,
    pub levels: Vec<String>,
    pub default_level: Option<String>,
    pub thinking_enabled_by_default: Option<bool>,
    pub thinking_toggle_parameter: Option<String>,
}

impl UpstreamThinking {
    /// 计算对外暴露的思考等级列表与默认等级。
    /// 对于 toggle 模式，若配置了 toggle_levels 则映射为对应等级，否则保持空列表以忠实反映模型不支持多档等级。
    pub fn resolve_effective_levels(&self, config: &PluginConfig) -> (Vec<String>, Option<String>) {
        match self.control {
            ReasoningControl::Levels => {
                let levels = dedup_levels(&self.levels);
                let default_level = choose_default_level(&levels, self.default_level.as_deref());
                (levels, default_level)
            }
            ReasoningControl::Toggle => {
                if config.toggle_levels.is_empty() {
                    (Vec::new(), None)
                } else {
                    let levels = dedup_levels(&config.toggle_levels);
                    let default_level = match self.thinking_enabled_by_default {
                        Some(false) if levels.iter().any(|l| l == "none") => {
                            Some("none".to_string())
                        }
                        Some(true) => levels
                            .iter()
                            .find(|l| l.as_str() != "none")
                            .cloned()
                            .or_else(|| levels.first().cloned()),
                        _ => choose_default_level(&levels, None),
                    };
                    (levels, default_level)
                }
            }
            ReasoningControl::None | ReasoningControl::Unknown => (Vec::new(), None),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct UpstreamModelInfo {
    pub thinking: Option<UpstreamThinking>,
    pub max_model_len: Option<u64>,
    pub raw_meta: Option<Value>,
    pub extra_fields: Map<String, Value>,
}

impl UpstreamModelInfo {
    fn is_empty(&self) -> bool {
        self.thinking.is_none()
            && self.max_model_len.is_none()
            && self.raw_meta.is_none()
            && self.extra_fields.is_empty()
    }
}

pub type UpstreamCatalog = HashMap<String, UpstreamModelInfo>;

struct CachedCatalog {
    config_path: PathBuf,
    config_mtime: Option<SystemTime>,
    fetched_at: Instant,
    catalog: UpstreamCatalog,
}

static CACHE: Mutex<Option<CachedCatalog>> = Mutex::new(None);

pub fn invalidate_cache() {
    if let Ok(mut guard) = CACHE.lock() {
        *guard = None;
    }
}

/// 自动读取 CPA 自身的 config.yaml，拉取所有已启用的 openai-compatibility 上游真实模型元数据（思考等级、max_model_len 等），
/// 并合并 config.yaml 中显式声明的 models[].thinking 与 max-context-length 配置。
pub fn fetch_catalog(
    plugin_cfg: &PluginConfig,
    host_callback_id: Option<&str>,
) -> Result<UpstreamCatalog, String> {
    let config_path = resolve_cpa_config_path(plugin_cfg.config_path.as_deref()).ok_or_else(
        || "unable to locate CPA config.yaml from process args or working directory".to_string(),
    )?;

    let current_mtime = fs::metadata(&config_path)
        .ok()
        .and_then(|m| m.modified().ok());

    if plugin_cfg.cache_ttl_seconds > 0 {
        if let Ok(guard) = CACHE.lock() {
            if let Some(entry) = guard.as_ref() {
                if entry.config_path == config_path
                    && entry.config_mtime == current_mtime
                    && entry.fetched_at.elapsed()
                        < Duration::from_secs(plugin_cfg.cache_ttl_seconds)
                {
                    return Ok(entry.catalog.clone());
                }
            }
        }
    }

    let (cpa_cfg, loaded_mtime) = load_cpa_config(&config_path)?;
    let mut merged: UpstreamCatalog = HashMap::new();

    // 1. 先收集 CPA config.yaml 中各渠道显式配置的 models[].thinking / max-context-length
    for provider in cpa_cfg.all_generic_providers() {
        if provider.disabled {
            continue;
        }
        apply_configured_overrides(&mut merged, &provider.prefix, &provider.models);
    }

    // 2. 遍历所有启用的 openai-compatibility 上游（同时兼容 v7 顶层与 v8 api-keys 嵌套格式）
    for provider in cpa_cfg.all_openai_compat() {
        if provider.disabled {
            continue;
        }

        let base_url = provider.base_url.trim();
        if !base_url.is_empty() {
            let models_url = normalize_models_url(base_url);
            let api_key = provider.first_api_key();

            match abi::host_http_get(&models_url, api_key, &provider.headers, host_callback_id) {
                Ok((status, body)) if (200..300).contains(&status) => {
                    match parse_upstream_models_json(&body) {
                        Ok(upstream_map) => {
                            merge_provider_upstream(
                                &mut merged,
                                &provider.prefix,
                                &provider.models,
                                upstream_map,
                            );
                        }
                        Err(e) => {
                            abi::host_log(
                                "warn",
                                &format!(
                                    "failed to parse upstream models from {} ({}): {e}",
                                    provider.name, models_url
                                ),
                            );
                        }
                    }
                }
                Ok((status, _)) => {
                    abi::host_log(
                        "warn",
                        &format!(
                            "upstream {} ({}) returned HTTP {status}",
                            provider.name, models_url
                        ),
                    );
                }
                Err(e) => {
                    abi::host_log(
                        "warn",
                        &format!(
                            "failed to fetch upstream {} ({}): {e}",
                            provider.name, models_url
                        ),
                    );
                }
            }
        }

        // 若管理员在 CPA config.yaml 里为某些模型显式写了 thinking.levels 或 max-context-length，以显式配置优先合并
        apply_configured_overrides(&mut merged, &provider.prefix, &provider.models);
    }

    if plugin_cfg.cache_ttl_seconds > 0 {
        if let Ok(mut guard) = CACHE.lock() {
            *guard = Some(CachedCatalog {
                config_path,
                config_mtime: loaded_mtime.or(current_mtime),
                fetched_at: Instant::now(),
                catalog: merged.clone(),
            });
        }
    }

    Ok(merged)
}

fn apply_prefix(prefix: &str, id: &str) -> String {
    let trimmed_prefix = prefix.trim();
    if trimmed_prefix.is_empty() {
        id.to_string()
    } else if trimmed_prefix.ends_with('/') {
        format!("{trimmed_prefix}{id}")
    } else {
        format!("{trimmed_prefix}/{id}")
    }
}

fn merge_provider_upstream(
    merged: &mut UpstreamCatalog,
    prefix: &str,
    configured_models: &[CpaModelEntry],
    upstream_map: UpstreamCatalog,
) {
    for (upstream_id, info) in &upstream_map {
        merged.insert(apply_prefix(prefix, upstream_id), info.clone());
    }

    for model_cfg in configured_models {
        let name = model_cfg.name.trim();
        let alias = model_cfg.alias.trim();
        if name.is_empty() || alias.is_empty() {
            continue;
        }
        if let Some(info) = upstream_map.get(name) {
            merged.insert(apply_prefix(prefix, alias), info.clone());
        }
    }
}

fn apply_configured_overrides(
    merged: &mut UpstreamCatalog,
    prefix: &str,
    models: &[CpaModelEntry],
) {
    for model_cfg in models {
        if model_cfg.thinking.is_none() && model_cfg.max_context_length == 0 {
            continue;
        }
        let target_id = if !model_cfg.alias.trim().is_empty() {
            model_cfg.alias.trim()
        } else {
            model_cfg.name.trim()
        };
        if target_id.is_empty() {
            continue;
        }
        let key = apply_prefix(prefix, target_id);
        let entry = merged.entry(key).or_default();
        if let Some(thinking_cfg) = model_cfg.thinking.as_ref() {
            entry.thinking = Some(thinking_from_cpa_config(thinking_cfg));
        }
        if model_cfg.max_context_length > 0 && entry.max_model_len.is_none() {
            entry.max_model_len = Some(model_cfg.max_context_length);
        }
    }
}

fn thinking_from_cpa_config(cfg: &CpaThinkingConfig) -> UpstreamThinking {
    let mut levels = dedup_levels(&cfg.levels);
    if cfg.zero_allowed && !levels.is_empty() && !levels.iter().any(|l| l == "none") {
        levels.insert(0, "none".to_string());
    }
    let control = if levels.is_empty() {
        ReasoningControl::None
    } else {
        ReasoningControl::Levels
    };
    let default_level = choose_default_level(&levels, None);
    UpstreamThinking {
        control,
        levels,
        default_level,
        thinking_enabled_by_default: None,
        thinking_toggle_parameter: None,
    }
}

pub fn parse_upstream_models_json(body: &[u8]) -> Result<UpstreamCatalog, String> {
    let root: Value = serde_json::from_slice(body)
        .map_err(|e| format!("failed to parse upstream /v1/models JSON: {e}"))?;

    let items = root
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| root.get("models").and_then(Value::as_array))
        .ok_or_else(|| "upstream response has neither 'data' nor 'models' array".to_string())?;

    let mut catalog = HashMap::with_capacity(items.len());
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(id) = obj
            .get("id")
            .and_then(Value::as_str)
            .or_else(|| obj.get("slug").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };

        let info = extract_model_info(obj);
        if !info.is_empty() {
            catalog.insert(id.to_string(), info);
        }
    }
    Ok(catalog)
}

fn extract_model_info(obj: &Map<String, Value>) -> UpstreamModelInfo {
    let thinking = extract_model_thinking(obj);
    let max_model_len = extract_max_model_len(obj);
    let raw_meta = obj.get("meta").cloned();
    let extra_fields = extract_passthrough_fields(obj);

    UpstreamModelInfo {
        thinking,
        max_model_len,
        raw_meta,
        extra_fields,
    }
}

fn extract_max_model_len(obj: &Map<String, Value>) -> Option<u64> {
    for key in [
        "max_model_len",
        "context_length",
        "max_context_length",
        "max_context_window",
        "context_window",
        "input_token_limit",
    ] {
        if let Some(n) = obj.get(key).and_then(as_positive_u64) {
            return Some(n);
        }
    }

    if let Some(meta) = obj.get("meta").and_then(Value::as_object) {
        if let Some(n) = meta.get("n_ctx_train").and_then(as_positive_u64) {
            return Some(n);
        }
        if let Some(ls) = meta.get("llamaswap").and_then(Value::as_object) {
            for key in ["max_model_len", "context_length", "context_window"] {
                if let Some(n) = ls.get(key).and_then(as_positive_u64) {
                    return Some(n);
                }
            }
        }
    }

    None
}

fn as_positive_u64(v: &Value) -> Option<u64> {
    v.as_u64().filter(|&n| n > 0)
}

/// 保留上游（如 vLLM / llama-swap / SGLang）在 /v1/models 中返回的扩展字段（如 max_model_len、
/// root、parent、permission、max_output_tokens、max_completion_tokens、context_length、status、description 等），
/// 仅排除 CPA 自身维护的基础字段及由插件单独处理的思考能力/meta 字段。
fn extract_passthrough_fields(obj: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in obj {
        match k.as_str() {
            "id"
            | "slug"
            | "object"
            | "created"
            | "owned_by"
            | "meta"
            | "thinking"
            | "supported_reasoning_levels"
            | "default_reasoning_level"
            | "reasoning_efforts" => continue,
            _ => {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    out
}

fn extract_model_thinking(obj: &Map<String, Value>) -> Option<UpstreamThinking> {
    // 1. 优先解析 llama-swap / vLLM 格式：meta.llamaswap
    if let Some(llamaswap) = obj
        .get("meta")
        .and_then(|m| m.get("llamaswap"))
        .and_then(Value::as_object)
    {
        let control_str = llamaswap
            .get("reasoning_control")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase());

        let levels = extract_string_array(llamaswap.get("supported_reasoning_efforts"));
        let default_level = llamaswap
            .get("default_reasoning_effort")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let thinking_enabled_by_default = llamaswap
            .get("thinking_enabled_by_default")
            .and_then(Value::as_bool);
        let thinking_toggle_parameter = llamaswap
            .get("thinking_toggle_parameter")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);

        let control = match control_str.as_deref() {
            Some("levels") => ReasoningControl::Levels,
            Some("toggle") => ReasoningControl::Toggle,
            Some("none") => ReasoningControl::None,
            Some("unknown") => ReasoningControl::Unknown,
            _ if !levels.is_empty() => ReasoningControl::Levels,
            _ => ReasoningControl::Unknown,
        };

        return Some(UpstreamThinking {
            control,
            levels,
            default_level,
            thinking_enabled_by_default,
            thinking_toggle_parameter,
        });
    }

    // 2. CPA / OpenAI 扩展格式：thinking.levels
    if let Some(thinking) = obj.get("thinking").and_then(Value::as_object) {
        let levels = extract_string_array(thinking.get("levels"));
        let default_level = thinking
            .get("default_level")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let control = if !levels.is_empty() {
            ReasoningControl::Levels
        } else {
            ReasoningControl::None
        };
        return Some(UpstreamThinking {
            control,
            levels,
            default_level,
            thinking_enabled_by_default: thinking.get("enabled_by_default").and_then(Value::as_bool),
            thinking_toggle_parameter: thinking
                .get("toggle_parameter")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
        });
    }

    // 3. Codex 格式：supported_reasoning_levels
    if let Some(raw_levels) = obj.get("supported_reasoning_levels").and_then(Value::as_array) {
        let mut levels = Vec::new();
        for entry in raw_levels {
            if let Some(effort) = entry.get("effort").and_then(Value::as_str) {
                let normalized = effort.trim().to_ascii_lowercase();
                if !normalized.is_empty() {
                    levels.push(normalized);
                }
            }
        }
        let default_level = obj
            .get("default_reasoning_level")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let control = if !levels.is_empty() {
            ReasoningControl::Levels
        } else {
            ReasoningControl::None
        };
        return Some(UpstreamThinking {
            control,
            levels,
            default_level,
            thinking_enabled_by_default: None,
            thinking_toggle_parameter: None,
        });
    }

    // 4. Grok 格式：reasoning_efforts
    if let Some(raw_efforts) = obj.get("reasoning_efforts").and_then(Value::as_array) {
        let mut levels = Vec::new();
        for entry in raw_efforts {
            if let Some(v) = entry
                .as_str()
                .or_else(|| entry.get("value").and_then(Value::as_str))
            {
                let normalized = v.trim().to_ascii_lowercase();
                if !normalized.is_empty() {
                    levels.push(normalized);
                }
            }
        }
        let control = if !levels.is_empty() {
            ReasoningControl::Levels
        } else {
            ReasoningControl::None
        };
        return Some(UpstreamThinking {
            control,
            levels,
            default_level: None,
            thinking_enabled_by_default: None,
            thinking_toggle_parameter: None,
        });
    }

    None
}

fn extract_string_array(val: Option<&Value>) -> Vec<String> {
    let Some(arr) = val.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        if let Some(s) = item.as_str() {
            let normalized = s.trim().to_ascii_lowercase();
            if !normalized.is_empty() {
                out.push(normalized);
            }
        }
    }
    dedup_levels(&out)
}

fn dedup_levels(input: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(input.len());
    for item in input {
        let normalized = item.trim().to_ascii_lowercase();
        if !normalized.is_empty() && !out.contains(&normalized) {
            out.push(normalized);
        }
    }
    out
}

fn choose_default_level(levels: &[String], preferred: Option<&str>) -> Option<String> {
    if levels.is_empty() {
        return None;
    }
    if let Some(pref) = preferred {
        let normalized = pref.trim().to_ascii_lowercase();
        if levels.iter().any(|l| l == &normalized) {
            return Some(normalized);
        }
    }
    if levels.iter().any(|l| l == "medium") {
        return Some("medium".to_string());
    }
    levels
        .iter()
        .find(|l| l.as_str() != "none")
        .cloned()
        .or_else(|| levels.first().cloned())
}
