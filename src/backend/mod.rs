//! Model backends. See docs/DESIGN.md §4.

pub mod anthropic;
pub mod auth;
pub mod mock;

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
    pub raw: String,
    pub usage: Usage,
    pub latency: Duration,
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
    Mock(mock::Mock),
}

impl Backend for AnyBackend {
    fn name(&self) -> &str {
        match self {
            AnyBackend::Anthropic(b) => b.name(),
            AnyBackend::Mock(b) => b.name(),
        }
    }

    async fn complete(&self, prompt: &Prompt) -> Result<Completion, BackendError> {
        match self {
            AnyBackend::Anthropic(b) => b.complete(prompt).await,
            AnyBackend::Mock(b) => b.complete(prompt).await,
        }
    }

    fn payload(&self, prompt: &Prompt) -> serde_json::Value {
        match self {
            AnyBackend::Anthropic(b) => b.payload(prompt),
            AnyBackend::Mock(b) => b.payload(prompt),
        }
    }
}
