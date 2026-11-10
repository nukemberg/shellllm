//! Daemon-side context: git state, a capped directory listing, installed
//! tools. Cached per cwd for a few seconds; every probe has a hard timeout so
//! a huge repo can't stall a keypress. See docs/DESIGN.md §7.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tokio::process::Command;

use crate::config::ContextConfig;
use crate::validate::binaries::Resolver;

const TTL: Duration = Duration::from_secs(5);
const PROBE_TIMEOUT: Duration = Duration::from_millis(150);
const LS_MAX: usize = 40;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DirContext {
    pub git_branch: Option<String>,
    pub git_dirty: Option<usize>,
    pub ls: Vec<String>,
    pub ls_truncated: bool,
    pub tools: Vec<String>,
}

impl DirContext {
    pub fn render(&self) -> String {
        let mut s = String::new();
        if let Some(b) = &self.git_branch {
            s.push_str(&format!("git branch: {b}"));
            match self.git_dirty {
                Some(0) => s.push_str(" (clean)"),
                Some(n) => s.push_str(&format!(" ({n} changed files)")),
                None => {}
            }
            s.push('\n');
        }
        if !self.ls.is_empty() {
            s.push_str(&format!(
                "files in cwd{}: {}\n",
                if self.ls_truncated {
                    " (truncated)"
                } else {
                    ""
                },
                self.ls.join(" ")
            ));
        }
        if !self.tools.is_empty() {
            s.push_str(&format!("installed tools: {}\n", self.tools.join(" ")));
        }
        s
    }
}

pub struct ContextCache {
    entries: Mutex<HashMap<PathBuf, (Instant, DirContext)>>,
}

impl Default for ContextCache {
    fn default() -> Self {
        ContextCache {
            entries: Mutex::new(HashMap::new()),
        }
    }
}

impl ContextCache {
    pub async fn get(&self, cwd: &Path, cfg: &ContextConfig) -> DirContext {
        if let Some((t, c)) = self.entries.lock().unwrap().get(cwd)
            && t.elapsed() < TTL
        {
            return c.clone();
        }
        let c = collect(cwd, cfg).await;
        let mut e = self.entries.lock().unwrap();
        if e.len() > 256 {
            e.clear();
        }
        e.insert(cwd.to_path_buf(), (Instant::now(), c.clone()));
        c
    }
}

async fn run(cwd: &Path, prog: &str, args: &[&str]) -> Option<String> {
    let child = Command::new(prog)
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let out = tokio::time::timeout(PROBE_TIMEOUT, child.wait_with_output())
        .await
        .ok()?
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

async fn git(cwd: &Path) -> (Option<String>, Option<usize>) {
    // symbolic-ref works before the first commit; rev-parse covers detached HEAD.
    let branch = async {
        match run(cwd, "git", &["symbolic-ref", "--short", "-q", "HEAD"]).await {
            Some(b) => Some(b),
            None => run(cwd, "git", &["rev-parse", "--short", "HEAD"])
                .await
                .map(|sha| format!("(detached at {})", sha.trim())),
        }
    };
    // --no-optional-locks: never contend with the user's own git commands.
    let status = run(
        cwd,
        "git",
        &["--no-optional-locks", "status", "--porcelain"],
    );
    let (b, s) = tokio::join!(branch, status);
    let b = b.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    if b.is_none() {
        return (None, None);
    }
    (b, s.map(|s| s.lines().count()))
}

fn list_dir(cwd: &Path) -> (Vec<String>, bool) {
    let Ok(rd) = std::fs::read_dir(cwd) else {
        return (vec![], false);
    };
    let mut names: Vec<String> = rd
        .filter_map(Result::ok)
        // Dot-entries are mostly tool clutter; not worth the tokens.
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .map(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                format!("{n}/")
            } else {
                n
            }
        })
        .collect();
    names.sort();
    let truncated = names.len() > LS_MAX;
    names.truncate(LS_MAX);
    (names, truncated)
}

/// Config tool list, filtered to what's actually on PATH.
pub fn installed_tools(cfg: &ContextConfig) -> Vec<String> {
    let r = Resolver::new(
        &std::env::var("PATH").unwrap_or_default(),
        std::iter::empty(),
        std::iter::empty(),
        Path::new("/"),
    );
    cfg.tools.iter().filter(|t| r.exists(t)).cloned().collect()
}

pub async fn collect(cwd: &Path, cfg: &ContextConfig) -> DirContext {
    let git_fut = async {
        if cfg.include_git {
            git(cwd).await
        } else {
            (None, None)
        }
    };
    let ls_fut = async {
        if cfg.include_ls {
            let p = cwd.to_path_buf();
            tokio::task::spawn_blocking(move || list_dir(&p))
                .await
                .unwrap_or_default()
        } else {
            (vec![], false)
        }
    };
    let ((git_branch, git_dirty), (ls, ls_truncated)) = tokio::join!(git_fut, ls_fut);
    DirContext {
        git_branch,
        git_dirty,
        ls,
        ls_truncated,
        tools: installed_tools(cfg),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn collects_git_and_ls() {
        let dir = std::env::temp_dir().join(format!("shellllm-ctx-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a.txt"), "x").unwrap();
        let git_ok = std::process::Command::new("git")
            .args(["init", "-q", "-b", "trunk"])
            .current_dir(&dir)
            .status()
            .is_ok_and(|s| s.success());
        let cfg = ContextConfig {
            tools: vec!["sh".into(), "definitely-not-installed-xyz".into()],
            ..ContextConfig::default()
        };
        let c = collect(&dir, &cfg).await;
        assert!(c.ls.contains(&"a.txt".to_string()) && c.ls.contains(&"sub/".to_string()));
        assert_eq!(c.tools, vec!["sh"]);
        if git_ok {
            assert_eq!(c.git_branch.as_deref(), Some("trunk"));
            assert_eq!(c.git_dirty, Some(1)); // a.txt untracked; empty sub/ ignored
        }
        let r = c.render();
        assert!(r.contains("files in cwd") && r.contains("installed tools: sh"));
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn non_repo_has_no_git() {
        let c = collect(Path::new("/"), &ContextConfig::default()).await;
        assert!(c.git_branch.is_none());
    }

    #[tokio::test]
    async fn toggles_respected() {
        let cfg = ContextConfig {
            include_ls: false,
            include_git: false,
            ..ContextConfig::default()
        };
        let c = collect(Path::new("/tmp"), &cfg).await;
        assert!(c.ls.is_empty() && c.git_branch.is_none());
    }
}
