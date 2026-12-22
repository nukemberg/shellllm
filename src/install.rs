//! `shellllm install <shell>`: write the integration where the shell loads it
//! at startup, so the user does not have to edit their config by hand.
//!
//! fish: a two-line loader in `conf.d/` that sources `shellllm init fish`, so
//! the snippet always matches the installed binary.
//! nu: the snippet itself in the first user autoload dir; nu parses sourced
//! files ahead of time, so it cannot load the output of a command. Re-run
//! after upgrading.
//! zsh, bash: no autoload dir, so a two-line block appended to the rc file.
//! The rest of that file is never rewritten.

use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

/// First line of every file we write; marks it safe to overwrite.
pub const MARKER: &str = "# Installed by `shellllm install`";

pub const FISH_SNIPPET: &str = include_str!("shells/shellllm.fish");
pub const NU_SNIPPET: &str = include_str!("shells/shellllm.nu");
pub const ZSH_SNIPPET: &str = include_str!("shells/shellllm.zsh");
pub const BASH_SNIPPET: &str = include_str!("shells/shellllm.bash");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Fish,
    Nu,
    Zsh,
    Bash,
}

impl Target {
    pub fn name(self) -> &'static str {
        match self {
            Target::Fish => "fish",
            Target::Nu => "nu",
            Target::Zsh => "zsh",
            Target::Bash => "bash",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Created,
    Updated,
    Unchanged,
}

/// What we write for `target`.
pub fn contents(target: Target) -> String {
    match target {
        Target::Fish => format!(
            "{MARKER}; remove this file to uninstall.\n\
             if status is-interactive; and command -q shellllm\n    \
             shellllm init fish | source\n\
             end\n"
        ),
        Target::Nu => format!(
            "{MARKER}; re-run it after upgrading, remove this file to uninstall.\n{NU_SNIPPET}"
        ),
        Target::Zsh | Target::Bash => format!(
            "{MARKER}; remove these two lines to uninstall.\n\
             if command -v shellllm >/dev/null; then eval \"$(shellllm init {})\"; fi\n",
            target.name()
        ),
    }
}

fn env_dir(var: &str) -> Option<PathBuf> {
    env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

/// Default install path for `target`.
pub fn default_path(target: Target) -> io::Result<PathBuf> {
    match target {
        Target::Fish => {
            // Same resolution as fish's $__fish_config_dir.
            let cfg = env_dir("XDG_CONFIG_HOME")
                .or_else(|| env_dir("HOME").map(|h| h.join(".config")))
                .ok_or_else(|| io::Error::other("neither XDG_CONFIG_HOME nor HOME is set"))?;
            Ok(cfg.join("fish/conf.d/shellllm.fish"))
        }
        Target::Nu => {
            // The autoload dir is platform- and env-dependent; ask nu itself.
            let out = Command::new("nu")
                .args(["-n", "-c", "$nu.user-autoload-dirs | first"])
                .output()
                .map_err(|e| io::Error::other(format!("running nu: {e} (use --path)")))?;
            let dir = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !out.status.success() || dir.is_empty() {
                return Err(io::Error::other(
                    "could not read $nu.user-autoload-dirs (use --path)",
                ));
            }
            Ok(PathBuf::from(dir).join("shellllm.nu"))
        }
        Target::Zsh => {
            // ZDOTDIR is often set in .zshenv without being exported: ask zsh.
            let dir = Command::new("zsh")
                .args(["-c", "print -rn -- ${ZDOTDIR:-$HOME}"])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).into_owned()))
                .filter(|p| p.is_absolute())
                .or_else(|| env_dir("ZDOTDIR"))
                .or_else(|| env_dir("HOME"))
                .ok_or_else(|| io::Error::other("HOME is not set (use --path)"))?;
            Ok(dir.join(".zshrc"))
        }
        Target::Bash => env_dir("HOME")
            .map(|h| h.join(".bashrc"))
            .ok_or_else(|| io::Error::other("HOME is not set (use --path)")),
    }
}

/// Write `body` to `path`. An existing file that we did not write is left
/// alone unless `force`.
pub fn write(path: &Path, body: &str, force: bool) -> io::Result<Outcome> {
    let existing = match fs::read_to_string(path) {
        Ok(s) => Some(s),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    if let Some(old) = &existing {
        if old == body {
            return Ok(Outcome::Unchanged);
        }
        if !old.starts_with(MARKER) && !force {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "{} exists and was not written by shellllm (use --force to overwrite)",
                    path.display()
                ),
            ));
        }
    }
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    // Write-then-rename so a shell starting meanwhile never sees half a file.
    let tmp = path.with_extension("shellllm-tmp");
    fs::write(&tmp, body)?;
    fs::rename(&tmp, path)?;
    Ok(if existing.is_some() {
        Outcome::Updated
    } else {
        Outcome::Created
    })
}

/// Add `block` (marker line + one line) to the rc file at `path`, or bring an
/// earlier copy of it up to date. Writes through symlinks (dotfile repos).
pub fn add_to_rc(path: &Path, block: &str) -> io::Result<Outcome> {
    let old = match fs::read(path) {
        Ok(b) => Some(b),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let bytes = old.as_deref().unwrap_or_default();
    let lines: Vec<&[u8]> = bytes.split_inclusive(|b| *b == b'\n').collect();
    let new = match lines.iter().position(|l| l.starts_with(MARKER.as_bytes())) {
        Some(i) => {
            let end = (i + 2).min(lines.len());
            [
                lines[..i].concat(),
                block.as_bytes().to_vec(),
                lines[end..].concat(),
            ]
            .concat()
        }
        None => {
            let sep: &[u8] = match bytes {
                [] => b"",
                [.., b'\n'] => b"\n",
                _ => b"\n\n",
            };
            [bytes, sep, block.as_bytes()].concat()
        }
    };
    if new == bytes {
        return Ok(Outcome::Unchanged);
    }
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(path, new)?;
    Ok(if old.is_some() {
        Outcome::Updated
    } else {
        Outcome::Created
    })
}

/// Whether `shellllm` resolves on $PATH; the snippets call it by name.
pub fn on_path() -> bool {
    use std::os::unix::fs::PermissionsExt;
    env::var_os("PATH").is_some_and(|p| {
        env::split_paths(&p).any(|d| {
            fs::metadata(d.join("shellllm"))
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        env::temp_dir().join(format!("shellllm-install-{}-{name}", std::process::id()))
    }

    #[test]
    fn create_update_unchanged() {
        let base = tmp("cycle");
        let p = base.join("conf.d/shellllm.fish");
        let body = contents(Target::Fish);
        assert_eq!(write(&p, &body, false).unwrap(), Outcome::Created);
        assert_eq!(write(&p, &body, false).unwrap(), Outcome::Unchanged);
        let newer = format!("{body}# v2\n");
        assert_eq!(write(&p, &newer, false).unwrap(), Outcome::Updated);
        assert_eq!(fs::read_to_string(&p).unwrap(), newer);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn foreign_file_needs_force() {
        let base = tmp("foreign");
        let p = base.join("shellllm.nu");
        fs::create_dir_all(&base).unwrap();
        fs::write(&p, "# my own stuff\n").unwrap();
        let body = contents(Target::Nu);
        let err = write(&p, &body, false).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&p).unwrap(), "# my own stuff\n");
        assert_eq!(write(&p, &body, true).unwrap(), Outcome::Updated);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn rc_block_is_appended_once_and_keeps_the_rest() {
        let base = tmp("rc");
        let p = base.join(".bashrc");
        fs::create_dir_all(&base).unwrap();
        fs::write(&p, "alias ll='ls -l'").unwrap();
        let block = contents(Target::Bash);
        assert_eq!(add_to_rc(&p, &block).unwrap(), Outcome::Updated);
        assert_eq!(add_to_rc(&p, &block).unwrap(), Outcome::Unchanged);
        let want = format!("alias ll='ls -l'\n\n{block}");
        assert_eq!(fs::read_to_string(&p).unwrap(), want);
        // An outdated block is replaced in place.
        fs::write(&p, format!("a\n{MARKER} v0\nold\nb\n")).unwrap();
        assert_eq!(add_to_rc(&p, &block).unwrap(), Outcome::Updated);
        assert_eq!(fs::read_to_string(&p).unwrap(), format!("a\n{block}b\n"));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn contents_carry_marker() {
        for t in [Target::Fish, Target::Nu, Target::Zsh, Target::Bash] {
            assert!(contents(t).starts_with(MARKER));
        }
        assert!(contents(Target::Nu).contains("__shellllm_widget"));
    }
}
