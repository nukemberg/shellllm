//! Prompt assembly. Static part is per dialect and cacheable; the user part
//! carries the variable context. See docs/DESIGN.md §5.
//!
//! History and last_cmd may hold secrets: the router passes every prompt
//! through `redact` (Router::outgoing) before it leaves the machine.

use crate::backend::Prompt;
use crate::config::ContextConfig;
use crate::knowledge::Example;
use crate::proto::{Request, Shell};
use crate::validate::binaries::Resolver;

const CONTRACT: &str = "\
You translate a natural-language request into exactly one shell command line.

Output contract:
- Reply with the command only, on a single line. No prose, no explanation, no markdown, no code fences.
- If the request needs several steps, chain them on one line with the shell's own operators.
- If the request is already a command, return it fixed or unchanged.
- Prefer safe, non-destructive variants. Never add sudo unless asked.
- Use tools from the \"installed tools\" context line when they fit better than POSIX classics
  (e.g. fd over find, rg over grep, eza over ls, jq for JSON). Otherwise use tools that ship with the OS.
- The context (cwd, files, git branch, history, last command) is there to make the command fit;
  use real file names from it instead of placeholders when the request refers to them.
- When the request is ambiguous, pick the most common interpretation; don't ask questions.
";

const FISH: &str = "\
Target shell: fish.
- Command substitution is (cmd) or $(cmd); never backticks. Never wrap the whole command in parentheses:
  `(cmd)` in command position is a fish syntax error.
- Chain with `; and` / `; or` / `;`, or `&&` / `||`. No `[[ ]]`; use `test`.
- Variables: `set -l name value`, export with `set -x`. One-off env: `env VAR=value cmd` or `VAR=value cmd`.
- No heredocs; pipe printf/echo into the command. No `$?`; use `$status`.
- Loops and conditionals end with `end`: `for f in *.log; gzip $f; end`, `if test -d build; rm -r build; end`.
- String/path helpers: `string replace`, `string split`, `path change-extension .jpg $f`, `path basename`.
Examples:
  request: delete all .orig files under here -> fd -e orig -X rm
  request: rename every .jpeg to .jpg -> for f in *.jpeg; mv $f (path change-extension .jpg $f); end
  request: show which process uses port 3000 -> lsof -nP -iTCP:3000 -sTCP:LISTEN
";

const NU: &str = "\
Target shell: nushell (nu).
- Prefer nushell built-ins over external tools: ls, open, save, where, select, sort-by, get, each, first, last,
  group-by, math sum, str, path, http get, from/to json|csv|yaml, ps, sys, date now.
- Data is structured tables: filter with `where size > 1mb`, `where modified > ((date now) - 7day)`,
  `where type == dir`. Durations: 1hr, 7day; sizes: 10kb, 1gb.
- Sequence with `;`. Boolean `and`/`or` only inside expressions. No `&&`/`||`.
- Substitution is (cmd); string interpolation is $\"text ($var)\". Closures: {|row| $row.name }.
- Run an external that shadows a built-in with ^, e.g. ^ls -la, ^find. Externals' text output: `lines`, `parse`, `from json`.
- No bash syntax: no $(...), no backticks, no `export`, no `[[ ]]`, no heredocs, no `2>/dev/null`
  (use `| complete` or `o+e>|`).
- `open` already parses json/csv/toml/yaml by extension: `open data.json | where age > 30`, never `| from json` after it.
  `save out.csv` converts by extension too.
- New columns: `insert`/`upsert` (`update` only changes an existing column). Counting values: `uniq --count`.
- Columns exist only on structured data. Output of external commands (^git, fd, ...) is text: use `lines`/`parse`
  or prefer the built-in (`ls **/*.rs` instead of `fd -e rs`).
- `ls` lists directories too; add `where type == file` when the request says files.
Examples:
  request: biggest 5 files here -> ls | where type == file | sort-by size --reverse | first 5
  request: env vars containing PATH -> $env | transpose name value | where name =~ PATH
  request: total size of the downloads folder -> ls -a ~/Downloads | get size | math sum
  request: count files by extension -> ls | where type == file | get name | path parse | get extension | uniq --count
  request: add a column with each file's extension -> ls | insert ext {|f| $f.name | path parse | get extension }
";

const BASH: &str = "Target shell: bash.\n";
const ZSH: &str = "Target shell: zsh.\n";

/// Static per shell + config, so it stays byte-identical and cacheable.
pub fn system_prompt(shell: Shell, ctx: &ContextConfig) -> String {
    let dialect = match shell {
        Shell::Fish => FISH,
        Shell::Nu => NU,
        Shell::Bash => BASH,
        Shell::Zsh => ZSH,
    };
    let mut s = format!("{CONTRACT}\n{dialect}");
    if !ctx.hints.is_empty() {
        s.push_str("\nUser preferences:\n");
        for h in &ctx.hints {
            s.push_str(&format!("- {h}\n"));
        }
    }
    s
}

/// Empty buffer after a failed command means "fix the last command" (US4).
pub fn is_fix_mode(req: &Request) -> bool {
    req.buffer.trim().is_empty()
        && req.exit_code.is_some_and(|c| c != 0)
        && req
            .last_cmd
            .as_deref()
            .is_some_and(|c| !c.trim().is_empty())
}

pub fn user_block(req: &Request, ctx: &ContextConfig) -> String {
    user_block_with(req, ctx, "")
}

/// `dir` is the rendered daemon-side context (git, ls, tools).
pub fn user_block_with(req: &Request, ctx: &ContextConfig, dir: &str) -> String {
    let mut s = String::new();
    s.push_str(&format!("shell: {}", req.shell.as_str()));
    if let Some(v) = &req.shell_version {
        s.push_str(&format!(" {v}"));
    }
    s.push('\n');
    s.push_str(&format!("os: {}\n", os_name()));
    if let Some(p) = package_manager() {
        s.push_str(&format!("package manager: {p}\n"));
    }
    s.push_str(&format!("cwd: {}\n", req.cwd));
    s.push_str(dir);
    if let Some(last) = req.last_cmd.as_deref().filter(|c| !c.trim().is_empty()) {
        s.push_str(&format!("last command: {last}\n"));
    }
    if let Some(code) = req.exit_code {
        s.push_str(&format!("last exit code: {code}\n"));
    }
    let n = ctx.history_lines.min(req.history.len());
    if n > 0 {
        s.push_str("recent history (oldest first):\n");
        for h in &req.history[req.history.len() - n..] {
            s.push_str(&format!("  {}\n", h.replace('\n', " ")));
        }
    }
    if is_fix_mode(req) {
        s.push_str("\nrequest: the last command failed; return a corrected command that does what it was meant to do.\n");
    } else {
        s.push_str(&format!("\nrequest: {}\n", req.buffer.trim()));
    }
    s
}

/// `linux (Arch Linux, like arch)`: the distribution decides the package manager.
fn os_name() -> &'static str {
    static NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    NAME.get_or_init(|| {
        let release = std::fs::read_to_string("/etc/os-release").unwrap_or_default();
        os_label(std::env::consts::OS, &release)
    })
}

/// The system one, so "install x" does not become `pip install x`.
fn package_manager() -> Option<&'static str> {
    static PM: std::sync::OnceLock<Option<&'static str>> = std::sync::OnceLock::new();
    *PM.get_or_init(|| {
        let r = Resolver::new(
            &std::env::var("PATH").unwrap_or_default(),
            [],
            [],
            std::path::Path::new("/"),
        );
        [
            "pacman",
            "apt",
            "dnf",
            "zypper",
            "apk",
            "xbps-install",
            "brew",
        ]
        .into_iter()
        .find(|p| r.exists(p))
    })
}

fn os_label(os: &str, release: &str) -> String {
    let field = |k: &str| {
        release.lines().find_map(|l| {
            let v = l.strip_prefix(k)?.strip_prefix('=')?.trim_matches('"');
            (!v.is_empty()).then(|| v.to_string())
        })
    };
    match (field("PRETTY_NAME"), field("ID_LIKE")) {
        (Some(name), Some(like)) => format!("{os} ({name}, like {like})"),
        (Some(name), None) => format!("{os} ({name})"),
        _ => os.to_string(),
    }
}

/// For tiers with `context = "minimal"`: nothing about the directory, history or
/// previous tiers. In fix mode the failed command is the request, so it stays.
pub fn build_minimal(req: &Request, ctx: &ContextConfig, tools: &[String]) -> Prompt {
    let mut r = req.clone();
    r.cwd = String::new();
    r.history.clear();
    if !is_fix_mode(req) {
        r.last_cmd = None;
        r.exit_code = None;
    }
    let dir = match tools {
        [] => String::new(),
        t => format!("installed tools: {}\n", t.join(" ")),
    };
    Prompt {
        system: system_prompt(req.shell, ctx),
        user: user_block_with(&r, ctx, &dir).replacen("cwd: \n", "", 1),
    }
}

/// Reference examples go before the request, which stays last.
pub fn with_examples(base: &Prompt, title: &str, examples: &[Example]) -> Prompt {
    if examples.is_empty() {
        return base.clone();
    }
    let mut block = format!("\n{title}\n");
    for e in examples {
        block.push_str(&format!(
            "  {} -> {}\n",
            e.request.replace('\n', " "),
            e.command.replace('\n', " ")
        ));
    }
    let at = base.user.rfind("\nrequest: ").unwrap_or(base.user.len());
    Prompt {
        system: base.system.clone(),
        user: format!("{}{block}{}", &base.user[..at], &base.user[at..]),
    }
}

/// Ask for a short list instead of one command.
pub fn as_list(base: &Prompt, n: usize) -> Prompt {
    Prompt {
        system: base.system.clone(),
        user: format!(
            "{}\nAnswer format override: up to {n} alternative command lines that each do the whole request, \
             best first, one per line. Fewer is fine. No numbering, no prose.\n",
            base.user
        ),
    }
}

pub fn build(req: &Request, ctx: &ContextConfig, dir: &str) -> Prompt {
    Prompt {
        system: system_prompt(req.shell, ctx),
        user: user_block_with(req, ctx, dir),
    }
}

/// Escalation prompt: same request plus the rejected attempt and why.
pub fn with_rejection(base: &Prompt, rejected: &str, reason: &str) -> Prompt {
    Prompt {
        system: base.system.clone(),
        user: format!(
            "{}\nA previous answer was rejected by validation.\nrejected: {rejected}\nreason: {reason}\nReturn a corrected command.\n",
            base.user
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::VERSION;

    fn req() -> Request {
        Request {
            v: VERSION,
            shell: Shell::Fish,
            shell_version: None,
            buffer: "list big files".into(),
            cwd: "/tmp".into(),
            exit_code: Some(0),
            last_cmd: Some("git sttaus".into()),
            history: (1..=15).map(|i| format!("cmd{i}")).collect(),
            known_names: None,
            aliases: vec![],
            session: None,
            dry_run: false,
            suggest: None,
        }
    }

    #[test]
    fn user_block_has_capped_history() {
        let u = user_block(&req(), &ContextConfig::default());
        assert!(u.contains("request: list big files"));
        assert!(u.contains("cmd15") && u.contains("cmd6") && !u.contains("cmd5\n"));
        assert!(u.contains("last command: git sttaus"));
    }

    #[test]
    fn fix_mode() {
        let mut r = req();
        r.buffer = "  ".into();
        assert!(!is_fix_mode(&r), "exit 0 is not fix mode");
        r.exit_code = Some(1);
        assert!(is_fix_mode(&r));
        assert!(user_block(&r, &ContextConfig::default()).contains("last command failed"));
    }

    #[test]
    fn os_label_names_the_distribution() {
        assert_eq!(
            os_label("linux", "NAME=x\nPRETTY_NAME=\"Omarchy\"\nID_LIKE=arch\n"),
            "linux (Omarchy, like arch)"
        );
        assert_eq!(os_label("macos", ""), "macos");
    }

    #[test]
    fn minimal_has_no_local_context() {
        let mut r = req();
        r.cwd = "/home/me/secret-project".into();
        let c = ContextConfig::default();
        let u = build_minimal(&r, &c, &["fd".into()]).user;
        assert!(u.contains("request: list big files") && u.contains("installed tools: fd"));
        for leak in ["secret-project", "cwd", "cmd15", "git sttaus", "exit code"] {
            assert!(!u.contains(leak), "{leak} in {u}");
        }
        // Fix mode: the failed command is the request.
        r.buffer = String::new();
        r.exit_code = Some(1);
        let u = build_minimal(&r, &c, &[]).user;
        assert!(u.contains("git sttaus") && !u.contains("cmd15"));
    }

    #[test]
    fn examples_go_before_the_request() {
        let ex = [Example {
            request: "big files".into(),
            command: "fd -S +1g".into(),
        }];
        let base = build(&req(), &ContextConfig::default(), "");
        let u = with_examples(&base, "examples:", &ex).user;
        assert!(u.find("big files -> fd -S +1g").unwrap() < u.find("request: list big").unwrap());
        assert_eq!(with_examples(&base, "examples:", &[]).user, base.user);
    }

    #[test]
    fn hints_go_to_system_prompt() {
        let ctx = ContextConfig {
            hints: vec!["prefer fd over find".into()],
            ..ContextConfig::default()
        };
        assert!(system_prompt(Shell::Fish, &ctx).contains("- prefer fd over find"));
    }

    #[test]
    fn system_prompt_is_stable_per_shell() {
        let c = ContextConfig::default();
        assert_eq!(system_prompt(Shell::Nu, &c), system_prompt(Shell::Nu, &c));
        assert_ne!(system_prompt(Shell::Nu, &c), system_prompt(Shell::Fish, &c));
    }
}
