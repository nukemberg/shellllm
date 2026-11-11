//! Scripted backend for tests: returns queued answers in order.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;

use super::{Backend, BackendError, Completion, Prompt, Usage};

pub struct Mock {
    name: String,
    answers: Mutex<Vec<Result<String, String>>>,
    seen: Arc<Mutex<Vec<String>>>,
    pub delay: Duration,
}

impl Mock {
    /// `answers` are returned first to last; `Err` becomes a `BackendError::Api`.
    pub fn new(name: &str, answers: Vec<Result<String, String>>) -> Self {
        let mut answers = answers;
        answers.reverse();
        Mock {
            name: name.into(),
            answers: Mutex::new(answers),
            seen: Arc::default(),
            delay: Duration::ZERO,
        }
    }

    pub fn with_delay(mut self, d: Duration) -> Self {
        self.delay = d;
        self
    }

    /// User prompts this mock received, shared so tests can read them after
    /// the mock moved into a router.
    pub fn seen(&self) -> Arc<Mutex<Vec<String>>> {
        self.seen.clone()
    }
}

impl Backend for Mock {
    fn name(&self) -> &str {
        &self.name
    }

    fn payload(&self, prompt: &Prompt) -> serde_json::Value {
        json!({"mock": self.name, "system": prompt.system, "user": prompt.user})
    }

    async fn complete(&self, prompt: &Prompt) -> Result<Completion, BackendError> {
        self.seen.lock().unwrap().push(prompt.user.clone());
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        let next = self.answers.lock().unwrap().pop();
        match next {
            Some(Ok(raw)) => Ok(Completion {
                raw,
                usage: Usage::default(),
                latency: self.delay,
                needs_escalation: false,
            }),
            // "401: ..." in a scripted error sets the status; default 500.
            Some(Err(message)) => {
                let status = message
                    .split_once(':')
                    .and_then(|(code, _)| code.trim().parse().ok())
                    .unwrap_or(500);
                Err(BackendError::Api { status, message })
            }
            None => Err(BackendError::BadResponse("mock exhausted".into())),
        }
    }
}
