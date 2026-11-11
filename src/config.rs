//! `~/.config/shellllm/config.toml`. See SPEC §5.7. API keys never live here.

use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "default_tiers", rename = "tier")]
    pub tiers: Vec<TierConfig>,
    #[serde(default)]
    pub router: RouterConfig,
    #[serde(default)]
    pub context: ContextConfig,
    #[serde(default)]
    pub privacy: PrivacyConfig,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TierConfig {
    pub backend: BackendKind,
    pub model: String,
    /// output_config.effort: low | medium | high | xhigh | max
    #[serde(default)]
    pub effort: Option<String>,
    /// thinking.type: disabled | adaptive | between_tools
    #[serde(default)]
    pub thinking: Option<String>,
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u32,
    #[serde(default)]
    pub base_url: Option<String>,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum BackendKind {
    Anthropic,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct RouterConfig {
    /// Stop escalating once this much time has been spent.
    pub max_total_ms: u64,
    /// Append the rejected attempt and the reason when escalating.
    pub retry_with_reason: bool,
}

impl Default for RouterConfig {
    fn default() -> Self {
        RouterConfig {
            max_total_ms: 6000,
            retry_with_reason: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct ContextConfig {
    pub history_lines: usize,
    pub include_ls: bool,
    pub include_git: bool,
    pub tools: Vec<String>,
    pub hints: Vec<String>,
}

impl Default for ContextConfig {
    fn default() -> Self {
        ContextConfig {
            history_lines: 10,
            include_ls: true,
            include_git: true,
            tools: DEFAULT_TOOLS.iter().map(|t| t.to_string()).collect(),
            hints: vec![],
        }
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct PrivacyConfig {
    pub redact: bool,
}

impl Default for PrivacyConfig {
    fn default() -> Self {
        PrivacyConfig { redact: true }
    }
}

/// Modern CLIs worth telling the model about when installed (filtered by PATH).
pub const DEFAULT_TOOLS: &[&str] = &[
    "fd",
    "rg",
    "jq",
    "yq",
    "bat",
    "eza",
    "sd",
    "fzf",
    "delta",
    "ast-grep",
    "xh",
    "gh",
    "dust",
    "duf",
    "procs",
    "tokei",
    "hyperfine",
    "uv",
    "just",
    "ffmpeg",
    "magick",
];

fn default_max_tokens() -> u32 {
    1024
}

fn default_tiers() -> Vec<TierConfig> {
    vec![
        TierConfig {
            backend: BackendKind::Anthropic,
            model: "claude-haiku-5-5".into(),
            effort: Some("low".into()),
            thinking: Some("disabled".into()),
            max_tokens: default_max_tokens(),
            base_url: None,
        },
        TierConfig {
            backend: BackendKind::Anthropic,
            model: "claude-sonnet-5-5".into(),
            effort: Some("low".into()),
            thinking: None,
            max_tokens: 4096,
            base_url: None,
        },
    ]
}

impl Default for Config {
    fn default() -> Self {
        Config {
            tiers: default_tiers(),
            router: RouterConfig::default(),
            context: ContextConfig::default(),
            privacy: PrivacyConfig::default(),
        }
    }
}

const EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
const THINKING: &[&str] = &["disabled", "adaptive", "between_tools"];

impl Config {
    pub fn parse(text: &str) -> Result<Self> {
        let c: Config = toml::from_str(text)?;
        c.validate()?;
        Ok(c)
    }

    /// Missing file = defaults. A broken file is an error, not silently ignored.
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(t) => Self::parse(&t).with_context(|| format!("config {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    fn validate(&self) -> Result<()> {
        if self.tiers.is_empty() {
            bail!("at least one [[tier]] is required");
        }
        for (i, t) in self.tiers.iter().enumerate() {
            if t.model.trim().is_empty() {
                bail!("tier {i}: model is empty");
            }
            if let Some(e) = &t.effort
                && !EFFORTS.contains(&e.as_str())
            {
                bail!("tier {i}: effort {e:?} not one of {EFFORTS:?}");
            }
            if let Some(th) = &t.thinking
                && !THINKING.contains(&th.as_str())
            {
                bail!("tier {i}: thinking {th:?} not one of {THINKING:?}");
            }
            if t.max_tokens == 0 {
                bail!("tier {i}: max_tokens must be > 0");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_file_is_defaults() {
        let c = Config::parse("").unwrap();
        assert_eq!(c, Config::default());
        assert_eq!(c.tiers.len(), 2);
        assert_eq!(c.tiers[0].model, "claude-haiku-5-5");
    }

    #[test]
    fn spec_example_parses() {
        let c = Config::parse(
            r#"
[[tier]]
backend = "anthropic"
model   = "claude-haiku-5-5"

[[tier]]
backend = "anthropic"
model   = "claude-sonnet-5-5"
effort  = "medium"

[context]
history_lines = 10
include_ls = true
include_git = true
tools = ["fd", "rg", "jq", "bat", "ast-grep"]
hints = ["prefer fd over find", "prefer rg over grep"]

[privacy]
redact = true
"#,
        )
        .unwrap();
        assert_eq!(c.tiers[1].effort.as_deref(), Some("medium"));
        assert_eq!(c.context.tools.len(), 5);
        assert_eq!(c.router, RouterConfig::default());
    }

    #[test]
    fn rejects_typos_and_bad_values() {
        assert!(Config::parse("[context]\nhistory_line = 3").is_err());
        assert!(Config::parse("[[tier]]\nbackend='anthropic'\nmodel='m'\neffort='hgh'").is_err());
        assert!(Config::parse("[[tier]]\nbackend='openai'\nmodel='m'").is_err());
        assert!(Config::parse("api_key = 'sk-ant-x'").is_err());
    }

    #[test]
    fn missing_file_is_defaults() {
        let c = Config::load(Path::new("/nonexistent/shellllm.toml")).unwrap();
        assert_eq!(c, Config::default());
    }
}
