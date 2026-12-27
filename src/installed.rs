//! What is known about this machine without asking a model: the user's aliases,
//! and which tool manager installed a program. Models answer "update foo" with
//! `foo update`, which a manager-installed foo refuses. See docs/DESIGN.md §14.

use std::path::{Path, PathBuf};

use crate::knowledge::tokens;

/// Words that ask for an update (English, Hebrew).
const UPDATE: &[&str] = &["update", "upgrade", "עדכן", "לעדכן", "תעדכן", "עדכון"];
const FILLER: &[&str] = &[
    "the", "my", "a", "app", "cli", "tool", "program", "please", "to", "latest", "newest",
    "version", "את",
];
/// Their `update` updates something else (packages, dependencies), not themselves.
const UPDATES_OTHERS: &[&str] = &[
    "brew",
    "bun",
    "cargo",
    "composer",
    "deno",
    "flatpak",
    "helm",
    "mise",
    "npm",
    "pip",
    "pipx",
    "pnpm",
    "poetry",
    "rustup",
    "terraform",
    "uv",
    "yarn",
];

/// Parses the output of `alias` in bash or zsh: `alias ll='ls -l'` or `ll='ls -l'`.
/// Definitions that span lines are skipped.
pub fn parse_aliases(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|l| {
            let l = l.strip_prefix("alias ").unwrap_or(l);
            let (name, def) = l.split_once('=')?;
            let def = match def.strip_prefix('\'') {
                Some(d) => d.strip_suffix('\'')?.replace(r"'\''", "'"),
                None => def.to_string(),
            };
            (!name.is_empty() && !def.is_empty()).then(|| (name.to_string(), def))
        })
        .collect()
}

/// Definitions of aliases that say what the request says: the request has every
/// word of the name (at least two), and no word that the alias does not have.
fn matching_aliases(query: &str, aliases: &[(String, String)]) -> Vec<String> {
    let tokens = |s: &str| tokens(&s.to_lowercase().replace("upgrade", "update"));
    let want = tokens(query);
    aliases
        .iter()
        .filter(|(name, def)| {
            let name = tokens(name);
            let mut all = tokens(def);
            all.extend(name.iter().cloned());
            name.len() >= 2
                && name.iter().all(|t| want.contains(t))
                && want.iter().all(|t| all.contains(t))
        })
        .map(|(_, def)| def.clone())
        .collect()
}

/// `update foo` -> `foo`, when that is all the request says.
fn update_target(query: &str) -> Option<String> {
    let lower = query.to_lowercase();
    let (verbs, rest): (Vec<&str>, Vec<&str>) = lower
        .split_whitespace()
        .filter(|w| !FILLER.contains(w))
        .partition(|w| UPDATE.contains(w));
    match (verbs.is_empty(), rest.as_slice()) {
        (false, [one]) => Some(one.to_string()),
        _ => None,
    }
}

/// The program on PATH is only a mise shim: it runs if mise has a version active
/// for the directory. `Some(true)` when mise at least has it installed.
pub fn mise_shim(program: &str, path_var: &str) -> Option<bool> {
    let found = std::env::split_paths(path_var)
        .map(|d| d.join(program))
        .find(|p| p.is_file())?;
    let shim = found.parent()?.file_name()? == "shims"
        && found.canonicalize().ok()?.file_name()? == "mise";
    shim.then(|| mise_dir().join("installs").join(program).is_dir())
}

fn mise_dir() -> PathBuf {
    std::env::var_os("MISE_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/share/mise")
        })
}

/// The command that updates `program`, if a tool manager installed the copy that runs.
fn manager_update(program: &str, path_var: &str, mise: &Path) -> Option<String> {
    if program.contains('/') || UPDATES_OTHERS.contains(&program) {
        return None;
    }
    let found = std::env::split_paths(path_var)
        .map(|d| d.join(program))
        .find(|p| p.is_file())?;
    let real = found.canonicalize().ok()?;
    let in_mise = mise.join("installs").join(program);
    if in_mise.is_dir() {
        let root = in_mise.canonicalize().ok()?;
        // The tool itself, a mise shim, or a wrapper script that goes through mise.
        if real.starts_with(root) || real.file_name()? == "mise" || is_mise_script(&real) {
            return Some(format!("mise upgrade {program}"));
        }
    }
    let parts: Vec<_> = real.iter().map(|c| c.to_string_lossy()).collect();
    let cellar = parts.iter().position(|c| c == "Cellar")?;
    Some(format!("brew upgrade {}", parts.get(cellar + 1)?))
}

fn is_mise_script(p: &Path) -> bool {
    const MAX: u64 = 64 * 1024;
    if !std::fs::metadata(p).is_ok_and(|m| m.len() <= MAX) {
        return false;
    }
    std::fs::read_to_string(p).is_ok_and(|s| {
        s.starts_with("#!") && s.split(|c: char| !c.is_alphanumeric()).any(|w| w == "mise")
    })
}

/// Commands that answer the request without a model, best first.
pub fn answers(query: &str, aliases: &[(String, String)], path_var: &str) -> Vec<String> {
    let mut out = matching_aliases(query, aliases);
    out.extend(update_target(query).and_then(|t| manager_update(&t, path_var, &mise_dir())));
    out
}

/// `foo update` -> what really updates foo, when a tool manager owns it.
pub fn fix_self_update(command: &str, path_var: &str) -> Option<String> {
    let words: Vec<&str> = command.split_whitespace().collect();
    match words.as_slice() {
        [tool, "update" | "upgrade" | "self-update"] => manager_update(tool, path_var, &mise_dir()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn aliases_parse() {
        let a = parse_aliases("alias g='git'\nalias f='fzf '\\''x'\\'''\nll='ls -l'\nz=zd\nbad\n");
        let want = [("g", "git"), ("f", "fzf 'x'"), ("ll", "ls -l"), ("z", "zd")];
        assert_eq!(a, want.map(|(n, d)| (n.to_string(), d.to_string())));
    }

    #[test]
    fn an_alias_needs_all_the_words() {
        let a = parse_aliases(
            "alias claude-update='sudo pacman -S claude-desktop'\nalias d='docker'\nalias update='x'",
        );
        for q in [
            "update claude",
            "Update Claude desktop",
            "claude update",
            "upgrade claude",
        ] {
            assert_eq!(
                matching_aliases(q, &a),
                ["sudo pacman -S claude-desktop"],
                "{q}"
            );
        }
        for q in [
            "update",
            "claude",
            "update claude settings",
            "docker update",
            "",
        ] {
            assert!(matching_aliases(q, &a).is_empty(), "{q}");
        }
    }

    #[test]
    fn update_target_is_the_whole_request() {
        assert_eq!(update_target("update claude").as_deref(), Some("claude"));
        assert_eq!(
            update_target("Upgrade gh to the latest version").as_deref(),
            Some("gh")
        );
        assert_eq!(update_target("לעדכן את codex").as_deref(), Some("codex"));
        for q in [
            "update",
            "claude",
            "update all npm packages",
            "update git remote url",
        ] {
            assert_eq!(update_target(q), None, "{q}");
        }
    }

    #[test]
    fn finds_the_manager() {
        let t = std::env::temp_dir().join(format!("shellllm-inst-{}", std::process::id()));
        std::fs::remove_dir_all(&t).ok();
        let exe = |p: &str, text: &str| {
            let p = t.join(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, text).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        };
        let mise = t.join("mise");
        for tool in ["direct", "shimmed", "wrapped", "native", "npm"] {
            exe(&format!("mise/installs/{tool}/1.0/{tool}"), "elf");
        }
        let bin = exe("bin/mise", "elf");
        std::fs::create_dir_all(t.join("shims")).unwrap();
        symlink(&bin, t.join("shims/shimmed")).unwrap();
        exe("bin/wrapped", "#!/bin/sh\nexec $(mise which wrapped)\n");
        // Another copy comes first on PATH and keeps a promise: not mise's.
        exe("bin/native", "#!/bin/sh\n# promise\n");
        let keg = exe("Cellar/fd-find/9.0/bin/fd", "elf");
        symlink(&keg, t.join("bin/fd")).unwrap();
        let path = std::env::join_paths(
            [
                "bin",
                "shims",
                "mise/installs/direct/1.0",
                "mise/installs/npm/1.0",
            ]
            .map(|d| t.join(d)),
        )
        .unwrap();
        assert!(mise_shim("shimmed", path.to_str().unwrap()).is_some());
        assert!(mise_shim("direct", path.to_str().unwrap()).is_none());
        let get = |p: &str| manager_update(p, path.to_str().unwrap(), &mise);
        for tool in ["direct", "shimmed", "wrapped"] {
            assert_eq!(get(tool), Some(format!("mise upgrade {tool}")));
        }
        assert_eq!(get("fd").as_deref(), Some("brew upgrade fd-find"));
        for tool in ["native", "npm", "missing"] {
            assert_eq!(get(tool), None, "{tool}");
        }
        std::fs::remove_dir_all(&t).ok();
    }
}
