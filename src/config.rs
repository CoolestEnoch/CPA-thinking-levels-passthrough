use serde::Deserialize;

pub const DEFAULT_CACHE_TTL_SECONDS: u64 = 120;
pub const DEFAULT_UPSTREAM_TIMEOUT_MS: u64 = 8_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginConfig {
    pub config_path: Option<String>,
    pub cache_ttl_seconds: u64,
    pub upstream_timeout_ms: u64,
    pub toggle_levels: Vec<String>,
    pub passthrough_meta: bool,
}

impl Default for PluginConfig {
    fn default() -> Self {
        Self {
            config_path: None,
            cache_ttl_seconds: DEFAULT_CACHE_TTL_SECONDS,
            upstream_timeout_ms: DEFAULT_UPSTREAM_TIMEOUT_MS,
            toggle_levels: Vec::new(),
            passthrough_meta: true,
        }
    }
}

#[derive(Debug, Deserialize, Default)]
struct RawPluginConfig {
    #[serde(default)]
    config_path: Option<String>,
    #[serde(default)]
    cache_ttl_seconds: Option<u64>,
    #[serde(default)]
    upstream_timeout_ms: Option<u64>,
    #[serde(default)]
    toggle_levels: Option<Vec<String>>,
    #[serde(default)]
    passthrough_meta: Option<bool>,
}

impl PluginConfig {
    pub fn from_yaml_bytes(yaml_bytes: &[u8]) -> Result<Self, String> {
        if yaml_bytes.is_empty() {
            return Ok(Self::default());
        }
        let raw: RawPluginConfig = serde_yaml_ng::from_slice(yaml_bytes)
            .map_err(|e| format!("failed to parse plugin config_yaml: {e}"))?;

        let config_path = raw
            .config_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        let toggle_levels = raw
            .toggle_levels
            .unwrap_or_default()
            .into_iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();

        Ok(Self {
            config_path,
            cache_ttl_seconds: raw.cache_ttl_seconds.unwrap_or(DEFAULT_CACHE_TTL_SECONDS),
            upstream_timeout_ms: raw
                .upstream_timeout_ms
                .unwrap_or(DEFAULT_UPSTREAM_TIMEOUT_MS)
                .clamp(500, 60_000),
            toggle_levels,
            passthrough_meta: raw.passthrough_meta.unwrap_or(true),
        })
    }
}

pub fn normalize_models_url(raw_url: &str) -> String {
    let trimmed = raw_url
        .trim()
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_end_matches('/');

    if trimmed.is_empty() {
        return String::new();
    }

    if trimmed.ends_with("/models") {
        return trimmed.to_string();
    }

    // 去掉可能被误写进 base-url 的具体推理端点后缀，还原到对应的 /v1/models。
    let mut base = trimmed;
    for suffix in [
        "/chat/completions",
        "/completions",
        "/responses",
        "/messages",
        "/embeddings",
    ] {
        if let Some(stripped) = base.strip_suffix(suffix) {
            base = stripped.trim_end_matches('/');
            break;
        }
    }

    if let Some(stripped) = base.strip_suffix("/backend-api/codex") {
        let root = stripped.trim_end_matches('/');
        if !root.is_empty() {
            return format!("{root}/v1/models");
        }
    }

    if let Some(stripped) = base.strip_suffix("/v1beta") {
        let root = stripped.trim_end_matches('/');
        if !root.is_empty() {
            return format!("{root}/v1/models");
        }
    }

    if base.ends_with("/models") {
        base.to_string()
    } else if base.ends_with("/v1") {
        format!("{base}/models")
    } else {
        format!("{base}/v1/models")
    }
}

/// 判断 base-url 是否指向公开官方厂商域名；用于避免对官方静态渠道（非自建 CPA/vLLM 中继）做无效 /v1/models 探测。
pub fn is_official_vendor_base_url(raw_url: &str) -> bool {
    let trimmed = raw_url.trim();
    let after_scheme = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    let authority = after_scheme.split('/').next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    }
    .trim()
    .to_ascii_lowercase();

    matches!(
        host.as_str(),
        "api.openai.com"
            | "chatgpt.com"
            | "chat.openai.com"
            | "api.anthropic.com"
            | "generativelanguage.googleapis.com"
            | "aiplatform.googleapis.com"
            | "api.x.ai"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_upstream_urls() {
        assert_eq!(
            normalize_models_url("http://10.21.22.120:13423"),
            "http://10.21.22.120:13423/v1/models"
        );
        assert_eq!(
            normalize_models_url("http://10.21.22.120:13423/"),
            "http://10.21.22.120:13423/v1/models"
        );
        assert_eq!(
            normalize_models_url("http://10.21.22.120:13423/v1"),
            "http://10.21.22.120:13423/v1/models"
        );
        assert_eq!(
            normalize_models_url("http://10.21.22.120:13423/v1/models"),
            "http://10.21.22.120:13423/v1/models"
        );
        assert_eq!(
            normalize_models_url("http://10.21.22.120:8317/v1/responses"),
            "http://10.21.22.120:8317/v1/models"
        );
        assert_eq!(
            normalize_models_url("http://10.21.22.120:8317/v1/chat/completions"),
            "http://10.21.22.120:8317/v1/models"
        );
        assert_eq!(
            normalize_models_url("http://10.21.22.120:8317/v1/messages"),
            "http://10.21.22.120:8317/v1/models"
        );
        assert_eq!(
            normalize_models_url("http://10.21.22.120:8317/backend-api/codex"),
            "http://10.21.22.120:8317/v1/models"
        );
        assert_eq!(
            normalize_models_url("http://10.21.22.120:8317/v1beta"),
            "http://10.21.22.120:8317/v1/models"
        );
        assert_eq!(
            normalize_models_url("http://10.21.22.120:8317/v1/models?client_version=cpa"),
            "http://10.21.22.120:8317/v1/models"
        );
    }

    #[test]
    fn identifies_official_vendor_hosts() {
        assert!(is_official_vendor_base_url("https://api.openai.com/v1"));
        assert!(is_official_vendor_base_url("https://api.anthropic.com"));
        assert!(is_official_vendor_base_url("https://generativelanguage.googleapis.com/v1beta"));
        assert!(!is_official_vendor_base_url("http://10.21.22.120:8317/v1"));
        assert!(!is_official_vendor_base_url("https://cpa1.internal.example/v1"));
    }

    #[test]
    fn parses_minimal_zero_upstream_yaml_config() {
        let yaml = br#"
enabled: true
priority: 10
cache_ttl_seconds: 15
toggle_levels: ["none", "High"]
passthrough_meta: false
"#;
        let cfg = PluginConfig::from_yaml_bytes(yaml).expect("valid yaml");
        assert_eq!(cfg.config_path, None);
        assert_eq!(cfg.cache_ttl_seconds, 15);
        assert_eq!(cfg.upstream_timeout_ms, DEFAULT_UPSTREAM_TIMEOUT_MS);
        assert_eq!(cfg.toggle_levels, vec!["none", "high"]);
        assert!(!cfg.passthrough_meta);
    }
}
