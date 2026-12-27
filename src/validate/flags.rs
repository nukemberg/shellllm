//! "Does this command have that option?" Small models invent flags that parse
//! fine (`fd --size-min`), so long options are looked up in the installed man
//! page. Only `man` runs, never the command itself. Anything without a man page
//! passes.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::process::Command;

use super::binaries::commands;
use crate::proto::Shell;

const TIMEOUT: Duration = Duration::from_millis(1500);

/// Their arguments include another program and its options, or have no useful page.
const SKIP: &[&str] = &[
    "bash",
    "sh",
    "zsh",
    "fish",
    "nu",
    "python",
    "python3",
    "node",
    "deno",
    "bun",
    "perl",
    "ruby",
    "ssh",
    "docker",
    "podman",
    "kubectl",
    "uv",
    "npx",
    "mise",
    "just",
    "make",
    "cargo",
    "npm",
    "flatpak",
    "toolbox",
    "distrobox",
    "strace",
    "systemd-run",
];

/// Tools whose options are single-dash words (`find -maxdepth`).
const SINGLE_DASH: &[&str] = &["find"];

#[derive(Default)]
pub struct ManPages {
    cache: Mutex<HashMap<String, Option<Arc<str>>>>,
}

async fn render(page: &str) -> Option<String> {
    let child = Command::new("man")
        .args(["-P", "cat", page])
        .env("MANWIDTH", "500")
        .env("MANPAGER", "cat")
        .env("LC_ALL", "C.UTF-8")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let out = tokio::time::timeout(TIMEOUT, child.wait_with_output())
        .await
        .ok()?
        .ok()?;
    if !out.status.success() {
        return None;
    }
    // BSD man overstrikes for bold/underline even when piped: drop "x\u{8}".
    let mut text = String::new();
    for c in String::from_utf8_lossy(&out.stdout).chars() {
        match c {
            '\u{8}' => {
                text.pop();
            }
            '\u{2010}' | '\u{2011}' | '\u{2212}' => text.push('-'),
            c => text.push(c),
        }
    }
    Some(text)
}

/// Is `flag` in the page? GNU tools accept unambiguous prefixes, so a prefix of
/// a documented option counts.
fn documented(text: &str, flag: &str, allow_prefix: bool) -> bool {
    text.match_indices(flag).any(|(i, _)| {
        let starts = !text[..i].ends_with(|c: char| c.is_alphanumeric() || c == '-');
        let ends = !text[i + flag.len()..].starts_with(|c: char| c.is_alphanumeric());
        starts && (ends || allow_prefix)
    })
}

fn long_flag_ok(text: &str, flag: &str) -> bool {
    if matches!(flag, "--help" | "--version")
        || documented(text, flag, true)
        // `ip --brief` is documented as `-brief`.
        || documented(text, &flag[1..], false)
    {
        return true;
    }
    // `--no-pager` documented as `--[no-]pager` or only as `--pager`.
    match flag.strip_prefix("--no-") {
        Some(rest) => {
            documented(text, &format!("--{rest}"), false)
                || text.contains(&format!("--[no-]{rest}"))
        }
        None => text.contains(&format!("--[no-]{}", &flag[2..])),
    }
}

impl ManPages {
    async fn page(&self, name: &str) -> Option<Arc<str>> {
        if let Some(p) = self.cache.lock().unwrap().get(name) {
            return p.clone();
        }
        let text = render(name).await.map(Arc::from);
        self.cache
            .lock()
            .unwrap()
            .insert(name.to_string(), text.clone());
        text
    }

    /// Options used in `cmd` that the tool's man page does not mention.
    /// Only POSIX-style options are understood, so nushell is not checked.
    pub async fn unknown(&self, cmd: &str, shell: Shell, builtins: &[String]) -> Vec<String> {
        let mut bad = Vec::new();
        if shell == Shell::Nu {
            return bad;
        }
        for words in commands(cmd, shell) {
            let tool = words[0].rsplit('/').next().unwrap_or_default();
            let plain = |s: &str| {
                !s.is_empty()
                    && s.chars()
                        .all(|c| c.is_ascii_alphanumeric() || "-_.+".contains(c))
            };
            if !plain(tool)
                || tool.starts_with('-')
                || SKIP.contains(&tool)
                || builtins.iter().any(|b| b == tool)
            {
                continue;
            }
            let single = SINGLE_DASH.contains(&tool);
            let flags: Vec<&str> = words[1..]
                .iter()
                .take_while(|w| {
                    !matches!(w.as_str(), "--" | "-exec" | "-execdir" | "-ok" | "-okdir")
                })
                .map(|w| w.split('=').next().unwrap_or(w))
                .filter(|w| {
                    let name = w.trim_start_matches('-');
                    (w.starts_with("--") || single && w.starts_with('-') && name.len() > 1)
                        && name.starts_with(|c: char| c.is_ascii_alphabetic())
                        && plain(name)
                })
                .collect();
            if flags.is_empty() {
                continue;
            }
            let mut text = String::new();
            // `git log --x`: git-log(1) first, then git(1) for global options.
            // Also `gh pr list`, and `git -C dir log`, where the subcommand is not first.
            let subs: Vec<&String> = words[1..]
                .iter()
                .filter(|w| !w.starts_with('-') && plain(w))
                .take(3)
                .collect();
            let mut pages: Vec<String> = subs.iter().map(|s| format!("{tool}-{s}")).collect();
            pages.extend(subs.windows(2).map(|p| format!("{tool}-{}-{}", p[0], p[1])));
            for page in pages {
                if let Some(p) = self.page(&page).await {
                    text.push_str(&p);
                }
            }
            if let Some(p) = self.page(tool).await {
                text.push_str(&p);
            }
            if text.is_empty() {
                continue;
            }
            for f in flags {
                let ok = if single && !f.starts_with("--") {
                    // -newermt and friends are documented as -newerXY.
                    f.starts_with("-newer") || documented(&text, f, false)
                } else {
                    long_flag_ok(&text, f)
                };
                if !ok {
                    bad.push(format!("{tool} {f}"));
                }
            }
        }
        bad
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str =
        "  -h, --human-readable  sizes\n  --[no-]color  x\n  -size n  y\n --sort=WORD";

    #[test]
    fn long_flags() {
        for ok in [
            "--human-readable",
            "--human",
            "--sort",
            "--color",
            "--no-color",
            "--help",
        ] {
            assert!(long_flag_ok(TEXT, ok), "{ok}");
        }
        for bad in ["--humans", "--sizes", "--readable", "--no-sizes"] {
            assert!(!long_flag_ok(TEXT, bad), "{bad}");
        }
    }

    #[tokio::test]
    async fn checks_against_installed_pages() {
        let m = ManPages::default();
        if m.page("find").await.is_none() || m.page("sort").await.is_none() {
            return; // no man pages here (CI images strip them)
        }
        let bad = |c: &'static str| m.unknown(c, Shell::Bash, &[]);
        assert_eq!(bad("find . -maxdepth 1 -sizes +1M").await, ["find -sizes"]);
        assert_eq!(
            bad("ls | sort --bogus-option").await,
            ["sort --bogus-option"]
        );
        assert!(
            bad("find . -type f -size +1M -name '*.rs'")
                .await
                .is_empty()
        );
        assert!(bad("sort -k2 -- --bogus-option").await.is_empty());
        for ok in [
            "git -C /tmp log --oneline",
            "find . -newermt yesterday -exec ls --color {} +",
            "ip --brief addr",
            "gh pr list --state open",
            "docker compose up --detach",
            "python3 x.py --verbose",
        ] {
            assert!(bad(ok).await.is_empty(), "{ok}");
        }
        assert!(bad("no-such-tool-xyz --whatever").await.is_empty());
    }
}
