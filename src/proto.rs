//! Wire protocol between `shellllm ask` and the daemon: one NDJSON request,
//! one NDJSON response per connection. See docs/DESIGN.md §2.

use serde::{Deserialize, Serialize};

pub const VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Shell {
    Fish,
    Nu,
    Zsh,
    Bash,
}

impl Shell {
    pub fn as_str(self) -> &'static str {
        match self {
            Shell::Fish => "fish",
            Shell::Nu => "nu",
            Shell::Zsh => "zsh",
            Shell::Bash => "bash",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub v: u32,
    pub shell: Shell,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell_version: Option<String>,
    pub buffer: String,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_cmd: Option<String>,
    /// Most recent last.
    #[serde(default)]
    pub history: Vec<String>,
    /// Aliases and functions known to the shell; `None` means use the daemon's cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_names: Option<Vec<String>>,
    /// (name, definition). Used on this machine only, never part of a prompt.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(default)]
    pub dry_run: bool,
    /// Stream several candidates (one `Suggestion` per line) instead of one answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggest: Option<Suggest>,
}

/// Who answers a suggest request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Suggest {
    /// Past answers and tiers on this machine only: cheap enough to run on every pause.
    Local,
    /// The remaining tiers.
    Remote,
    /// Say what the command line in the buffer does. This machine only.
    /// `source` is then `ok`, `problem`, `note` or `try` (a better command).
    Explain,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Suggestion {
    pub command: String,
    /// `history`, or the model that wrote it.
    pub source: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Attempt {
    pub tier: usize,
    pub ms: u64,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Answered by a model on this machine.
    #[serde(default)]
    pub local: bool,
    #[serde(default)]
    pub tokens_in: u64,
    #[serde(default)]
    pub tokens_out: u64,
    #[serde(default)]
    pub tokens_cached: u64,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Response {
    pub v: u32,
    #[serde(default)]
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<usize>,
    #[serde(default)]
    pub attempts: Vec<Attempt>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Set when no usable command was produced, or `command` is best-effort.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// `dry_run` only: exact provider request bodies, after redaction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<serde_json::Value>,
}

impl Response {
    pub fn error(msg: impl Into<String>) -> Self {
        Response {
            v: VERSION,
            error: Some(msg.into()),
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_round_trip() {
        let r = Request {
            v: VERSION,
            shell: Shell::Nu,
            shell_version: Some("0.117.0".into()),
            buffer: "list big files".into(),
            cwd: "/tmp".into(),
            exit_code: Some(1),
            last_cmd: Some("ls -Z".into()),
            history: vec!["a".into(), "b\nmulti".into()],
            known_names: None,
            aliases: vec![],
            session: Some("nu:1".into()),
            dry_run: false,
            suggest: None,
        };
        let line = serde_json::to_string(&r).unwrap();
        assert!(!line.contains('\n'), "must be one NDJSON line");
        assert_eq!(serde_json::from_str::<Request>(&line).unwrap(), r);
    }

    #[test]
    fn minimal_request_parses() {
        let r: Request =
            serde_json::from_str(r#"{"v":1,"shell":"fish","buffer":"x","cwd":"/"}"#).unwrap();
        assert!(r.history.is_empty() && r.exit_code.is_none() && !r.dry_run);
    }

    #[test]
    fn response_round_trip() {
        let r = Response {
            v: VERSION,
            command: "fd -S +100m".into(),
            tier: Some(0),
            attempts: vec![Attempt {
                tier: 0,
                ms: 600,
                ok: true,
                tokens_in: 120,
                ..Default::default()
            }],
            tags: vec!["destructive".into()],
            ..Default::default()
        };
        let line = serde_json::to_string(&r).unwrap();
        assert_eq!(serde_json::from_str::<Response>(&line).unwrap(), r);
    }
}
