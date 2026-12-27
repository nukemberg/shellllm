//! OpenAI-compatible chat completions (llama.cpp server, Ollama, vLLM, LM
//! Studio). Local tiers: no auth by default, an optional key from an env var.

use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};

use super::{Backend, BackendError, Completion, Prompt, Usage};

#[derive(Debug, Clone)]
pub struct OpenAiCompatConfig {
    /// e.g. http://127.0.0.1:8081 (the `/v1/chat/completions` path is appended)
    pub base_url: String,
    pub model: String,
    pub max_tokens: u32,
    pub temperature: Option<f64>,
    /// Env var holding a bearer token, for hosted OpenAI-compatible endpoints.
    pub api_key_env: Option<String>,
    /// Or a 0600 file holding it (checked if the env var is unset).
    pub api_key_file: Option<std::path::PathBuf>,
    /// Merged into the request body as-is, e.g.
    /// `{chat_template_kwargs = {enable_thinking = false}}` for Qwen3 on llama.cpp.
    pub extra: Option<Value>,
}

pub struct OpenAiCompat {
    cfg: OpenAiCompatConfig,
    key: Option<String>,
    http: reqwest::Client,
}

impl OpenAiCompat {
    pub fn new(cfg: OpenAiCompatConfig) -> Result<Self, BackendError> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(60))
            .pool_idle_timeout(Duration::from_secs(300))
            .build()?;
        let mut key = cfg
            .api_key_env
            .as_deref()
            .and_then(|v| std::env::var(v).ok())
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty());
        if key.is_none()
            && let Some(f) = &cfg.api_key_file
        {
            key = super::auth::read_key_file(f)?;
            if key.is_none() {
                return Err(BackendError::NoKey(format!(
                    "{} is missing or empty",
                    f.display()
                )));
            }
        }
        Ok(OpenAiCompat { cfg, key, http })
    }
}

#[derive(Deserialize)]
struct ChatResponse {
    choices: Vec<Choice>,
    #[serde(default)]
    usage: Option<ChatUsage>,
}

#[derive(Deserialize)]
struct Choice {
    message: Message,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct Message {
    #[serde(default)]
    content: Option<String>,
}

#[derive(Deserialize)]
struct ChatUsage {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
}

/// Drop a leading `<think>...</think>` block some local models emit anyway.
fn strip_think(s: &str) -> &str {
    match s.find("</think>") {
        Some(i) if s.trim_start().starts_with("<think>") => &s[i + "</think>".len()..],
        _ => s,
    }
}

impl OpenAiCompat {
    /// Like `complete`, but hands over each answer line as soon as it is done.
    pub async fn stream_lines(
        &self,
        prompt: &Prompt,
        lines: tokio::sync::mpsc::Sender<String>,
    ) -> Result<(), BackendError> {
        let mut body = self.payload(prompt);
        body["stream"] = json!(true);
        let mut rb = self
            .http
            .post(format!(
                "{}/v1/chat/completions",
                self.cfg.base_url.trim_end_matches('/')
            ))
            .json(&body);
        if let Some(k) = &self.key {
            rb = rb.bearer_auth(k);
        }
        let mut resp = rb.send().await?;
        let status = resp.status();
        if !status.is_success() {
            return Err(BackendError::Api {
                status: status.as_u16(),
                message: resp.text().await?.chars().take(300).collect(),
            });
        }
        let (mut wire, mut line) = (Vec::new(), String::new());
        let mut thinking = false;
        while let Some(chunk) = resp.chunk().await? {
            wire.extend_from_slice(&chunk);
            while let Some(i) = wire.iter().position(|b| *b == b'\n') {
                let event: Vec<u8> = wire.drain(..=i).collect();
                let event = String::from_utf8_lossy(&event);
                let Some(data) = event.trim().strip_prefix("data:") else {
                    continue;
                };
                let Ok(v) = serde_json::from_str::<Value>(data.trim()) else {
                    continue; // [DONE]
                };
                line.push_str(v["choices"][0]["delta"]["content"].as_str().unwrap_or(""));
                while let Some(j) = line.find('\n') {
                    let done: String = line.drain(..=j).collect();
                    match done.trim() {
                        "<think>" => thinking = true,
                        "</think>" => thinking = false,
                        l if !thinking
                            && !l.is_empty()
                            && lines.send(l.to_string()).await.is_err() =>
                        {
                            return Ok(());
                        }
                        _ => {}
                    }
                }
            }
        }
        if !thinking && !line.trim().is_empty() {
            let _ = lines.send(line.trim().to_string()).await;
        }
        Ok(())
    }
}

impl Backend for OpenAiCompat {
    fn name(&self) -> &str {
        &self.cfg.model
    }

    fn payload(&self, prompt: &Prompt) -> Value {
        let mut body = json!({
            "model": self.cfg.model,
            "max_tokens": self.cfg.max_tokens,
            "messages": [
                {"role": "system", "content": prompt.system},
                {"role": "user", "content": prompt.user},
            ],
        });
        if let Some(t) = self.cfg.temperature {
            body["temperature"] = json!(t);
        }
        if let (Some(Value::Object(extra)), Value::Object(b)) = (&self.cfg.extra, &mut body) {
            for (k, v) in extra {
                b.insert(k.clone(), v.clone());
            }
        }
        body
    }

    async fn complete(&self, prompt: &Prompt) -> Result<Completion, BackendError> {
        let start = Instant::now();
        let mut rb = self
            .http
            .post(format!(
                "{}/v1/chat/completions",
                self.cfg.base_url.trim_end_matches('/')
            ))
            .json(&self.payload(prompt));
        if let Some(k) = &self.key {
            rb = rb.bearer_auth(k);
        }
        let resp = rb.send().await?;
        let status = resp.status();
        let body = resp.text().await?;
        if !status.is_success() {
            return Err(BackendError::Api {
                status: status.as_u16(),
                message: body.chars().take(300).collect(),
            });
        }
        let r: ChatResponse =
            serde_json::from_str(&body).map_err(|e| BackendError::BadResponse(e.to_string()))?;
        let choice = r
            .choices
            .into_iter()
            .next()
            .ok_or_else(|| BackendError::BadResponse("no choices".into()))?;
        if choice.finish_reason.as_deref() == Some("length") {
            return Err(BackendError::BadResponse("hit max_tokens".into()));
        }
        let text = choice.message.content.unwrap_or_default();
        let usage = r
            .usage
            .map(|u| Usage {
                input_tokens: u.prompt_tokens,
                output_tokens: u.completion_tokens,
                ..Usage::default()
            })
            .unwrap_or_default();
        Ok(Completion {
            raw: strip_think(&text).trim().to_string(),
            usage,
            latency: start.elapsed(),
            needs_escalation: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_merges_extra() {
        let b = OpenAiCompat::new(OpenAiCompatConfig {
            base_url: "http://x".into(),
            model: "qwen".into(),
            max_tokens: 256,
            temperature: Some(0.0),
            api_key_env: None,
            api_key_file: None,
            extra: Some(json!({"chat_template_kwargs": {"enable_thinking": false}})),
        })
        .unwrap();
        let p = b.payload(&Prompt {
            system: "s".into(),
            user: "u".into(),
        });
        assert_eq!(p["messages"][0]["role"], "system");
        assert_eq!(p["temperature"], 0.0);
        assert_eq!(p["chat_template_kwargs"]["enable_thinking"], false);
    }

    #[test]
    fn strips_think_blocks() {
        assert_eq!(
            strip_think("<think>\nhmm\n</think>\nls -la").trim(),
            "ls -la"
        );
        assert_eq!(strip_think("ls -la"), "ls -la");
    }
}
