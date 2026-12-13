use crate::config::is_official_vendor_base_url;
use serde::{Deserialize, Deserializer};
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

fn null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// CPA v8 中顶层 `api-keys` 是按渠道分组的映射，而旧版配置（v7）里顶层 `api-keys` 是客户端访问密钥的字符串列表。
/// 这里同时兼容两种格式，避免旧版配置文件导致解析失败。
fn deserialize_api_keys_block<'de, D>(deserializer: D) -> Result<CpaApiKeysBlock, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Option::<serde_yaml_ng::Value>::deserialize(deserializer)?;
    match val {
        Some(serde_yaml_ng::Value::Mapping(map)) => {
            serde_yaml_ng::from_value(serde_yaml_ng::Value::Mapping(map))
                .map_err(serde::de::Error::custom)
        }
        _ => Ok(CpaApiKeysBlock::default()),
    }
}

#[derive(Debug, Deserialize, Default)]
pub struct CpaRequestsBlock {
    #[serde(rename = "proxy-url", default, deserialize_with = "null_default")]
    pub proxy_url: String,
}

#[derive(Debug, Deserialize, Default)]
pub struct CpaConfig {
    #[serde(rename = "proxy-url", default, deserialize_with = "null_default")]
    pub legacy_proxy_url: String,
    #[serde(default, deserialize_with = "null_default")]
    pub requests: CpaRequestsBlock,
    #[serde(
        rename = "api-keys",
        default,
        deserialize_with = "deserialize_api_keys_block"
    )]
    pub api_keys: CpaApiKeysBlock,
    #[serde(
        rename = "openai-compatibility",
        default,
        deserialize_with = "null_default"
    )]
    pub openai_compatibility: Vec<OpenAICompatProvider>,
    #[serde(rename = "claude-api-key", default, deserialize_with = "null_default")]
    pub claude_api_key: Vec<GenericApiKeyProvider>,
    #[serde(rename = "codex-api-key", default, deserialize_with = "null_default")]
    pub codex_api_key: Vec<GenericApiKeyProvider>,
    #[serde(rename = "xai-api-key", default, deserialize_with = "null_default")]
    pub xai_api_key: Vec<GenericApiKeyProvider>,
    #[serde(rename = "meta-api-key", default, deserialize_with = "null_default")]
    pub meta_api_key: Vec<GenericApiKeyProvider>,
    #[serde(rename = "gemini-api-key", default, deserialize_with = "null_default")]
    pub gemini_api_key: Vec<GenericApiKeyProvider>,
    #[serde(
        rename = "interactions-api-key",
        default,
        deserialize_with = "null_default"
    )]
    pub interactions_api_key: Vec<GenericApiKeyProvider>,
    #[serde(rename = "vertex-api-key", default, deserialize_with = "null_default")]
    pub vertex_api_key: Vec<GenericApiKeyProvider>,
}

#[derive(Debug, Deserialize, Default)]
pub struct CpaApiKeysBlock {
    #[serde(
        rename = "openai-compatibility",
        default,
        deserialize_with = "null_default"
    )]
    pub openai_compatibility: Vec<OpenAICompatProvider>,
    #[serde(
        rename = "claude",
        alias = "claude-api-key",
        default,
        deserialize_with = "null_default"
    )]
    pub claude: Vec<GenericApiKeyProvider>,
    #[serde(
        rename = "codex",
        alias = "codex-api-key",
        default,
        deserialize_with = "null_default"
    )]
    pub codex: Vec<GenericApiKeyProvider>,
    #[serde(
        rename = "xai",
        alias = "xai-api-key",
        default,
        deserialize_with = "null_default"
    )]
    pub xai: Vec<GenericApiKeyProvider>,
    #[serde(
        rename = "meta",
        alias = "meta-api-key",
        default,
        deserialize_with = "null_default"
    )]
    pub meta: Vec<GenericApiKeyProvider>,
    #[serde(
        rename = "gemini",
        alias = "gemini-api-key",
        default,
        deserialize_with = "null_default"
    )]
    pub gemini: Vec<GenericApiKeyProvider>,
    #[serde(
        rename = "interactions",
        alias = "interactions-api-key",
        default,
        deserialize_with = "null_default"
    )]
    pub interactions: Vec<GenericApiKeyProvider>,
    #[serde(
        rename = "vertex",
        alias = "vertex-api-key",
        default,
        deserialize_with = "null_default"
    )]
    pub vertex: Vec<GenericApiKeyProvider>,
}

#[derive(Debug, Deserialize, Default, Clone)]
pub struct OpenAICompatProvider {
    #[serde(default, deserialize_with = "null_default")]
    pub name: String,
    #[serde(default, deserialize_with = "null_default")]
    pub disabled: bool,
    #[serde(default, deserialize_with = "null_default")]
    pub prefix: String,
    #[serde(rename = "base-url", default, deserialize_with = "null_default")]
    pub base_url: String,
    #[serde(rename = "proxy-url", default, deserialize_with = "null_default")]
    pub proxy_url: String,
    #[serde(
        rename = "api-key-entries",
        default,
        deserialize_with = "null_default"
    )]
    pub api_key_entries: Vec<OpenAICompatApiKeyEntry>,
    #[serde(default, deserialize_with = "null_default")]
    pub keys: Vec<OpenAICompatApiKeyEntry>,
    #[serde(default, deserialize_with = "null_default")]
    pub headers: BTreeMap<String, String>,
    #[serde(default, deserialize_with = "null_default")]
    pub models: Vec<CpaModelEntry>,
    #[serde(
        rename = "excluded-models",
        default,
        deserialize_with = "null_default"
    )]
    pub excluded_models: Vec<String>,
}

impl OpenAICompatProvider {
    pub fn preferred_key_entry(&self) -> Option<&OpenAICompatApiKeyEntry> {
        let mut iter = self
            .keys
            .iter()
            .chain(self.api_key_entries.iter())
            .filter(|e| !e.disabled);
        let first_positive = iter
            .clone()
            .find(|e| !e.api_key.trim().is_empty() && e.weight.map_or(true, |w| w > 0));
        first_positive.or_else(|| iter.find(|e| !e.api_key.trim().is_empty()))
    }

    pub fn first_api_key(&self) -> Option<&str> {
        self.preferred_key_entry().map(|e| e.api_key.trim())
    }

    pub fn effective_proxy_url(&self) -> &str {
        if let Some(entry) = self.preferred_key_entry() {
            let per_key = entry.proxy_url.trim();
            if !per_key.is_empty() {
                return per_key;
            }
        }
        self.proxy_url.trim()
    }
}

#[derive(Debug, Deserialize, Default, Clone)]
pub struct OpenAICompatApiKeyEntry {
    #[serde(rename = "api-key", default, deserialize_with = "null_default")]
    pub api_key: String,
    #[serde(default)]
    pub weight: Option<i64>,
    #[serde(default, deserialize_with = "null_default")]
    pub disabled: bool,
    #[serde(rename = "proxy-url", default, deserialize_with = "null_default")]
    pub proxy_url: String,
}

#[derive(Debug, Deserialize, Default, Clone)]
pub struct GenericApiKeyEntry {
    #[serde(rename = "api-key", default, deserialize_with = "null_default")]
    pub api_key: String,
    #[serde(default)]
    pub weight: Option<i64>,
    #[serde(default, deserialize_with = "null_default")]
    pub disabled: bool,
    #[serde(default, deserialize_with = "null_default")]
    pub prefix: String,
    #[serde(rename = "proxy-url", default, deserialize_with = "null_default")]
    pub proxy_url: String,
    #[serde(default, deserialize_with = "null_default")]
    pub headers: BTreeMap<String, String>,
    #[serde(default, deserialize_with = "null_default")]
    pub models: Vec<CpaModelEntry>,
    #[serde(
        rename = "excluded-models",
        default,
        deserialize_with = "null_default"
    )]
    pub excluded_models: Vec<String>,
}

#[derive(Debug, Deserialize, Default, Clone)]
pub struct GenericApiKeyProvider {
    #[serde(default, deserialize_with = "null_default")]
    pub name: String,
    #[serde(default, deserialize_with = "null_default")]
    pub disabled: bool,
    #[serde(rename = "api-key", default, deserialize_with = "null_default")]
    pub api_key: String,
    #[serde(default)]
    pub weight: Option<i64>,
    #[serde(rename = "base-url", default, deserialize_with = "null_default")]
    pub base_url: String,
    #[serde(rename = "proxy-url", default, deserialize_with = "null_default")]
    pub proxy_url: String,
    #[serde(default, deserialize_with = "null_default")]
    pub prefix: String,
    #[serde(default, deserialize_with = "null_default")]
    pub headers: BTreeMap<String, String>,
    #[serde(default, deserialize_with = "null_default")]
    pub models: Vec<CpaModelEntry>,
    #[serde(
        rename = "excluded-models",
        default,
        deserialize_with = "null_default"
    )]
    pub excluded_models: Vec<String>,
    #[serde(default, deserialize_with = "null_default")]
    pub keys: Vec<GenericApiKeyEntry>,
}

#[derive(Debug, Deserialize, Default, Clone)]
pub struct CpaModelEntry {
    #[serde(default, deserialize_with = "null_default")]
    pub name: String,
    #[serde(default, deserialize_with = "null_default")]
    pub alias: String,
    #[serde(
        rename = "max-context-length",
        default,
        deserialize_with = "null_default"
    )]
    pub max_context_length: u64,
    #[serde(default)]
    pub thinking: Option<CpaThinkingConfig>,
}

#[derive(Debug, Deserialize, Default, Clone)]
pub struct CpaThinkingConfig {
    #[serde(default, deserialize_with = "null_default")]
    pub levels: Vec<String>,
    #[serde(default, deserialize_with = "null_default")]
    pub modes: Vec<String>,
    #[serde(
        rename = "zero-allowed",
        alias = "zero_allowed",
        default,
        deserialize_with = "null_default"
    )]
    pub zero_allowed: bool,
}

#[derive(Debug, Clone)]
pub struct ResolvedUpstreamProvider {
    pub name: String,
    pub family: &'static str,
    pub base_url: String,
    pub api_key: Option<String>,
    pub prefix: String,
    pub proxy_url: String,
    pub headers: BTreeMap<String, String>,
    pub models: Vec<CpaModelEntry>,
    pub excluded_models: Vec<String>,
    /// 是否应向上游发起 `/v1/models` 探测。
    pub probe_upstream: bool,
}

impl ResolvedUpstreamProvider {
    pub fn is_direct_proxy(&self) -> bool {
        let p = self.proxy_url.trim();
        p.eq_ignore_ascii_case("direct") || p.eq_ignore_ascii_case("none")
    }
}

impl CpaConfig {
    pub fn global_proxy_url(&self) -> Option<&str> {
        let v8 = self.requests.proxy_url.trim();
        if !v8.is_empty() {
            return Some(v8);
        }
        let legacy = self.legacy_proxy_url.trim();
        if !legacy.is_empty() {
            return Some(legacy);
        }
        None
    }

    pub fn has_global_proxy(&self) -> bool {
        if let Some(p) = self.global_proxy_url() {
            if !p.eq_ignore_ascii_case("direct") && !p.eq_ignore_ascii_case("none") {
                return true;
            }
        }
        for key in ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"] {
            if let Ok(v) = env::var(key) {
                if !v.trim().is_empty() {
                    return true;
                }
            }
        }
        false
    }

    pub fn all_openai_compat(&self) -> impl Iterator<Item = &OpenAICompatProvider> {
        self.openai_compatibility
            .iter()
            .chain(self.api_keys.openai_compatibility.iter())
    }

    /// 展开 CPA v8 分组配置与旧版顶层配置，返回所有启用的上游渠道（含 openai-compatibility、codex、claude、xai、meta、gemini、interactions、vertex）。
    pub fn resolved_providers(&self) -> Vec<ResolvedUpstreamProvider> {
        let mut out = Vec::new();

        for (idx, p) in self.all_openai_compat().enumerate() {
            if p.disabled {
                continue;
            }
            let base_url = p.base_url.trim().to_string();
            let name = if p.name.trim().is_empty() {
                format!("openai-compatibility-{}", idx + 1)
            } else {
                p.name.trim().to_string()
            };
            out.push(ResolvedUpstreamProvider {
                name,
                family: "openai-compatibility",
                probe_upstream: !base_url.is_empty(),
                base_url,
                api_key: p.first_api_key().map(ToOwned::to_owned),
                prefix: p.prefix.trim().to_string(),
                proxy_url: p.effective_proxy_url().to_string(),
                headers: p.headers.clone(),
                models: p.models.clone(),
                excluded_models: p.excluded_models.clone(),
            });
        }

        let generic_families: [(&'static str, &[GenericApiKeyProvider], &[GenericApiKeyProvider]); 7] =
            [
                ("codex", &self.codex_api_key, &self.api_keys.codex),
                ("claude", &self.claude_api_key, &self.api_keys.claude),
                ("xai", &self.xai_api_key, &self.api_keys.xai),
                ("meta", &self.meta_api_key, &self.api_keys.meta),
                ("gemini", &self.gemini_api_key, &self.api_keys.gemini),
                (
                    "interactions",
                    &self.interactions_api_key,
                    &self.api_keys.interactions,
                ),
                ("vertex", &self.vertex_api_key, &self.api_keys.vertex),
            ];

        for (family, legacy_list, v8_list) in generic_families {
            for (idx, group) in legacy_list.iter().chain(v8_list.iter()).enumerate() {
                if group.disabled {
                    continue;
                }
                let group_base = group.base_url.trim().to_string();
                let group_name = if group.name.trim().is_empty() {
                    format!("{family}-{}", idx + 1)
                } else {
                    group.name.trim().to_string()
                };
                // 仅在配置了自定义中继 base-url（如级联的 CPA1）时才探测 /v1/models，跳过公开官方厂商地址。
                let can_probe = !group_base.is_empty() && !is_official_vendor_base_url(&group_base);

                if group.keys.is_empty() {
                    if group.weight.is_some_and(|w| w <= 0) {
                        continue;
                    }
                    let api_key = (!group.api_key.trim().is_empty())
                        .then(|| group.api_key.trim().to_string());
                    out.push(ResolvedUpstreamProvider {
                        name: group_name,
                        family,
                        base_url: group_base,
                        api_key,
                        prefix: group.prefix.trim().to_string(),
                        proxy_url: group.proxy_url.trim().to_string(),
                        headers: group.headers.clone(),
                        models: group.models.clone(),
                        excluded_models: group.excluded_models.clone(),
                        probe_upstream: can_probe,
                    });
                } else {
                    for key in &group.keys {
                        if key.disabled || key.weight.is_some_and(|w| w <= 0) {
                            continue;
                        }
                        let api_key = (!key.api_key.trim().is_empty())
                            .then(|| key.api_key.trim().to_string())
                            .or_else(|| {
                                (!group.api_key.trim().is_empty())
                                    .then(|| group.api_key.trim().to_string())
                            });
                        let prefix = if !key.prefix.trim().is_empty() {
                            key.prefix.trim().to_string()
                        } else {
                            group.prefix.trim().to_string()
                        };
                        let proxy_url = if !key.proxy_url.trim().is_empty() {
                            key.proxy_url.trim().to_string()
                        } else {
                            group.proxy_url.trim().to_string()
                        };
                        let headers = if !key.headers.is_empty() {
                            key.headers.clone()
                        } else {
                            group.headers.clone()
                        };
                        let models = if !key.models.is_empty() {
                            key.models.clone()
                        } else {
                            group.models.clone()
                        };
                        let excluded_models = if !key.excluded_models.is_empty() {
                            key.excluded_models.clone()
                        } else {
                            group.excluded_models.clone()
                        };
                        out.push(ResolvedUpstreamProvider {
                            name: group_name.clone(),
                            family,
                            base_url: group_base.clone(),
                            api_key,
                            prefix,
                            proxy_url,
                            headers,
                            models,
                            excluded_models,
                            probe_upstream: can_probe,
                        });
                    }
                }
            }
        }

        out
    }
}

/// 按与 CLIProxyAPI 相同的规则自动定位当前进程使用的 config.yaml。
pub fn resolve_cpa_config_path(explicit_override: Option<&str>) -> Option<PathBuf> {
    if let Some(p) = explicit_override.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(p));
    }

    if let Some(arg_path) = parse_config_arg(env::args().skip(1)) {
        return Some(PathBuf::from(arg_path));
    }

    if let Ok(cmdline) = fs::read("/proc/self/cmdline") {
        let args: Vec<String> = cmdline
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        if args.len() > 1 {
            if let Some(arg_path) = parse_config_arg(args.into_iter().skip(1)) {
                return Some(PathBuf::from(arg_path));
            }
        }
    }

    if let Ok(cwd) = env::current_dir() {
        let candidate = cwd.join("config.yaml");
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    if let Ok(exe) = env::current_exe() {
        if let Some(parent) = exe.parent() {
            let candidate = parent.join("config.yaml");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    for env_key in ["WRITABLE_PATH", "writable_path"] {
        if let Ok(dir) = env::var(env_key) {
            let trimmed = dir.trim();
            if !trimmed.is_empty() {
                let candidate = Path::new(trimmed).join("config.yaml");
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }

    None
}

fn parse_config_arg<I>(mut args: I) -> Option<String>
where
    I: Iterator<Item = String>,
{
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        if arg == "-config" || arg == "--config" {
            if let Some(val) = args.next() {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        } else if let Some(val) = arg
            .strip_prefix("-config=")
            .or_else(|| arg.strip_prefix("--config="))
        {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

pub fn load_cpa_config(path: &Path) -> Result<(CpaConfig, Option<SystemTime>), String> {
    let mtime = fs::metadata(path).ok().and_then(|m| m.modified().ok());
    let raw = fs::read(path)
        .map_err(|e| format!("failed to read CPA config {}: {e}", path.display()))?;
    let parsed: CpaConfig = serde_yaml_ng::from_slice(&raw)
        .map_err(|e| format!("failed to parse CPA config {}: {e}", path.display()))?;
    Ok((parsed, mtime))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_config_flag_variants() {
        assert_eq!(
            parse_config_arg(vec!["-config".into(), "/etc/cpa/config.yaml".into()].into_iter()),
            Some("/etc/cpa/config.yaml".into())
        );
        assert_eq!(
            parse_config_arg(vec!["--config=/opt/cpa.yaml".into()].into_iter()),
            Some("/opt/cpa.yaml".into())
        );
        assert_eq!(
            parse_config_arg(vec!["-config=local.yaml".into()].into_iter()),
            Some("local.yaml".into())
        );
        assert_eq!(parse_config_arg(vec!["--tui".into()].into_iter()), None);
    }

    #[test]
    fn parses_cpa_v8_api_keys_schema_including_codex_and_claude_relays() {
        let yaml = br#"
config-version: 8
requests:
  proxy-url: "http://127.0.0.1:7890"
api-keys:
  openai-compatibility:
    - name: "A6000 vllm"
      base-url: "http://10.21.22.120:13423/v1"
      disabled: false
      keys:
        - api-key: "v8-secret"
          proxy-url: "direct"
      models:
        - name: "Qwen3.8-27B"
  codex:
    - name: "cpa1-codex"
      base-url: "http://10.21.22.120:8317/v1"
      prefix: "cpa1"
      proxy-url: "direct"
      keys:
        - api-key: "sk-router-debug"
      models:
        - name: "Qwen3.8-27B"
  claude:
    - name: "official-claude"
      base-url: "https://api.anthropic.com"
      keys:
        - api-key: "sk-ant-official"
"#;
        let cfg: CpaConfig = serde_yaml_ng::from_slice(yaml).expect("parse v8 config");
        assert_eq!(cfg.global_proxy_url(), Some("http://127.0.0.1:7890"));
        let resolved = cfg.resolved_providers();
        assert_eq!(resolved.len(), 3);
        assert_eq!(resolved[0].base_url, "http://10.21.22.120:13423/v1");
        assert_eq!(resolved[0].api_key.as_deref(), Some("v8-secret"));
        assert!(resolved[0].is_direct_proxy());
        assert!(resolved[0].probe_upstream);

        assert_eq!(resolved[1].family, "codex");
        assert_eq!(resolved[1].base_url, "http://10.21.22.120:8317/v1");
        assert_eq!(resolved[1].api_key.as_deref(), Some("sk-router-debug"));
        assert_eq!(resolved[1].prefix, "cpa1");
        assert!(resolved[1].probe_upstream);

        assert_eq!(resolved[2].family, "claude");
        assert!(!resolved[2].probe_upstream);
    }

    #[test]
    fn parses_legacy_v7_config_with_top_level_api_keys_sequence() {
        let yaml = br#"
proxy-url: "socks5://127.0.0.1:1080"
api-keys:
  - "sk-client-1"
  - "sk-client-2"
openai-compatibility:
  - name: "cpa1"
    base-url: "http://10.21.22.120:8317/v1"
    api-key-entries:
      - api-key: "sk-router-debug"
        proxy-url: "direct"
    models:
      - name: "Qwen3.8-27B"
codex-api-key:
  - api-key: "sk-router-debug"
    base-url: "http://10.21.22.120:8317/v1"
    models:
      - name: "Qwen3.8-27B"
        alias: "qwen-codex"
"#;
        let cfg: CpaConfig = serde_yaml_ng::from_slice(yaml).expect("parse legacy v7 config");
        assert_eq!(cfg.global_proxy_url(), Some("socks5://127.0.0.1:1080"));
        let resolved = cfg.resolved_providers();
        assert_eq!(resolved.len(), 2);
        assert_eq!(resolved[0].family, "openai-compatibility");
        assert!(resolved[0].is_direct_proxy());
        assert_eq!(resolved[1].family, "codex");
        assert!(resolved[1].probe_upstream);
        assert_eq!(resolved[1].models[0].alias, "qwen-codex");
    }
}
