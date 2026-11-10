//! Anthropic Messages API over raw HTTP (no official Rust SDK).

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};

use super::{Backend, BackendError, Completion, Prompt, Usage};

const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
const API_VERSION: &str = "2026-10-21";

#[derive(Debug, Clone)]
pub struct AnthropicConfig {
    pub model: String,
    pub max_tokens: u32,
    /// `output_config.effort`; `None` leaves the model default.
    pub effort: Option<String>,
    /// `thinking.type` to send ("disabled", "adaptive", "between_tools");
    /// `None` leaves the model default. Which values a model accepts varies:
    /// Haiku 5.5 takes "disabled" at effort <= high, Sonnet 5.5 rejects
    /// "disabled" but takes "between_tools".
    pub thinking: Option<String>,
    pub base_url: String,
}

impl AnthropicConfig {
    pub const DEFAULT_BASE_URL: &str = DEFAULT_BASE_URL;

    pub fn haiku() -> Self {
        AnthropicConfig {
            model: "claude-haiku-5-5".into(),
            max_tokens: 1024,
            effort: Some("low".into()),
            thinking: Some("disabled".into()),
            base_url: DEFAULT_BASE_URL.into(),
        }
    }
}

pub struct Anthropic {
    cfg: AnthropicConfig,
    key: String,
    http: reqwest::Client,
}

/// API key from `ANTHROPIC_API_KEY`, else a key file that must be mode 0600 (or stricter).
pub fn load_api_key(key_file: &Path) -> Result<String, BackendError> {
    if let Ok(k) = std::env::var("ANTHROPIC_API_KEY")
        && !k.trim().is_empty()
    {
        return Ok(k.trim().to_string());
    }
    let meta = fs::metadata(key_file).map_err(|_| {
        BackendError::NoKey(format!(
            "set ANTHROPIC_API_KEY or write the key to {}",
            key_file.display()
        ))
    })?;
    if meta.mode() & 0o077 != 0 {
        return Err(BackendError::NoKey(format!(
            "{} must not be readable by group/others (chmod 600)",
            key_file.display()
        )));
    }
    let k = fs::read_to_string(key_file)
        .map_err(|e| BackendError::NoKey(format!("{}: {e}", key_file.display())))?;
    Ok(k.trim().to_string())
}

impl Anthropic {
    pub fn new(cfg: AnthropicConfig, key: String) -> Result<Self, BackendError> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(30))
            .pool_idle_timeout(Duration::from_secs(300))
            .tcp_keepalive(Duration::from_secs(30))
            .build()?;
        Ok(Anthropic { cfg, key, http })
    }

    /// Open the TLS/HTTP2 connection ahead of the first real request.
    pub async fn warm_up(&self) {
        let _ = self
            .http
            .get(format!(
                "{}/v1/models/{}",
                self.cfg.base_url, self.cfg.model
            ))
            .header("x-api-key", &self.key)
            .header("anthropic-version", API_VERSION)
            .send()
            .await;
    }
}

#[derive(Deserialize)]
struct ApiResponse {
    #[serde(default)]
    content: Vec<ContentBlock>,
    stop_reason: Option<String>,
    #[serde(default)]
    stop_details: Option<Value>,
    #[serde(default)]
    usage: ApiUsage,
}

#[derive(Deserialize)]
struct ContentBlock {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    text: String,
}

#[derive(Deserialize, Default)]
struct ApiUsage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    cache_read_input_tokens: u64,
    #[serde(default)]
    cache_creation_input_tokens: u64,
}

#[derive(Deserialize)]
struct ApiError {
    error: ApiErrorBody,
}

#[derive(Deserialize)]
struct ApiErrorBody {
    message: String,
}

fn parse_response(body: &str) -> Result<(String, Usage), BackendError> {
    let r: ApiResponse =
        serde_json::from_str(body).map_err(|e| BackendError::BadResponse(e.to_string()))?;
    let usage = Usage {
        input_tokens: r.usage.input_tokens,
        output_tokens: r.usage.output_tokens,
        cache_read_tokens: r.usage.cache_read_input_tokens,
        cache_write_tokens: r.usage.cache_creation_input_tokens,
    };
    match r.stop_reason.as_deref() {
        Some("refusal") => {
            let cat = r
                .stop_details
                .as_ref()
                .and_then(|d| d.get("category"))
                .and_then(Value::as_str)
                .unwrap_or("unspecified");
            return Err(BackendError::Refusal(cat.to_string()));
        }
        Some("max_tokens") => {
            return Err(BackendError::BadResponse("hit max_tokens".into()));
        }
        _ => {}
    }
    let text: String = r
        .content
        .iter()
        .filter(|b| b.kind == "text")
        .map(|b| b.text.as_str())
        .collect();
    Ok((text, usage))
}

impl Backend for Anthropic {
    fn name(&self) -> &str {
        &self.cfg.model
    }

    fn payload(&self, prompt: &Prompt) -> Value {
        let mut body = json!({
            "model": self.cfg.model,
            "max_tokens": self.cfg.max_tokens,
            "system": [{
                "type": "text",
                "text": prompt.system,
                "cache_control": {"type": "ephemeral"},
            }],
            "messages": [{"role": "user", "content": prompt.user}],
        });
        if let Some(t) = &self.cfg.thinking {
            body["thinking"] = json!({"type": t});
        }
        if let Some(e) = &self.cfg.effort {
            body["output_config"] = json!({"effort": e});
        }
        body
    }

    async fn complete(&self, prompt: &Prompt) -> Result<Completion, BackendError> {
        let start = Instant::now();
        let resp = self
            .http
            .post(format!("{}/v1/messages", self.cfg.base_url))
            .header("x-api-key", &self.key)
            .header("anthropic-version", API_VERSION)
            .json(&self.payload(prompt))
            .send()
            .await?;
        let status = resp.status();
        let body = resp.text().await?;
        if !status.is_success() {
            let message = serde_json::from_str::<ApiError>(&body)
                .map(|e| e.error.message)
                .unwrap_or(body);
            return Err(BackendError::Api {
                status: status.as_u16(),
                message,
            });
        }
        let (raw, usage) = parse_response(&body)?;
        Ok(Completion {
            raw,
            usage,
            latency: start.elapsed(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn backend() -> Anthropic {
        Anthropic::new(AnthropicConfig::haiku(), "k".into()).unwrap()
    }

    #[test]
    fn payload_shape() {
        let p = backend().payload(&Prompt {
            system: "sys".into(),
            user: "req".into(),
        });
        assert_eq!(p["model"], "claude-haiku-5-5");
        assert_eq!(p["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(p["messages"][0]["content"], "req");
        assert_eq!(p["thinking"]["type"], "disabled");
        assert!(
            p.get("temperature").is_none(),
            "2026-10-21 rejects sampling params"
        );
    }

    #[test]
    fn parses_text_and_usage() {
        let body = r#"{"content":[{"type":"text","text":"fd -e rs"}],"stop_reason":"end_turn",
            "usage":{"input_tokens":10,"output_tokens":4,"cache_read_input_tokens":600}}"#;
        let (t, u) = parse_response(body).unwrap();
        assert_eq!(t, "fd -e rs");
        assert_eq!(u.cache_read_tokens, 600);
    }

    #[test]
    fn refusal_is_error() {
        let body = r#"{"content":[],"stop_reason":"refusal","stop_details":{"type":"refusal","category":"cyber"},"usage":{}}"#;
        assert!(matches!(parse_response(body), Err(BackendError::Refusal(c)) if c == "cyber"));
    }

    #[test]
    fn rejects_lax_key_file() {
        use std::os::unix::fs::PermissionsExt;
        // Env key takes precedence over the file, so the file path is untestable then.
        if std::env::var_os("ANTHROPIC_API_KEY").is_some() {
            return;
        }
        let p = std::env::temp_dir().join(format!("shellllm-key-{}", std::process::id()));
        fs::write(&p, "sk-test\n").unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(load_api_key(&p), Err(BackendError::NoKey(_))));
        fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(load_api_key(&p).unwrap(), "sk-test");
        fs::remove_file(p).unwrap();
    }

    #[tokio::test]
    #[ignore = "live API call; needs ANTHROPIC_API_KEY"]
    async fn live_haiku() {
        let key = load_api_key(Path::new("/nonexistent")).unwrap();
        let b = Anthropic::new(AnthropicConfig::haiku(), key).unwrap();
        let c = b
            .complete(&Prompt {
                system: "Reply with exactly one fish shell command, no prose.".into(),
                user: "list files sorted by size".into(),
            })
            .await
            .unwrap();
        eprintln!("{:?} {:?} {}", c.latency, c.usage, c.raw);
        assert!(!c.raw.trim().is_empty());
    }
}
