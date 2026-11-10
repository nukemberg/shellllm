//! Scripted backend for tests: returns queued answers in order.

use std::sync::Mutex;
use std::time::Duration;

use serde_json::json;

use super::{Backend, BackendError, Completion, Prompt, Usage};

pub struct Mock {
    name: String,
    answers: Mutex<Vec<Result<String, String>>>,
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
            delay: Duration::ZERO,
        }
    }
}

impl Backend for Mock {
    fn name(&self) -> &str {
        &self.name
    }

    fn payload(&self, prompt: &Prompt) -> serde_json::Value {
        json!({"mock": self.name, "system": prompt.system, "user": prompt.user})
    }

    async fn complete(&self, _prompt: &Prompt) -> Result<Completion, BackendError> {
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        let next = self.answers.lock().unwrap().pop();
        match next {
            Some(Ok(raw)) => Ok(Completion {
                raw,
                usage: Usage::default(),
                latency: self.delay,
            }),
            Some(Err(message)) => Err(BackendError::Api {
                status: 500,
                message,
            }),
            None => Err(BackendError::BadResponse("mock exhausted".into())),
        }
    }
}
