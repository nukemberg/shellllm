//! Prompt assembly. Static part is per dialect and cacheable; the user part
//! carries the variable context. See docs/DESIGN.md §5.
//!
//! History and last_cmd may hold secrets: the router passes every prompt
//! through `redact` (Router::outgoing) before it leaves the machine.

use crate::backend::Prompt;
use crate::config::ContextConfig;
use crate::proto::{Request, Shell};

const CONTRACT: &str = "\
You translate a natural-language request into exactly one shell command.

Output contract:
- Reply with the command only, on a single line. No prose, no explanation, no markdown, no code fences.
- If the request cannot be done in one line, chain steps with the shell's own operators.
- If the request is already a command, return it fixed or unchanged.
- Prefer safe, non-destructive variants. Never add sudo unless asked.
- Use only tools that are commonly installed unless the context lists others.
";

const FISH: &str = "\
Target shell: fish.
- Command substitution is (cmd) or $(cmd); never backticks.
- Use `and` / `or` / `;` or `&&` / `||`; no `[[ ]]`, use `test`.
- Variables: set -l name value; no `VAR=value cmd` exports with `export`, use `env VAR=value cmd` or `set -x`.
- No heredocs; use printf or echo piped into the command.
- Loops: for x in (cmd); ...; end
";

const NU: &str = "\
Target shell: nushell (nu).
- Prefer nushell built-ins over external tools: ls, open, where, select, sort-by, get, each, str, path, http get, from/to json.
- Data is structured: filter with `where size > 1mb`, `where modified > ((date now) - 7day)`.
- Command chaining is `;` or `and`/`or` between booleans; there is no `&&` / `||` in nu before 0.100 semantics, use `;` to sequence.
- Substitution is (cmd); string interpolation is $\"text ($var)\".
- Run an external that shadows a built-in with ^, e.g. ^ls, ^find.
- No bash syntax: no $(...), no backticks, no `export`, no `[[ ]]`, no heredocs.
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
    s.push_str(&format!("os: {}\n", std::env::consts::OS));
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
            session: None,
            dry_run: false,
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
