//! "Does every command in the pipeline exist?" A deliberately rough tokenizer:
//! good enough to catch hallucinated binaries (`fdd`, `ripgrep`), tolerant of
//! what it doesn't understand (unknown constructs are skipped, not failed).

use std::collections::HashSet;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use crate::proto::Shell;

/// Words after which the next word is a command.
const PREFIX_WORDS: &[&str] = &[
    "if",
    "while",
    "until",
    "not",
    "and",
    "or",
    "time",
    "command",
    "builtin",
    "exec",
    "else",
    "!",
    "sudo",
    "doas",
    "env",
    "nohup",
    "nice",
    "ionice",
    "caffeinate",
    "timeout",
    "watch",
    "xargs",
    "begin",
];
/// POSIX-family keywords. In fish/nu they're ordinary words, so e.g. a bash
/// `do` inside a fish loop surfaces as "command not found: do".
const POSIX_PREFIX_WORDS: &[&str] = &["then", "do", "elif"];
const POSIX_SKIP_WORDS: &[&str] = &["fi", "done", "esac", "[[", "]]"];
/// Stage-starting words that are syntax, not commands; skip the whole stage.
const SKIP_WORDS: &[&str] = &[
    "end", "for", "case", "switch", "function", "select", "in", "def", "let", "mut", "const", "{",
    "}", "[", "return", "break", "continue",
];

/// Split a command line into the first word of every pipeline/sequence stage,
/// including those inside `(...)` / `$(...)` substitutions.
pub fn command_words(cmd: &str, shell: Shell) -> Vec<String> {
    commands(cmd, shell)
        .into_iter()
        .map(|mut words| words.swap_remove(0))
        .collect()
}

/// Like `command_words`, with each command's arguments after it.
pub fn commands(cmd: &str, shell: Shell) -> Vec<Vec<String>> {
    let mut stages: Vec<Vec<String>> = vec![vec![]];
    let mut word = String::new();
    let mut chars = cmd.chars().peekable();
    let mut brace_depth = 0usize;
    let flush = |word: &mut String, stages: &mut Vec<Vec<String>>| {
        if !word.is_empty() {
            stages.last_mut().unwrap().push(std::mem::take(word));
        }
    };
    while let Some(c) = chars.next() {
        if brace_depth > 0 {
            // Inside nu closures / fish brace expansion / bash groups: skip.
            match c {
                '{' => brace_depth += 1,
                '}' => brace_depth -= 1,
                _ => {}
            }
            continue;
        }
        match c {
            '\'' | '"' => {
                // Quoted text is part of a word; never a command boundary.
                word.push(c);
                let mut escaped = false;
                for q in chars.by_ref() {
                    word.push(q);
                    if c == '"' && q == '\\' && !escaped {
                        escaped = true;
                        continue;
                    }
                    if q == c && !escaped {
                        break;
                    }
                    escaped = false;
                }
            }
            '\\' => {
                word.push(c);
                if let Some(n) = chars.next() {
                    word.push(n);
                }
            }
            '#' if word.is_empty() => break, // comment
            // bash/zsh: `(` glued to a word is a zsh glob qualifier
            // (`*.jpeg(N)`), a bash extglob (`!(x)`) or an array (`a=(x y)`),
            // never a command. Substitutions (`$(`, `<(`, `>(`, zsh `=(`) are.
            '(' if matches!(shell, Shell::Bash | Shell::Zsh)
                && !word.is_empty()
                && !word.ends_with(['$', '<', '>'])
                && word != "=" =>
            {
                word.push(c);
                let mut depth = 1usize;
                for q in chars.by_ref() {
                    word.push(q);
                    match q {
                        '(' => depth += 1,
                        ')' => depth -= 1,
                        _ => {}
                    }
                    if depth == 0 {
                        break;
                    }
                }
            }
            '{' if word.is_empty() || shell == Shell::Nu => {
                flush(&mut word, &mut stages);
                brace_depth = 1;
            }
            '|' | ';' | '&' | '\n' | '(' | ')' => {
                // `$(` starts a substitution: drop the `$`.
                if c == '(' && word == "$" {
                    word.clear();
                }
                // `foo(...)` mid-word (fish `a(b)`): treat as boundary anyway.
                flush(&mut word, &mut stages);
                // `>|`, `&>`, `2>&1`: redirections, not boundaries.
                let prev_redirect = stages
                    .last()
                    .and_then(|s| s.last())
                    .is_some_and(|w| w.ends_with('>') || w.ends_with('<'));
                if (c == '&' || c == '|') && prev_redirect {
                    continue;
                }
                if c == '&' && chars.peek() == Some(&'>') {
                    continue;
                }
                stages.push(vec![]);
            }
            c if c.is_whitespace() => flush(&mut word, &mut stages),
            _ => word.push(c),
        }
    }
    flush(&mut word, &mut stages);

    let mut out = Vec::new();
    for stage in stages {
        let mut words = stage.into_iter().peekable();
        while let Some(w) = words.next() {
            let bare = w.trim_start_matches('^');
            let posix = matches!(shell, Shell::Bash | Shell::Zsh);
            if SKIP_WORDS.contains(&bare) || (posix && POSIX_SKIP_WORDS.contains(&bare)) {
                break;
            }
            // VAR=value prefix assignments.
            if is_assignment(bare) {
                continue;
            }
            if PREFIX_WORDS.contains(&bare) || (posix && POSIX_PREFIX_WORDS.contains(&bare)) {
                // Skip option flags of prefix commands (`sudo -u x`, `timeout 5`).
                while let Some(n) = words
                    .next_if(|n| n.starts_with('-') || n.parse::<f64>().is_ok() || is_assignment(n))
                {
                    // Flags that take a value: `sudo -u user`, `xargs -I {}`.
                    if matches!(n.as_str(), "-u" | "-g" | "-n" | "-I") {
                        words.next();
                    }
                }
                continue;
            }
            if bare.starts_with('$') || bare.starts_with('-') || bare.is_empty() {
                break; // variables as commands, stray flags: can't judge
            }
            // Nu literals / expressions: numbers, ranges, lists, records, strings.
            if bare.starts_with([
                '"', '\'', '`', '[', '0', '1', '2', '3', '4', '5', '6', '7', '8', '9',
            ]) {
                break;
            }
            // Redirection operators or targets at stage start.
            if bare.starts_with(['>', '<']) {
                break;
            }
            let mut full = vec![bare.to_string()];
            full.extend(words);
            out.push(full);
            break;
        }
    }
    out
}

fn is_assignment(w: &str) -> bool {
    match w.split_once('=') {
        Some((name, _)) => {
            !name.is_empty()
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                && !name.starts_with(|c: char| c.is_ascii_digit())
        }
        None => false,
    }
}

fn is_executable(p: &Path) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Resolves a command word the way the shell would, minus aliases we don't know.
pub struct Resolver {
    path: Vec<PathBuf>,
    builtins: HashSet<String>,
    known: HashSet<String>,
    cwd: PathBuf,
    home: Option<PathBuf>,
}

impl Resolver {
    pub fn new(
        path_var: &str,
        builtins: impl IntoIterator<Item = String>,
        known: impl IntoIterator<Item = String>,
        cwd: &Path,
    ) -> Self {
        Resolver {
            path: std::env::split_paths(path_var).collect(),
            builtins: builtins.into_iter().collect(),
            known: known.into_iter().collect(),
            cwd: cwd.to_path_buf(),
            home: std::env::var_os("HOME").map(PathBuf::from),
        }
    }

    pub fn exists(&self, word: &str) -> bool {
        if self.builtins.contains(word) || self.known.contains(word) {
            return true;
        }
        if word.contains('/') {
            let p = match (word.strip_prefix("~/"), &self.home) {
                (Some(rest), Some(h)) => h.join(rest),
                _ => self.cwd.join(word),
            };
            return is_executable(&p);
        }
        self.path.iter().any(|d| is_executable(&d.join(word)))
    }

    /// Unknown command words, in order, deduplicated.
    pub fn unknown(&self, cmd: &str, shell: Shell) -> Vec<String> {
        let mut seen = HashSet::new();
        command_words(cmd, shell)
            .into_iter()
            .filter(|w| !self.exists(w) && seen.insert(w.clone()))
            .collect()
    }
}

/// Builtins, keywords and default functions, asked from the shell itself once.
pub fn shell_builtins(shell: Shell) -> Vec<String> {
    let (prog, args): (&str, &[&str]) = match shell {
        Shell::Fish => ("fish", &["--no-config", "-c", "builtin -n; functions -an"]),
        Shell::Bash => (
            "bash",
            &["--norc", "--noprofile", "-c", "compgen -b; compgen -k"],
        ),
        Shell::Zsh => (
            "zsh",
            &[
                "-f",
                "-c",
                "print -l ${(k)builtins} ${(k)reswords} ${(k)functions}",
            ],
        ),
        Shell::Nu => (
            "nu",
            &[
                "--no-config-file",
                "-c",
                "help commands | get name | to text",
            ],
        ),
    };
    let Ok(out) = std::process::Command::new(prog).args(args).output() else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        // nu has multi-word commands ("str join"); the first word is what we see.
        .filter_map(|l| l.split_whitespace().next())
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(c: &str, s: Shell) -> Vec<String> {
        command_words(c, s)
    }

    #[test]
    fn pipelines_and_sequences() {
        assert_eq!(words("fd -e rs | xargs wc -l", Shell::Fish), ["fd", "wc"]);
        assert_eq!(
            words("make && ./run || echo fail", Shell::Bash),
            ["make", "./run", "echo"]
        );
        assert_eq!(words("a; b & c", Shell::Bash), ["a", "b", "c"]);
        assert_eq!(words("cmd 2>&1 | less", Shell::Bash), ["cmd", "less"]);
        assert_eq!(words("cmd &> log; tail log", Shell::Bash), ["cmd", "tail"]);
    }

    #[test]
    fn commands_keep_arguments() {
        assert_eq!(
            commands("sudo fd -e rs | xargs -n 1 wc -l", Shell::Bash),
            [vec!["fd", "-e", "rs"], vec!["wc", "-l"]]
        );
    }

    #[test]
    fn prefixes_assignments_substitutions() {
        assert_eq!(
            words("sudo -u root FOO=1 env BAR=2 rg x", Shell::Bash),
            ["rg"]
        );
        assert_eq!(words("echo $(date +%s)", Shell::Bash), ["echo", "date"]);
        assert_eq!(
            words("echo (git rev-parse HEAD)", Shell::Fish),
            ["echo", "git"]
        );
        assert_eq!(
            words("not test -f x; and rm x", Shell::Fish),
            ["test", "rm"]
        );
        assert_eq!(words("timeout 5 curl x", Shell::Bash), ["curl"]);
    }

    #[test]
    fn quotes_and_comments() {
        assert_eq!(
            words("rg 'a|b' | head  # x | y", Shell::Fish),
            ["rg", "head"]
        );
        assert_eq!(words(r#"echo "a; b" | wc"#, Shell::Bash), ["echo", "wc"]);
    }

    #[test]
    fn nu_closures_and_caret() {
        assert_eq!(
            words(
                "ls | where size > 1mb | each {|f| ^du -sh $f.name }",
                Shell::Nu
            ),
            ["ls", "where", "each"]
        );
        assert_eq!(words("^find . -name x", Shell::Nu), ["find"]);
        assert_eq!(words("let x = 3; $x | into string", Shell::Nu), ["into"]);
    }

    #[test]
    fn control_flow() {
        assert_eq!(words("for f in *.rs; echo $f; end", Shell::Fish), ["echo"]);
        assert_eq!(
            words("if test -d x; then ls x; fi", Shell::Bash),
            ["test", "ls"]
        );
    }

    #[test]
    fn posix_parens_glued_to_a_word_are_not_commands() {
        // zsh glob qualifiers, bash extglobs, array literals.
        assert_eq!(
            words(
                r#"for f in *.jpeg(N); do mv -n -- "$f" "${f%.jpeg}.jpg"; done"#,
                Shell::Zsh
            ),
            ["mv"]
        );
        assert_eq!(words("ls -l *(.om[1,3])", Shell::Zsh), ["ls"]);
        assert_eq!(words("rm -- !(*.rs|*.toml)", Shell::Bash), ["rm"]);
        assert_eq!(words("arr=(a b c); echo ${arr[1]}", Shell::Bash), ["echo"]);
        // Substitutions glued to a word still hold commands.
        assert_eq!(words("echo x$(date +%s)", Shell::Bash), ["echo", "date"]);
        assert_eq!(
            words("diff <(ls a) <(ls b)", Shell::Bash),
            ["diff", "ls", "ls"]
        );
        assert_eq!(words("vim =(curl -s x)", Shell::Zsh), ["vim", "curl"]);
        // fish `a(b)` is a substitution: unchanged.
        assert_eq!(words("echo x(date)", Shell::Fish), ["echo", "date"]);
    }

    #[test]
    fn bash_keywords_are_commands_in_fish() {
        assert_eq!(
            words("rg x | while read -r f; do echo $f; end", Shell::Fish),
            ["rg", "read", "do"]
        );
        assert_eq!(
            words("rg x | while read -r f; do echo $f; done", Shell::Bash),
            ["rg", "read", "echo"]
        );
    }

    #[test]
    fn resolver() {
        let dir = std::env::temp_dir().join(format!("shellllm-res-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("mytool");
        std::fs::write(&exe, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(dir.join("notexec"), "").unwrap();
        let r = Resolver::new(
            dir.to_str().unwrap(),
            ["echo".to_string()],
            ["myalias".to_string()],
            &dir,
        );
        assert!(r.exists("mytool") && r.exists("echo") && r.exists("myalias"));
        assert!(r.exists("./mytool"));
        assert!(!r.exists("notexec") && !r.exists("./notexec"));
        assert_eq!(
            r.unknown("mytool | fdd x | echo | fdd y", Shell::Fish),
            ["fdd"]
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn real_shell_builtins() {
        let b = shell_builtins(Shell::Bash);
        assert!(b.iter().any(|w| w == "cd") && b.iter().any(|w| w == "if"));
    }
}
