//! Anthropic credentials. Resolution order (same as the official SDKs):
//! `ANTHROPIC_API_KEY` → `ANTHROPIC_AUTH_TOKEN` → 0600 key file → the `ant`
//! CLI's active OAuth profile. Tokens never appear in logs or error messages.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::BackendError;

/// Re-ask `ant` this often; it refreshes the token itself when near expiry.
const ANT_REFETCH: Duration = Duration::from_secs(10 * 60);
const ANT_TIMEOUT: Duration = Duration::from_secs(10);
const OAUTH_BETA: &str = "oauth-2025-04-20";

pub enum Auth {
    ApiKey(String),
    Bearer(String),
    Ant(Mutex<Option<(String, Instant)>>),
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.source())
    }
}

fn nonempty_env(var: &str) -> Option<String> {
    std::env::var(var)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Key file contents, if present; error if it exists but is readable by others.
pub fn read_key_file(key_file: &Path) -> Result<Option<String>, BackendError> {
    let Ok(meta) = fs::metadata(key_file) else {
        return Ok(None);
    };
    if meta.mode() & 0o077 != 0 {
        return Err(BackendError::NoKey(format!(
            "{} must not be readable by group/others (chmod 600)",
            key_file.display()
        )));
    }
    let k = fs::read_to_string(key_file)
        .map_err(|e| BackendError::NoKey(format!("{}: {e}", key_file.display())))?;
    Ok(Some(k.trim().to_string()).filter(|k| !k.is_empty()))
}

fn ant_available() -> bool {
    std::process::Command::new("ant")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

impl Auth {
    pub fn resolve(key_file: &Path) -> Result<Self, BackendError> {
        if let Some(k) = nonempty_env("ANTHROPIC_API_KEY") {
            return Ok(Auth::ApiKey(k));
        }
        if let Some(t) = nonempty_env("ANTHROPIC_AUTH_TOKEN") {
            return Ok(Auth::Bearer(t));
        }
        if let Some(k) = read_key_file(key_file)? {
            return Ok(Auth::ApiKey(k));
        }
        if ant_available() {
            return Ok(Auth::Ant(Mutex::new(None)));
        }
        Err(BackendError::NoKey(format!(
            "set ANTHROPIC_API_KEY, write the key to {} (chmod 600), or run `ant auth login`",
            key_file.display()
        )))
    }

    pub fn source(&self) -> &'static str {
        match self {
            Auth::ApiKey(_) => "api key",
            Auth::Bearer(_) => "ANTHROPIC_AUTH_TOKEN",
            Auth::Ant(_) => "ant OAuth profile",
        }
    }

    pub fn is_refreshable(&self) -> bool {
        matches!(self, Auth::Ant(_))
    }

    /// Forget a cached `ant` token (after a 401).
    pub fn invalidate(&self) {
        if let Auth::Ant(m) = self {
            *m.lock().unwrap() = None;
        }
    }

    async fn ant_token(
        &self,
        cell: &Mutex<Option<(String, Instant)>>,
    ) -> Result<String, BackendError> {
        if let Some((t, at)) = cell.lock().unwrap().as_ref()
            && at.elapsed() < ANT_REFETCH
        {
            return Ok(t.clone());
        }
        let child = tokio::process::Command::new("ant")
            .args(["auth", "print-credentials", "--access-token"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| BackendError::NoKey(format!("running ant: {e}")))?;
        let out = tokio::time::timeout(ANT_TIMEOUT, child.wait_with_output())
            .await
            .map_err(|_| BackendError::NoKey("ant auth print-credentials timed out".into()))?
            .map_err(|e| BackendError::NoKey(format!("running ant: {e}")))?;
        // Never echo stdout: it is the token.
        let token = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !out.status.success() || token.is_empty() || token.contains(char::is_whitespace) {
            return Err(BackendError::NoKey(
                "ant has no usable credentials; run `ant auth login`".into(),
            ));
        }
        *cell.lock().unwrap() = Some((token.clone(), Instant::now()));
        Ok(token)
    }

    /// Add auth headers to a request.
    pub async fn apply(
        &self,
        rb: reqwest::RequestBuilder,
    ) -> Result<reqwest::RequestBuilder, BackendError> {
        Ok(match self {
            Auth::ApiKey(k) => rb.header("x-api-key", k),
            Auth::Bearer(t) => rb.bearer_auth(t).header("anthropic-beta", OAUTH_BETA),
            Auth::Ant(cell) => {
                let t = self.ant_token(cell).await?;
                rb.bearer_auth(t).header("anthropic-beta", OAUTH_BETA)
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn key_file_permissions() {
        let p = std::env::temp_dir().join(format!("shellllm-key-{}", std::process::id()));
        fs::write(&p, "sk-test\n").unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(read_key_file(&p), Err(BackendError::NoKey(_))));
        fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read_key_file(&p).unwrap().as_deref(), Some("sk-test"));
        fs::remove_file(&p).unwrap();
        assert_eq!(read_key_file(&p).unwrap(), None);
    }

    #[test]
    fn debug_never_shows_secret() {
        let a = Auth::ApiKey("sk-ant-SECRET".into());
        assert!(!format!("{a:?}").contains("SECRET"));
    }

    #[tokio::test]
    async fn headers() {
        let c = reqwest::Client::new();
        let r = Auth::ApiKey("k1".into())
            .apply(c.get("http://x"))
            .await
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(r.headers()["x-api-key"], "k1");
        let r = Auth::Bearer("t1".into())
            .apply(c.get("http://x"))
            .await
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(r.headers()["authorization"], "Bearer t1");
        assert_eq!(r.headers()["anthropic-beta"], OAUTH_BETA);
    }
}
