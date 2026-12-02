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

#[derive(Debug, Deserialize, Default)]
pub struct CpaConfig {
    #[serde(rename = "api-keys", default, deserialize_with = "null_default")]
    pub api_keys: CpaApiKeysBlock,
    #[serde(rename = "openai-compatibility", default, deserialize_with = "null_default")]
    pub openai_compatibility: Vec<OpenAICompatProvider>,
    #[serde(rename = "claude-api-key", default, deserialize_with = "null_default")]
    pub claude_api_key: Vec<GenericApiKeyProvider>,
    #[serde(rename = "codex-api-key", default, deserialize_with = "null_default")]
    pub codex_api_key: Vec<GenericApiKeyProvider>,
    #[serde(rename = "gemini-api-key", default, deserialize_with = "null_default")]
    pub gemini_api_key: Vec<GenericApiKeyProvider>,
    #[serde(rename = "vertex-api-key", default, deserialize_with = "null_default")]
    pub vertex_api_key: Vec<GenericApiKeyProvider>,
}

#[derive(Debug, Deserialize, Default)]
pub struct CpaApiKeysBlock {
    #[serde(rename = "openai-compatibility", default, deserialize_with = "null_default")]
    pub openai_compatibility: Vec<OpenAICompatProvider>,
    #[serde(rename = "claude", alias = "claude-api-key", default, deserialize_with = "null_default")]
    pub claude: Vec<GenericApiKeyProvider>,
    #[serde(rename = "codex", alias = "codex-api-key", default, deserialize_with = "null_default")]
    pub codex: Vec<GenericApiKeyProvider>,
    #[serde(rename = "gemini", alias = "gemini-api-key", default, deserialize_with = "null_default")]
    pub gemini: Vec<GenericApiKeyProvider>,
    #[serde(rename = "vertex", alias = "vertex-api-key", default, deserialize_with = "null_default")]
    pub vertex: Vec<GenericApiKeyProvider>,
}

#[derive(Debug, Deserialize, Default)]
pub struct OpenAICompatProvider {
    #[serde(default, deserialize_with = "null_default")]
    pub name: String,
    #[serde(default, deserialize_with = "null_default")]
    pub disabled: bool,
    #[serde(default, deserialize_with = "null_default")]
    pub prefix: String,
    #[serde(rename = "base-url", default, deserialize_with = "null_default")]
    pub base_url: String,
    #[serde(rename = "api-key-entries", default, deserialize_with = "null_default")]
    pub api_key_entries: Vec<OpenAICompatApiKeyEntry>,
    #[serde(rename = "keys", default, deserialize_with = "null_default")]
    pub keys: Vec<OpenAICompatApiKeyEntry>,
    #[serde(default, deserialize_with = "null_default")]
    pub headers: BTreeMap<String, String>,
    #[serde(default, deserialize_with = "null_default")]
    pub models: Vec<CpaModelEntry>,
}

impl OpenAICompatProvider {
    pub fn first_api_key(&self) -> Option<&str> {
        self.keys
            .iter()
            .chain(self.api_key_entries.iter())
            .map(|e| e.api_key.trim())
            .find(|k| !k.is_empty())
    }
}

#[derive(Debug, Deserialize, Default)]
pub struct OpenAICompatApiKeyEntry {
    #[serde(rename = "api-key", default, deserialize_with = "null_default")]
    pub api_key: String,
}

#[derive(Debug, Deserialize, Default)]
pub struct GenericApiKeyProvider {
    #[serde(default, deserialize_with = "null_default")]
    pub disabled: bool,
    #[serde(default, deserialize_with = "null_default")]
    pub prefix: String,
    #[serde(default, deserialize_with = "null_default")]
    pub models: Vec<CpaModelEntry>,
}

#[derive(Debug, Deserialize, Default)]
pub struct CpaModelEntry {
    #[serde(default, deserialize_with = "null_default")]
    pub name: String,
    #[serde(default, deserialize_with = "null_default")]
    pub alias: String,
    #[serde(rename = "max-context-length", default, deserialize_with = "null_default")]
    pub max_context_length: u64,
    #[serde(default)]
    pub thinking: Option<CpaThinkingConfig>,
}

#[derive(Debug, Deserialize, Default, Clone)]
pub struct CpaThinkingConfig {
    #[serde(default, deserialize_with = "null_default")]
    pub levels: Vec<String>,
    #[serde(rename = "zero-allowed", alias = "zero_allowed", default, deserialize_with = "null_default")]
    pub zero_allowed: bool,
}

impl CpaConfig {
    pub fn all_openai_compat(&self) -> impl Iterator<Item = &OpenAICompatProvider> {
        self.openai_compatibility
            .iter()
            .chain(self.api_keys.openai_compatibility.iter())
    }

    pub fn all_generic_providers(&self) -> impl Iterator<Item = &GenericApiKeyProvider> {
        self.claude_api_key
            .iter()
            .chain(self.codex_api_key.iter())
            .chain(self.gemini_api_key.iter())
            .chain(self.vertex_api_key.iter())
            .chain(self.api_keys.claude.iter())
            .chain(self.api_keys.codex.iter())
            .chain(self.api_keys.gemini.iter())
            .chain(self.api_keys.vertex.iter())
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

    None
}

fn parse_config_arg<I>(mut args: I) -> Option<String>
where
    I: Iterator<Item = String>,
{
    while let Some(arg) = args.next() {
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
    fn parses_cpa_v8_api_keys_schema() {
        let yaml = br#"
config-version: 8
api-keys:
  openai-compatibility:
    - name: "A6000 vllm"
      base-url: "http://10.21.22.120:13423/v1"
      disabled: false
      keys:
        - api-key: "v8-secret"
      models:
        - name: "Qwen3.8-27B"
"#;
        let cfg: CpaConfig = serde_yaml_ng::from_slice(yaml).expect("parse v8 config");
        let providers: Vec<_> = cfg.all_openai_compat().collect();
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].base_url, "http://10.21.22.120:13423/v1");
        assert_eq!(providers[0].first_api_key(), Some("v8-secret"));
    }
}
