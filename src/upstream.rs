use crate::abi::{self, HttpProbeOptions};
use crate::config::{normalize_models_url, PluginConfig};
use crate::cpa_config::{
    load_cpa_config, resolve_cpa_config_path, CpaModelEntry, CpaThinkingConfig,
    ResolvedUpstreamProvider,
};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

const FAILED_FETCH_RETRY_TTL_SECONDS: u64 = 5;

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

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "levels" => Some(Self::Levels),
            "toggle" => Some(Self::Toggle),
            "none" => Some(Self::None),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct UpstreamThinking {
    pub control: ReasoningControl,
    pub levels: Vec<String>,
    pub modes: Vec<String>,
    pub default_level: Option<String>,
    pub thinking_enabled_by_default: Option<bool>,
    pub thinking_toggle_parameter: Option<String>,
}

impl UpstreamThinking {
    /// 计算对外暴露的思考等级列表与默认等级。
    /// 对于 toggle 模式，优先使用当前节点配置的 toggle_levels；若未配置但上游级联 CPA 已展开 levels 则保留，
    /// 否则保持空列表以忠实反映模型不支持多档等级。
    pub fn resolve_effective_levels(&self, config: &PluginConfig) -> (Vec<String>, Option<String>) {
        match self.control {
            ReasoningControl::Levels => {
                let levels = dedup_levels(&self.levels);
                let default_level = choose_default_level(&levels, self.default_level.as_deref());
                (levels, default_level)
            }
            ReasoningControl::Toggle => {
                if !config.toggle_levels.is_empty() {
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
                } else if !self.levels.is_empty() {
                    let levels = dedup_levels(&self.levels);
                    let default_level =
                        choose_default_level(&levels, self.default_level.as_deref());
                    (levels, default_level)
                } else {
                    (Vec::new(), None)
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
    pub max_output_tokens: Option<u64>,
    pub raw_meta: Option<Value>,
    pub extra_fields: Map<String, Value>,
}

impl UpstreamModelInfo {
    fn is_empty(&self) -> bool {
        self.thinking.is_none()
            && self.max_model_len.is_none()
            && self.max_output_tokens.is_none()
            && self.raw_meta.is_none()
            && self.extra_fields.is_empty()
    }
}

pub type UpstreamCatalog = HashMap<String, UpstreamModelInfo>;

struct CachedCatalog {
    config_path: PathBuf,
    config_mtime: Option<SystemTime>,
    fetched_at: Instant,
    ttl: Duration,
    catalog: UpstreamCatalog,
}

static CACHE: Mutex<Option<CachedCatalog>> = Mutex::new(None);
static COLD_FETCH_LOCK: Mutex<()> = Mutex::new(());
static BG_REFRESHING: AtomicBool = AtomicBool::new(false);

pub fn invalidate_cache() {
    if let Ok(mut guard) = CACHE.lock() {
        *guard = None;
    }
}

pub fn lookup_catalog<'a>(
    catalog: &'a UpstreamCatalog,
    key: &str,
) -> Option<&'a UpstreamModelInfo> {
    if let Some(exact) = catalog.get(key) {
        return Some(exact);
    }
    catalog
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ProbeKey {
    models_url: String,
    api_key: Option<String>,
    prefer_direct: bool,
    headers: Vec<(String, Vec<String>)>,
}

fn probe_key_for_provider(provider: &ResolvedUpstreamProvider) -> Option<ProbeKey> {
    if !provider.probe_upstream {
        return None;
    }
    let models_url = normalize_models_url(&provider.base_url);
    if models_url.is_empty() {
        return None;
    }
    let sanitized = abi::build_probe_headers(provider.api_key.as_deref(), &provider.headers, 0);
    let headers: Vec<(String, Vec<String>)> = sanitized.into_iter().collect();
    Some(ProbeKey {
        models_url,
        api_key: provider.api_key.clone(),
        prefer_direct: provider.is_direct_proxy(),
        headers,
    })
}

fn fetch_catalog_uncached(
    config_path: &Path,
    current_mtime: Option<SystemTime>,
    plugin_cfg: &PluginConfig,
    host_callback_id: Option<&str>,
    probe_depth: u8,
    previous_catalog: Option<&UpstreamCatalog>,
) -> Result<UpstreamCatalog, String> {
    let (cpa_cfg, loaded_mtime) = load_cpa_config(config_path)?;
    let providers = cpa_cfg.resolved_providers();
    let has_global_proxy = cpa_cfg.has_global_proxy();
    let timeout = Duration::from_millis(plugin_cfg.upstream_timeout_ms);

    // 按 (models_url, api_key, prefer_direct, headers) 去重探测目标，避免多渠道指向同一 CPA1 时重复请求。
    let mut unique_keys: Vec<ProbeKey> = Vec::new();
    let mut key_to_idx: HashMap<ProbeKey, usize> = HashMap::new();
    let mut provider_probe_idx: Vec<Option<usize>> = Vec::with_capacity(providers.len());
    let mut probe_names: Vec<String> = Vec::new();
    let mut probe_headers_maps: Vec<BTreeMap<String, String>> = Vec::new();

    for provider in &providers {
        if let Some(key) = probe_key_for_provider(provider) {
            if let Some(&idx) = key_to_idx.get(&key) {
                provider_probe_idx.push(Some(idx));
            } else {
                let idx = unique_keys.len();
                key_to_idx.insert(key.clone(), idx);
                unique_keys.push(key);
                probe_names.push(provider.name.clone());
                probe_headers_maps.push(provider.headers.clone());
                provider_probe_idx.push(Some(idx));
            }
        } else {
            provider_probe_idx.push(None);
        }
    }

    // 并发拉取所有去重后的上游 `/v1/models`，单个上游受 upstream_timeout_ms 限制。
    let probe_results: Vec<Result<UpstreamCatalog, ()>> = std::thread::scope(|scope| {
        let handles: Vec<_> = unique_keys
            .iter()
            .enumerate()
            .map(|(idx, key)| {
                let provider_name = &probe_names[idx];
                let extra_headers = &probe_headers_maps[idx];
                scope.spawn(move || {
                    let opts = HttpProbeOptions {
                        url: &key.models_url,
                        api_key: key.api_key.as_deref(),
                        extra_headers,
                        host_callback_id,
                        timeout,
                        probe_depth,
                        prefer_direct_plain_http: key.prefer_direct,
                        fallback_direct_on_error: has_global_proxy || key.prefer_direct,
                    };
                    match abi::host_http_get_with_options(&opts) {
                        Ok((status, body)) if (200..300).contains(&status) => {
                            match parse_upstream_models_json(&body) {
                                Ok(upstream_map) => Ok(upstream_map),
                                Err(e) => {
                                    abi::host_log(
                                        "warn",
                                        &format!(
                                            "failed to parse upstream models from {} ({}): {e}",
                                            provider_name, key.models_url
                                        ),
                                    );
                                    Err(())
                                }
                            }
                        }
                        Ok((status, _)) => {
                            abi::host_log(
                                "warn",
                                &format!(
                                    "upstream {} ({}) returned HTTP {status}",
                                    provider_name, key.models_url
                                ),
                            );
                            Err(())
                        }
                        Err(e) => {
                            abi::host_log(
                                "warn",
                                &format!(
                                    "failed to fetch upstream {} ({}): {e}",
                                    provider_name, key.models_url
                                ),
                            );
                            Err(())
                        }
                    }
                })
            })
            .collect();

        handles
            .into_iter()
            .map(|h| h.join().unwrap_or(Err(())))
            .collect()
    });

    let had_probe_failure = probe_results.iter().any(Result::is_err);
    let mut merged: UpstreamCatalog = HashMap::new();

    // 第一阶段：先合并各渠道显式配置映射（name / alias），优先级高于隐式原始上游 ID。
    for (provider, maybe_idx) in providers.iter().zip(provider_probe_idx.iter()) {
        if let Some(idx) = maybe_idx {
            if let Ok(upstream_map) = &probe_results[*idx] {
                merge_provider_configured_models(
                    &mut merged,
                    &provider.prefix,
                    &provider.models,
                    &provider.excluded_models,
                    upstream_map,
                );
            }
        }
    }

    // 第二阶段：合并各渠道其余原始上游 ID（非破坏性合并，避免无 thinking 的渠道覆盖已有 thinking 的渠道）。
    for (provider, maybe_idx) in providers.iter().zip(provider_probe_idx.iter()) {
        if let Some(idx) = maybe_idx {
            if let Ok(upstream_map) = &probe_results[*idx] {
                merge_provider_raw_models(
                    &mut merged,
                    &provider.prefix,
                    &provider.excluded_models,
                    upstream_map,
                );
            }
        }
    }

    // 第三阶段：应用 CPA config.yaml 中显式声明的 models[].thinking / max-context-length 覆盖。
    for provider in &providers {
        apply_configured_overrides(&mut merged, &provider.prefix, &provider.models);
    }

    // 若本次刷新存在上游失败且之前有可用缓存，用旧缓存补齐缺失条目，避免短暂抖动清空目录。
    if had_probe_failure {
        if let Some(prev) = previous_catalog {
            for (k, v) in prev {
                let entry = merged.entry(k.clone()).or_default();
                merge_model_info(entry, v.clone(), false);
            }
        }
    }

    if plugin_cfg.cache_ttl_seconds > 0 {
        let effective_ttl = if had_probe_failure {
            Duration::from_secs(
                plugin_cfg
                    .cache_ttl_seconds
                    .min(FAILED_FETCH_RETRY_TTL_SECONDS),
            )
        } else {
            Duration::from_secs(plugin_cfg.cache_ttl_seconds)
        };
        if let Ok(mut guard) = CACHE.lock() {
            *guard = Some(CachedCatalog {
                config_path: config_path.to_path_buf(),
                config_mtime: loaded_mtime.or(current_mtime),
                fetched_at: Instant::now(),
                ttl: effective_ttl,
                catalog: merged.clone(),
            });
        }
    }

    Ok(merged)
}

/// 自动读取 CPA 自身的 config.yaml，并发拉取所有已启用自定义上游（包括 openai-compatibility 以及带自定义 base-url
/// 的 codex/claude/xai/meta/gemini/interactions/vertex 渠道）的真实模型元数据，并合并 config.yaml 中显式配置。
/// 缓存到期时采用 stale-while-revalidate：立即返回现有缓存并在后台单飞线程异步刷新，避免卡住 /v1/models。
pub fn fetch_catalog(
    plugin_cfg: &PluginConfig,
    host_callback_id: Option<&str>,
    probe_depth: u8,
) -> Result<UpstreamCatalog, String> {
    let config_path = resolve_cpa_config_path(plugin_cfg.config_path.as_deref()).ok_or_else(
        || "unable to locate CPA config.yaml from process args or working directory".to_string(),
    )?;

    let current_mtime = fs::metadata(&config_path)
        .ok()
        .and_then(|m| m.modified().ok());

    if plugin_cfg.cache_ttl_seconds > 0 {
        let mut stale_snapshot: Option<UpstreamCatalog> = None;
        if let Ok(guard) = CACHE.lock() {
            if let Some(entry) = guard.as_ref() {
                if entry.config_path == config_path && entry.config_mtime == current_mtime {
                    if entry.fetched_at.elapsed() < entry.ttl {
                        return Ok(entry.catalog.clone());
                    }
                    if !entry.catalog.is_empty() {
                        stale_snapshot = Some(entry.catalog.clone());
                    }
                }
            }
        }
        if let Some(stale) = stale_snapshot {
            if BG_REFRESHING
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                let bg_path = config_path.clone();
                let bg_cfg = plugin_cfg.clone();
                let bg_prev = stale.clone();
                std::thread::spawn(move || {
                    struct ResetFlag;
                    impl Drop for ResetFlag {
                        fn drop(&mut self) {
                            BG_REFRESHING.store(false, Ordering::Release);
                        }
                    }
                    let _reset = ResetFlag;
                    let _ = fetch_catalog_uncached(
                        &bg_path,
                        current_mtime,
                        &bg_cfg,
                        None,
                        probe_depth,
                        Some(&bg_prev),
                    );
                });
            }
            return Ok(stale);
        }

        // 首次冷加载、上次失败重试或 config.yaml 刚被修改：加单飞锁避免多客户端并发触发重复探测。
        let _cold_guard = COLD_FETCH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(guard) = CACHE.lock() {
            if let Some(entry) = guard.as_ref() {
                if entry.config_path == config_path
                    && entry.config_mtime == current_mtime
                    && entry.fetched_at.elapsed() < entry.ttl
                {
                    return Ok(entry.catalog.clone());
                }
            }
        }
    }

    fetch_catalog_uncached(
        &config_path,
        current_mtime,
        plugin_cfg,
        host_callback_id,
        probe_depth,
        None,
    )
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

fn is_model_excluded(model_id: &str, patterns: &[String]) -> bool {
    if patterns.is_empty() {
        return false;
    }
    let candidate = model_id.trim().to_ascii_lowercase();
    for raw in patterns {
        let pat = raw.trim().to_ascii_lowercase();
        if pat.is_empty() {
            continue;
        }
        let starts_star = pat.starts_with('*');
        let ends_star = pat.ends_with('*');
        let matched = match (starts_star, ends_star) {
            (true, true) => {
                let inner = pat.trim_matches('*');
                inner.is_empty() || candidate.contains(inner)
            }
            (true, false) => candidate.ends_with(&pat[1..]),
            (false, true) => candidate.starts_with(&pat[..pat.len() - 1]),
            (false, false) => candidate == pat,
        };
        if matched {
            return true;
        }
    }
    false
}

fn merge_model_info(dst: &mut UpstreamModelInfo, src: UpstreamModelInfo, overwrite: bool) {
    if let Some(src_thinking) = src.thinking {
        if overwrite || dst.thinking.is_none() {
            dst.thinking = Some(src_thinking);
        }
    }
    if let Some(src_len) = src.max_model_len {
        if overwrite || dst.max_model_len.is_none() {
            dst.max_model_len = Some(src_len);
        }
    }
    if let Some(src_out) = src.max_output_tokens {
        if overwrite || dst.max_output_tokens.is_none() {
            dst.max_output_tokens = Some(src_out);
        }
    }
    if let Some(src_meta) = src.raw_meta {
        if overwrite || dst.raw_meta.is_none() {
            dst.raw_meta = Some(src_meta);
        }
    }
    for (k, v) in src.extra_fields {
        if overwrite || !dst.extra_fields.contains_key(&k) {
            dst.extra_fields.insert(k, v);
        }
    }
}

fn merge_provider_configured_models(
    merged: &mut UpstreamCatalog,
    prefix: &str,
    configured_models: &[CpaModelEntry],
    excluded_models: &[String],
    upstream_map: &UpstreamCatalog,
) {
    for model_cfg in configured_models {
        let name = model_cfg.name.trim();
        let alias = model_cfg.alias.trim();
        let public_id = if !alias.is_empty() { alias } else { name };
        if name.is_empty() || public_id.is_empty() {
            continue;
        }
        if is_model_excluded(name, excluded_models) || is_model_excluded(public_id, excluded_models)
        {
            continue;
        }
        if let Some(info) = lookup_catalog(upstream_map, name) {
            let key = apply_prefix(prefix, public_id);
            let entry = merged.entry(key).or_default();
            merge_model_info(entry, info.clone(), true);
        }
    }
}

fn merge_provider_raw_models(
    merged: &mut UpstreamCatalog,
    prefix: &str,
    excluded_models: &[String],
    upstream_map: &UpstreamCatalog,
) {
    for (upstream_id, info) in upstream_map {
        if is_model_excluded(upstream_id, excluded_models) {
            continue;
        }
        let key = apply_prefix(prefix, upstream_id);
        let entry = merged.entry(key).or_default();
        merge_model_info(entry, info.clone(), false);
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
            let mut configured = thinking_from_cpa_config(thinking_cfg);
            // 保留上游已探测到的开关辅助元数据（enabled_by_default / toggle_parameter），只以配置项覆盖控制方式与档位。
            if let Some(existing) = entry.thinking.as_ref() {
                if configured.thinking_enabled_by_default.is_none() {
                    configured.thinking_enabled_by_default = existing.thinking_enabled_by_default;
                }
                if configured.thinking_toggle_parameter.is_none() {
                    configured.thinking_toggle_parameter =
                        existing.thinking_toggle_parameter.clone();
                }
            }
            entry.thinking = Some(configured);
        }
        if model_cfg.max_context_length > 0 {
            entry.max_model_len = Some(model_cfg.max_context_length);
        }
    }
}

fn thinking_from_cpa_config(cfg: &CpaThinkingConfig) -> UpstreamThinking {
    let mut levels = dedup_levels(&cfg.levels);
    if cfg.zero_allowed && !levels.is_empty() && !levels.iter().any(|l| l == "none") {
        levels.insert(0, "none".to_string());
    }
    let modes = dedup_levels(&cfg.modes);
    let control = if levels.is_empty() {
        ReasoningControl::None
    } else {
        ReasoningControl::Levels
    };
    let default_level = choose_default_level(&levels, None);
    UpstreamThinking {
        control,
        levels,
        modes,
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
            .or_else(|| {
                obj.get("name")
                    .and_then(Value::as_str)
                    .map(|n| n.strip_prefix("models/").unwrap_or(n))
            })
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
    let max_output_tokens = extract_max_output_tokens(obj);
    let raw_meta = obj.get("meta").cloned();
    let extra_fields = extract_passthrough_fields(obj);

    UpstreamModelInfo {
        thinking,
        max_model_len,
        max_output_tokens,
        raw_meta,
        extra_fields,
    }
}

fn extract_max_output_tokens(obj: &Map<String, Value>) -> Option<u64> {
    for key in [
        "max_output_tokens",
        "max_completion_tokens",
        "output_token_limit",
        "outputTokenLimit",
        "max_tokens",
    ] {
        if let Some(n) = obj.get(key).and_then(as_positive_u64) {
            return Some(n);
        }
    }

    if let Some(meta) = obj.get("meta").and_then(Value::as_object) {
        if let Some(ls) = meta.get("llamaswap").and_then(Value::as_object) {
            for key in ["max_output_tokens", "max_completion_tokens", "max_tokens"] {
                if let Some(n) = ls.get(key).and_then(as_positive_u64) {
                    return Some(n);
                }
            }
        }
    }

    if let Some(mc) = obj
        .get("metadata")
        .and_then(|m| m.get("muse-code"))
        .and_then(Value::as_object)
    {
        if let Some(n) = mc
            .get("limit")
            .and_then(|l| l.get("output"))
            .and_then(as_positive_u64)
        {
            return Some(n);
        }
    }

    None
}

fn extract_max_model_len(obj: &Map<String, Value>) -> Option<u64> {
    for key in [
        "max_model_len",
        "context_length",
        "max_context_length",
        "max_context_window",
        "context_window",
        "input_token_limit",
        "max_input_tokens",
        "inputTokenLimit",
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

    if let Some(mc) = obj
        .get("metadata")
        .and_then(|m| m.get("muse-code"))
        .and_then(Value::as_object)
    {
        if let Some(n) = mc
            .get("limit")
            .and_then(|l| l.get("context"))
            .and_then(as_positive_u64)
        {
            return Some(n);
        }
    }

    None
}

fn as_positive_u64(v: &Value) -> Option<u64> {
    v.as_u64().filter(|&n| n > 0)
}

/// 保留上游（如 vLLM / llama-swap / SGLang / CPA1）在 /v1/models 中返回的扩展字段，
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
            "metadata"
                if v.get("muse-code")
                    .and_then(Value::as_object)
                    .is_some() =>
            {
                continue;
            }
            _ => {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    out
}

fn extract_llamaswap_thinking(obj: &Map<String, Value>) -> Option<UpstreamThinking> {
    let llamaswap = obj
        .get("meta")
        .and_then(|m| m.get("llamaswap"))
        .and_then(Value::as_object)?;

    let control_str = llamaswap
        .get("reasoning_control")
        .and_then(Value::as_str);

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

    let control = control_str
        .and_then(ReasoningControl::from_str_opt)
        .unwrap_or_else(|| {
            if !levels.is_empty() {
                ReasoningControl::Levels
            } else {
                ReasoningControl::Unknown
            }
        });

    Some(UpstreamThinking {
        control,
        levels,
        modes: Vec::new(),
        default_level,
        thinking_enabled_by_default,
        thinking_toggle_parameter,
    })
}

fn extract_model_thinking(obj: &Map<String, Value>) -> Option<UpstreamThinking> {
    let llamaswap = extract_llamaswap_thinking(obj);

    // 1. 优先解析 CPA / OpenAI 扩展格式 `thinking`：
    // 在 vLLM -> CPA1 -> CPA2 级联中，CPA1 已融合上游元数据与 CPA1 自身显式配置并输出权威 `thinking` 对象，
    // 因此先采信 `thinking`（完整保留 control=levels/toggle/none/unknown），再用 meta.llamaswap 补齐缺失的辅助字段。
    if let Some(thinking) = obj.get("thinking").and_then(Value::as_object) {
        let mut levels = extract_string_array(thinking.get("levels"));
        let modes = extract_string_array(thinking.get("modes"));
        let zero_allowed = thinking
            .get("zero_allowed")
            .or_else(|| thinking.get("zero-allowed"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let default_level = thinking
            .get("default_level")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());

        let control = thinking
            .get("control")
            .and_then(Value::as_str)
            .and_then(ReasoningControl::from_str_opt)
            .unwrap_or_else(|| {
                if !levels.is_empty() {
                    ReasoningControl::Levels
                } else {
                    ReasoningControl::None
                }
            });

        if zero_allowed
            && control == ReasoningControl::Levels
            && !levels.is_empty()
            && !levels.iter().any(|l| l == "none")
        {
            levels.insert(0, "none".to_string());
        }

        let enabled_by_default = thinking
            .get("enabled_by_default")
            .and_then(Value::as_bool)
            .or_else(|| {
                llamaswap
                    .as_ref()
                    .and_then(|ls| ls.thinking_enabled_by_default)
            });
        let toggle_parameter = thinking
            .get("toggle_parameter")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .or_else(|| {
                llamaswap
                    .as_ref()
                    .and_then(|ls| ls.thinking_toggle_parameter.clone())
            });

        return Some(UpstreamThinking {
            control,
            levels,
            modes,
            default_level,
            thinking_enabled_by_default: enabled_by_default,
            thinking_toggle_parameter: toggle_parameter,
        });
    }

    // 2. llama-swap / vLLM 原生格式：meta.llamaswap
    if let Some(ls) = llamaswap {
        return Some(ls);
    }

    // 3. OpenAI 兼容扩展格式：`effort` 或 `reasoning` 对象（如 DeepSeek API 返回的
    //    `effort: { default_level: "high", supported_levels: ["low", "high", "max"] }`）
    for key in ["effort", "reasoning"] {
        if let Some(eff_obj) = obj.get(key).and_then(Value::as_object) {
            let levels_val = eff_obj
                .get("supported_levels")
                .or_else(|| eff_obj.get("levels"))
                .or_else(|| eff_obj.get("supported_efforts"));
            if levels_val.is_some() {
                let raw_levels = extract_string_array(levels_val);
                let mut levels = Vec::with_capacity(raw_levels.len());
                let mut modes = extract_string_array(eff_obj.get("modes"));
                for lvl in raw_levels {
                    if lvl == "ultra" || lvl == "persistent" {
                        if !modes.contains(&lvl) {
                            modes.push(lvl);
                        }
                    } else if !levels.contains(&lvl) {
                        levels.push(lvl);
                    }
                }
                let default_level = eff_obj
                    .get("default_level")
                    .or_else(|| eff_obj.get("default"))
                    .or_else(|| eff_obj.get("default_effort"))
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
                    modes,
                    default_level,
                    thinking_enabled_by_default: None,
                    thinking_toggle_parameter: None,
                });
            }
        }
    }

    // 4. 顶层 vLLM / 网关扩展字段：supported_reasoning_efforts + default_reasoning_effort（含可选 reasoning_control）
    if obj.contains_key("supported_reasoning_efforts") || obj.contains_key("reasoning_control") {
        let mut levels = Vec::new();
        let mut modes = extract_string_array(
            obj.get("supported_reasoning_modes")
                .or_else(|| obj.get("reasoning_modes")),
        );
        if let Some(raw_efforts) = obj
            .get("supported_reasoning_efforts")
            .and_then(Value::as_array)
        {
            for entry in raw_efforts {
                if let Some(effort) = entry
                    .as_str()
                    .or_else(|| entry.get("effort").and_then(Value::as_str))
                    .or_else(|| entry.get("value").and_then(Value::as_str))
                {
                    let normalized = effort.trim().to_ascii_lowercase();
                    if normalized.is_empty() {
                        continue;
                    }
                    if normalized == "ultra" || normalized == "persistent" {
                        if !modes.contains(&normalized) {
                            modes.push(normalized);
                        }
                    } else if !levels.contains(&normalized) {
                        levels.push(normalized);
                    }
                }
            }
        }
        let default_level = obj
            .get("default_reasoning_effort")
            .or_else(|| obj.get("default_reasoning_level"))
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let thinking_enabled_by_default = obj
            .get("thinking_enabled_by_default")
            .and_then(Value::as_bool);
        let thinking_toggle_parameter = obj
            .get("thinking_toggle_parameter")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let control = obj
            .get("reasoning_control")
            .and_then(Value::as_str)
            .and_then(ReasoningControl::from_str_opt)
            .unwrap_or_else(|| {
                if !levels.is_empty() {
                    ReasoningControl::Levels
                } else {
                    ReasoningControl::None
                }
            });
        return Some(UpstreamThinking {
            control,
            levels,
            modes,
            default_level,
            thinking_enabled_by_default,
            thinking_toggle_parameter,
        });
    }

    // 5. Codex 格式：supported_reasoning_levels（支持对象数组与字符串数组）
    if let Some(raw_levels) = obj
        .get("supported_reasoning_levels")
        .and_then(Value::as_array)
    {
        let mut levels = Vec::new();
        let mut modes = Vec::new();
        for entry in raw_levels {
            if let Some(effort) = entry
                .as_str()
                .or_else(|| entry.get("effort").and_then(Value::as_str))
                .or_else(|| entry.get("value").and_then(Value::as_str))
            {
                let normalized = effort.trim().to_ascii_lowercase();
                if normalized.is_empty() {
                    continue;
                }
                if normalized == "ultra" || normalized == "persistent" {
                    if !modes.contains(&normalized) {
                        modes.push(normalized);
                    }
                } else if !levels.contains(&normalized) {
                    levels.push(normalized);
                }
            }
        }
        let default_level = obj
            .get("default_reasoning_level")
            .or_else(|| obj.get("default_reasoning_effort"))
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
            modes,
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
                if !normalized.is_empty() && !levels.contains(&normalized) {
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
            modes: Vec::new(),
            default_level: None,
            thinking_enabled_by_default: None,
            thinking_toggle_parameter: None,
        });
    }

    // 5. Muse Code 格式：metadata.muse-code
    if let Some(mc) = obj
        .get("metadata")
        .and_then(|m| m.get("muse-code"))
        .and_then(Value::as_object)
    {
        let mut levels = Vec::new();
        if let Some(variants) = mc.get("variants").and_then(Value::as_object) {
            for (k, v) in variants {
                let effort = v
                    .get("reasoningEffort")
                    .and_then(Value::as_str)
                    .unwrap_or(k.as_str())
                    .trim()
                    .to_ascii_lowercase();
                if !effort.is_empty() && !levels.contains(&effort) {
                    levels.push(effort);
                }
            }
        }
        let default_level = mc
            .get("options")
            .and_then(|o| o.get("reasoningEffort"))
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let reasoning_flag = mc.get("reasoning").and_then(Value::as_bool);
        if !levels.is_empty() {
            return Some(UpstreamThinking {
                control: ReasoningControl::Levels,
                levels,
                modes: Vec::new(),
                default_level,
                thinking_enabled_by_default: None,
                thinking_toggle_parameter: None,
            });
        } else if reasoning_flag == Some(false) {
            return Some(UpstreamThinking {
                control: ReasoningControl::None,
                levels: Vec::new(),
                modes: Vec::new(),
                default_level: None,
                thinking_enabled_by_default: None,
                thinking_toggle_parameter: None,
            });
        }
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
        .find(|l| l.as_str() != "none" && l.as_str() != "off")
        .cloned()
        .or_else(|| levels.first().cloned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_cpa1_resolved_thinking_over_raw_llamaswap_and_preserves_control() {
        let body = br#"{
            "object": "list",
            "data": [
                {
                    "id": "Qwen4-35B-A3B-A6000",
                    "max_model_len": 1048576,
                    "meta": {
                        "llamaswap": {
                            "default_reasoning_effort": "high",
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
                    "max_model_len": 262144,
                    "thinking": {
                        "control": "toggle",
                        "enabled_by_default": false,
                        "levels": [],
                        "toggle_parameter": "chat_template_kwargs.enable_thinking"
                    }
                },
                {
                    "id": "gemma-toggle-expanded",
                    "thinking": {
                        "control": "toggle",
                        "default_level": "none",
                        "enabled_by_default": false,
                        "levels": ["none", "high"]
                    }
                }
            ]
        }"#;

        let catalog = parse_upstream_models_json(body).expect("parse cascade json");
        let qwen4 = catalog.get("Qwen4-35B-A3B-A6000").unwrap();
        let t = qwen4.thinking.as_ref().unwrap();
        assert_eq!(t.control, ReasoningControl::Levels);
        assert_eq!(t.levels, vec!["high", "none", "low", "xhigh"]);
        assert_eq!(t.default_level.as_deref(), Some("high"));
        assert_eq!(t.thinking_enabled_by_default, Some(true));
        assert_eq!(
            t.thinking_toggle_parameter.as_deref(),
            Some("chat_template_kwargs.enable_thinking")
        );

        let gemma = catalog.get("gemma-4-12B-it").unwrap();
        let gt = gemma.thinking.as_ref().unwrap();
        assert_eq!(gt.control, ReasoningControl::Toggle);
        assert!(gt.levels.is_empty());
        assert_eq!(gt.thinking_enabled_by_default, Some(false));

        let expanded = catalog.get("gemma-toggle-expanded").unwrap();
        let et = expanded.thinking.as_ref().unwrap();
        assert_eq!(et.control, ReasoningControl::Toggle);
        let (eff_levels, eff_default) = et.resolve_effective_levels(&PluginConfig::default());
        assert_eq!(eff_levels, vec!["none", "high"]);
        assert_eq!(eff_default.as_deref(), Some("none"));
    }

    #[test]
    fn parses_top_level_supported_reasoning_efforts_and_default() {
        let body = br#"{
            "object": "list",
            "data": [
                {
                    "id": "Qwen4-35B-A3B",
                    "object": "model",
                    "owned_by": "vllm",
                    "max_model_len": 1048576,
                    "supported_reasoning_efforts": ["none", "low", "high", "xhigh"],
                    "default_reasoning_effort": "high"
                }
            ]
        }"#;

        let catalog = parse_upstream_models_json(body).expect("parse top-level reasoning efforts");
        let qwen = catalog.get("Qwen4-35B-A3B").unwrap();
        assert_eq!(qwen.max_model_len, Some(1_048_576));
        let t = qwen.thinking.as_ref().unwrap();
        assert_eq!(t.control, ReasoningControl::Levels);
        assert_eq!(t.levels, vec!["none", "low", "high", "xhigh"]);
        assert_eq!(t.default_level.as_deref(), Some("high"));
    }

    #[test]
    fn parses_effort_object_and_max_output_tokens() {
        let body = br#"{
            "object": "list",
            "data": [
                {
                    "id": "deepseek-flash",
                    "object": "model",
                    "context_window": 1048576,
                    "max_output_tokens": 393216,
                    "effort": {
                        "default_level": "high",
                        "supported_levels": ["low", "high", "max"]
                    }
                }
            ]
        }"#;

        let catalog = parse_upstream_models_json(body).expect("parse effort schema");
        let ds = catalog.get("deepseek-flash").unwrap();
        assert_eq!(ds.max_model_len, Some(1_048_576));
        assert_eq!(ds.max_output_tokens, Some(393_216));
        let t = ds.thinking.as_ref().unwrap();
        assert_eq!(t.control, ReasoningControl::Levels);
        assert_eq!(t.levels, vec!["low", "high", "max"]);
        assert_eq!(t.default_level.as_deref(), Some("high"));
    }

    #[test]
    fn wildcard_exclusions_match_cpa_rules() {
        let pats = vec![
            "exact-model".into(),
            "gemini-2.5-*".into(),
            "*-preview".into(),
            "*flash*".into(),
        ];
        assert!(is_model_excluded("exact-model", &pats));
        assert!(is_model_excluded("gemini-2.5-pro", &pats));
        assert!(is_model_excluded("gpt-5-preview", &pats));
        assert!(is_model_excluded("Qwen3.8-Flash-Next", &pats));
        assert!(!is_model_excluded("Qwen3.8-27B", &pats));
    }
}
