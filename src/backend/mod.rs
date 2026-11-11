//! Model backends. See docs/DESIGN.md §4.

pub mod anthropic;
pub mod auth;
pub mod mock;
pub mod openai_compat;

use std::time::Duration;

/// What the daemon asks a backend to complete.
#[derive(Debug, Clone)]
pub struct Prompt {
    /// Static, cacheable part (role, contract, dialect rules).
    pub system: String,
    /// Variable part: context block and the request.
    pub user: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
}

#[derive(Debug, Clone)]
pub struct Completion {
    /// The command text (already extracted from JSON in structured mode).
    pub raw: String,
    pub usage: Usage,
    pub latency: Duration,
    /// Structured mode only: the model said a stronger tier should answer.
    pub needs_escalation: bool,
}

/// How the model is asked to answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutputMode {
    /// The command as plain text (fences stripped defensively).
    #[default]
    Text,
    /// JSON `{command, needs_escalation}` constrained by a schema.
    Json,
}

/// Added to the system prompt in JSON mode; overrides "command only".
pub const JSON_INSTRUCTION: &str = "\nAnswer format override: respond with a JSON object {\"command\": <the single command line>, \"needs_escalation\": <true only if you are unsure the command is correct or the request needs capabilities you lack>}.\n";

pub fn command_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "command": {"type": "string"},
            "needs_escalation": {"type": "boolean"}
        },
        "required": ["command", "needs_escalation"],
        "additionalProperties": false
    })
}

/// Parse a structured answer; errors become BadResponse.
pub fn parse_json_answer(text: &str) -> Result<(String, bool), BackendError> {
    #[derive(serde::Deserialize)]
    struct A {
        command: String,
        #[serde(default)]
        needs_escalation: bool,
    }
    let a: A = serde_json::from_str(text.trim())
        .map_err(|e| BackendError::BadResponse(format!("bad JSON answer: {e}")))?;
    Ok((a.command, a.needs_escalation))
}

#[derive(Debug, thiserror::Error)]
pub enum BackendError {
    #[error("missing API key: {0}")]
    NoKey(String),
    #[error("http: {0}")]
    Http(#[from] reqwest::Error),
    #[error("api error {status}: {message}")]
    Api { status: u16, message: String },
    #[error("model declined the request ({0})")]
    Refusal(String),
    #[error("unexpected response: {0}")]
    BadResponse(String),
}

pub trait Backend: Send + Sync {
    fn name(&self) -> &str;
    fn complete(
        &self,
        prompt: &Prompt,
    ) -> impl std::future::Future<Output = Result<Completion, BackendError>> + Send;
    /// Exact JSON body that would be sent, for `--dry-run`.
    fn payload(&self, prompt: &Prompt) -> serde_json::Value;
}

/// Enum dispatch over concrete backends (the trait isn't object-safe).
pub enum AnyBackend {
    Anthropic(anthropic::Anthropic),
    OpenAiCompat(openai_compat::OpenAiCompat),
    Mock(mock::Mock),
}

impl Backend for AnyBackend {
    fn name(&self) -> &str {
        match self {
            AnyBackend::Anthropic(b) => b.name(),
            AnyBackend::OpenAiCompat(b) => b.name(),
            AnyBackend::Mock(b) => b.name(),
        }
    }

    async fn complete(&self, prompt: &Prompt) -> Result<Completion, BackendError> {
        match self {
            AnyBackend::Anthropic(b) => b.complete(prompt).await,
            AnyBackend::OpenAiCompat(b) => b.complete(prompt).await,
            AnyBackend::Mock(b) => b.complete(prompt).await,
        }
    }

    fn payload(&self, prompt: &Prompt) -> serde_json::Value {
        match self {
            AnyBackend::Anthropic(b) => b.payload(prompt),
            AnyBackend::OpenAiCompat(b) => b.payload(prompt),
            AnyBackend::Mock(b) => b.payload(prompt),
        }
    }
}
