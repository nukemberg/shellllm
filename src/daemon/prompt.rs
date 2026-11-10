//! Prompt assembly. Static part is per dialect and cacheable; the user part
//! carries the variable context. See docs/DESIGN.md §5.
//!
//! M0 deliberately omits history and last_cmd: they may hold secrets and must
//! not leave the machine before the redactor exists (sl-15h.3).

use crate::backend::Prompt;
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

pub fn system_prompt(shell: Shell) -> String {
    let dialect = match shell {
        Shell::Fish => FISH,
        Shell::Nu => NU,
        Shell::Bash => BASH,
        Shell::Zsh => ZSH,
    };
    format!("{CONTRACT}\n{dialect}")
}

pub fn user_block(req: &Request) -> String {
    let mut s = String::new();
    s.push_str(&format!("shell: {}", req.shell.as_str()));
    if let Some(v) = &req.shell_version {
        s.push_str(&format!(" {v}"));
    }
    s.push('\n');
    s.push_str(&format!("os: {}\n", std::env::consts::OS));
    s.push_str(&format!("cwd: {}\n", req.cwd));
    if let Some(code) = req.exit_code {
        s.push_str(&format!("last exit code: {code}\n"));
    }
    s.push_str(&format!("\nrequest: {}\n", req.buffer.trim()));
    s
}

pub fn build(req: &Request) -> Prompt {
    Prompt {
        system: system_prompt(req.shell),
        user: user_block(req),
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

    #[test]
    fn user_block_excludes_history_until_redactor_exists() {
        let req = Request {
            v: VERSION,
            shell: Shell::Fish,
            shell_version: None,
            buffer: "list big files".into(),
            cwd: "/tmp".into(),
            exit_code: Some(0),
            last_cmd: Some("export TOKEN=sk-ant-secret".into()),
            history: vec!["curl -H 'Authorization: Bearer xyz'".into()],
            known_names: None,
            session: None,
            dry_run: false,
        };
        let u = user_block(&req);
        assert!(u.contains("request: list big files"));
        assert!(!u.contains("sk-ant") && !u.contains("Bearer"));
    }

    #[test]
    fn system_prompt_is_stable_per_shell() {
        assert_eq!(system_prompt(Shell::Nu), system_prompt(Shell::Nu));
        assert_ne!(system_prompt(Shell::Nu), system_prompt(Shell::Fish));
    }
}
