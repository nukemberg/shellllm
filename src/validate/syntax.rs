//! Parse-only syntax check by the target shell itself. The command is passed
//! as an argv element or on stdin, never interpolated into a shell string, and
//! the shells run in no-execute / parse-only mode.

use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::proto::Shell;

const TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, PartialEq, Eq)]
pub enum Syntax {
    Ok,
    Error(String),
    /// Checker unavailable (shell not installed, timeout); don't fail the answer.
    Unknown(String),
}

/// Returns Ok, a parse error message, or Unknown if the check could not run.
pub async fn check(shell: Shell, cmd: &str) -> Syntax {
    let (prog, args, stdin): (&str, Vec<&str>, Option<&str>) = match shell {
        Shell::Fish => ("fish", vec!["--no-config", "--no-execute", "-c", cmd], None),
        Shell::Bash => ("bash", vec!["--norc", "--noprofile", "-n", "-c", cmd], None),
        Shell::Zsh => ("zsh", vec!["-f", "-n", "-c", cmd], None),
        // nu-check parses its piped input; prints true/false.
        Shell::Nu => (
            "nu",
            vec!["--no-config-file", "--stdin", "-c", "$in | nu-check"],
            Some(cmd),
        ),
    };
    let mut c = Command::new(prog);
    c.args(&args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = match c.spawn() {
        Ok(ch) => ch,
        Err(e) => return Syntax::Unknown(format!("{prog}: {e}")),
    };
    if let (Some(input), Some(mut pipe)) = (stdin, child.stdin.take()) {
        let _ = pipe.write_all(input.as_bytes()).await;
        drop(pipe);
    }
    let out = match tokio::time::timeout(TIMEOUT, child.wait_with_output()).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return Syntax::Unknown(format!("{prog}: {e}")),
        Err(_) => return Syntax::Unknown(format!("{prog}: syntax check timed out")),
    };
    let stderr = String::from_utf8_lossy(&out.stderr);
    let first_err = || {
        stderr
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("syntax error")
            .trim()
            .to_string()
    };
    match shell {
        Shell::Nu => match String::from_utf8_lossy(&out.stdout).trim() {
            "true" => Syntax::Ok,
            "false" => Syntax::Error("nu parse error".into()),
            other => Syntax::Unknown(format!("nu-check said {other:?}: {}", first_err())),
        },
        _ if out.status.success() => Syntax::Ok,
        _ => Syntax::Error(first_err()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn have(prog: &str) -> bool {
        std::process::Command::new(prog)
            .arg("--version")
            .output()
            .is_ok()
    }

    #[tokio::test]
    async fn fish_parse() {
        if !have("fish") {
            return;
        }
        assert_eq!(check(Shell::Fish, "ls | head -n 3").await, Syntax::Ok);
        assert!(matches!(
            check(Shell::Fish, "echo (date").await,
            Syntax::Error(_)
        ));
    }

    #[tokio::test]
    async fn bash_parse() {
        assert_eq!(check(Shell::Bash, "ls | head").await, Syntax::Ok);
        assert!(matches!(check(Shell::Bash, "ls |").await, Syntax::Error(_)));
    }

    #[tokio::test]
    async fn nu_parse() {
        if !have("nu") {
            return;
        }
        assert_eq!(check(Shell::Nu, "ls | where size > 1mb").await, Syntax::Ok);
        assert!(matches!(
            check(Shell::Nu, "ls | where (").await,
            Syntax::Error(_)
        ));
    }

    /// The invariant: checking a command must never run it.
    #[tokio::test]
    async fn never_executes() {
        let dir = std::env::temp_dir().join(format!("shellllm-noexec-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for shell in [Shell::Fish, Shell::Bash, Shell::Zsh, Shell::Nu] {
            let marker = dir.join(shell.as_str());
            let cmd = match shell {
                Shell::Nu => format!("touch {}", marker.display()),
                _ => format!(
                    "touch '{}'; echo hi > '{}'",
                    marker.display(),
                    marker.display()
                ),
            };
            let _ = check(shell, &cmd).await;
            assert!(!marker.exists(), "{} executed the command", shell.as_str());
        }
        std::fs::remove_dir_all(dir).ok();
    }
}
