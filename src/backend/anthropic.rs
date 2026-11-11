//! Anthropic Messages API over raw HTTP (no official Rust SDK).

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};

use super::auth::Auth;
use super::{
    Backend, BackendError, Completion, JSON_INSTRUCTION, OutputMode, Prompt, Usage, command_schema,
    parse_json_answer,
};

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
    pub output: OutputMode,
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
            output: OutputMode::Text,
            base_url: DEFAULT_BASE_URL.into(),
        }
    }
}

pub struct Anthropic {
    cfg: AnthropicConfig,
    auth: Arc<Auth>,
    http: reqwest::Client,
}

impl Anthropic {
    pub fn new(cfg: AnthropicConfig, auth: Arc<Auth>) -> Result<Self, BackendError> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(30))
            .pool_idle_timeout(Duration::from_secs(300))
            .tcp_keepalive(Duration::from_secs(30))
            .build()?;
        Ok(Anthropic { cfg, auth, http })
    }

    /// Open the TLS/HTTP2 connection ahead of the first real request.
    pub async fn warm_up(&self) {
        let rb = self
            .http
            .get(format!(
                "{}/v1/models/{}",
                self.cfg.base_url, self.cfg.model
            ))
            .header("anthropic-version", API_VERSION);
        if let Ok(rb) = self.auth.apply(rb).await {
            let _ = rb.send().await;
        }
    }

    async fn post(&self, prompt: &Prompt) -> Result<(reqwest::StatusCode, String), BackendError> {
        let rb = self
            .http
            .post(format!("{}/v1/messages", self.cfg.base_url))
            .header("anthropic-version", API_VERSION)
            .json(&self.payload(prompt));
        let resp = self.auth.apply(rb).await?.send().await?;
        let status = resp.status();
        Ok((status, resp.text().await?))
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
        let system = match self.cfg.output {
            OutputMode::Text => prompt.system.clone(),
            OutputMode::Json => format!("{}{JSON_INSTRUCTION}", prompt.system),
        };
        let mut body = json!({
            "model": self.cfg.model,
            "max_tokens": self.cfg.max_tokens,
            "system": [{
                "type": "text",
                "text": system,
                "cache_control": {"type": "ephemeral"},
            }],
            "messages": [{"role": "user", "content": prompt.user}],
        });
        if let Some(t) = &self.cfg.thinking {
            body["thinking"] = json!({"type": t});
        }
        let mut oc = serde_json::Map::new();
        if let Some(e) = &self.cfg.effort {
            oc.insert("effort".into(), json!(e));
        }
        if self.cfg.output == OutputMode::Json {
            oc.insert(
                "format".into(),
                json!({"type": "json_schema", "schema": command_schema()}),
            );
        }
        if !oc.is_empty() {
            body["output_config"] = Value::Object(oc);
        }
        body
    }

    async fn complete(&self, prompt: &Prompt) -> Result<Completion, BackendError> {
        let start = Instant::now();
        let (mut status, mut body) = self.post(prompt).await?;
        // OAuth tokens expire; a 401 with a refreshable source gets one retry.
        if status == reqwest::StatusCode::UNAUTHORIZED && self.auth.is_refreshable() {
            self.auth.invalidate();
            (status, body) = self.post(prompt).await?;
        }
        if !status.is_success() {
            let message = serde_json::from_str::<ApiError>(&body)
                .map(|e| e.error.message)
                .unwrap_or(body);
            return Err(BackendError::Api {
                status: status.as_u16(),
                message,
            });
        }
        let (text, usage) = parse_response(&body)?;
        let (raw, needs_escalation) = match self.cfg.output {
            OutputMode::Text => (text, false),
            OutputMode::Json => parse_json_answer(&text)?,
        };
        Ok(Completion {
            raw,
            usage,
            latency: start.elapsed(),
            needs_escalation,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn backend() -> Anthropic {
        Anthropic::new(AnthropicConfig::haiku(), Arc::new(Auth::ApiKey("k".into()))).unwrap()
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
    fn json_mode_payload() {
        let mut cfg = AnthropicConfig::haiku();
        cfg.output = OutputMode::Json;
        let b = Anthropic::new(cfg, Arc::new(Auth::ApiKey("k".into()))).unwrap();
        let p = b.payload(&Prompt {
            system: "sys".into(),
            user: "req".into(),
        });
        assert_eq!(p["output_config"]["effort"], "low");
        assert_eq!(p["output_config"]["format"]["type"], "json_schema");
        assert!(
            p["system"][0]["text"]
                .as_str()
                .unwrap()
                .contains("JSON object")
        );
        assert_eq!(
            parse_json_answer(r#"{"command":"ls","needs_escalation":true}"#).unwrap(),
            ("ls".into(), true)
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

    #[tokio::test]
    #[ignore = "live API call; needs credentials (env, key file or ant)"]
    async fn live_haiku() {
        let auth = Auth::resolve(&crate::paths::config_dir().join("anthropic.key")).unwrap();
        eprintln!("auth source: {}", auth.source());
        let b = Anthropic::new(AnthropicConfig::haiku(), Arc::new(auth)).unwrap();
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

#[cfg(test)]
mod bench {
    use super::*;

    /// Latency floor: trivial prompt, warm connection. `cargo test --lib floor -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "live API calls"]
    async fn floor() {
        let auth = Auth::resolve(&crate::paths::config_dir().join("anthropic.key")).unwrap();
        let b = Anthropic::new(AnthropicConfig::haiku(), Arc::new(auth)).unwrap();
        b.warm_up().await;
        let p = Prompt {
            system: "Reply with the single word ok.".into(),
            user: "ping".into(),
        };
        let mut ms = Vec::new();
        for _ in 0..10 {
            let c = b.complete(&p).await.unwrap();
            ms.push(c.latency.as_millis());
        }
        ms.sort();
        eprintln!("floor ms: {ms:?} p50 {}", ms[5]);
    }
}
