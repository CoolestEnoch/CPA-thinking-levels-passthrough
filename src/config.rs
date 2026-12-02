use serde::Deserialize;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginConfig {
    pub config_path: Option<String>,
    pub cache_ttl_seconds: u64,
    pub toggle_levels: Vec<String>,
    pub passthrough_meta: bool,
}

impl Default for PluginConfig {
    fn default() -> Self {
        Self {
            config_path: None,
            cache_ttl_seconds: 30,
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
            cache_ttl_seconds: raw.cache_ttl_seconds.unwrap_or(30),
            toggle_levels,
            passthrough_meta: raw.passthrough_meta.unwrap_or(true),
        })
    }
}

pub fn normalize_models_url(raw_url: &str) -> String {
    let trimmed = raw_url.trim().trim_end_matches('/');
    if trimmed.ends_with("/models") {
        trimmed.to_string()
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/models")
    } else {
        format!("{trimmed}/v1/models")
    }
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
        assert_eq!(cfg.toggle_levels, vec!["none", "high"]);
        assert!(!cfg.passthrough_meta);
    }
}
