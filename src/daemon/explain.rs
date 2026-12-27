//! What an existing command line does, in a line or two. Facts first (tool
//! managers, tldr, `whatis`, shell help); a local model only for the arguments.
//! Nothing here reaches a remote tier. See docs/DESIGN.md §15.

use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;
use tokio::sync::mpsc;

use super::router::Router;
use crate::backend::{Backend, Prompt};
use crate::installed;
use crate::knowledge::Example;
use crate::proto::{Request, Shell, Suggestion};
use crate::validate::binaries::commands;
use crate::validate::danger;

const PROBE_TIMEOUT: Duration = Duration::from_millis(300);
const NOTE_MAX: usize = 160;
const ABOUT_MAX: usize = 80;

const SYSTEM: &str = "\
You explain a shell command line to the person typing it.
Reply with one plain sentence of at most 14 words that says what this exact line does,
starting with a verb. Name the files, hosts or packages it uses. No markdown, no advice.
If the line is unfinished or you do not know an option or subcommand in it, reply only: ?
";

fn line(source: &str, text: impl Into<String>, tags: Vec<String>) -> Suggestion {
    Suggestion {
        command: text.into(),
        source: source.into(),
        tags,
        error: None,
    }
}

/// The line without a last word that is still being typed.
fn finished(line: &str) -> &str {
    if line.ends_with(char::is_whitespace) {
        return line;
    }
    line.rfind(char::is_whitespace).map_or("", |i| &line[..i])
}

/// At most `max` characters, cut between words.
fn shortened(s: &str, max: usize) -> String {
    let s = s.trim().trim_end_matches('.');
    let Some((end, _)) = s.char_indices().nth(max) else {
        return s.to_string();
    };
    let cut = s[..end].rfind(' ').unwrap_or(end);
    format!("{}…", &s[..cut])
}

/// The line's words with its alias replaced, when that starts another program.
fn expanded(words: &[String], aliases: &[(String, String)]) -> Option<Vec<String>> {
    let (_, def) = aliases.iter().find(|(n, _)| *n == words[0])?;
    let mut out: Vec<String> = def.split_whitespace().map(String::from).collect();
    out.extend(words[1..].iter().cloned());
    (!out.is_empty()).then_some(out)
}

/// A model's answer as one clean line, or nothing.
fn note(raw: &str) -> Option<String> {
    let text: String = raw
        .lines()
        .next()?
        .chars()
        .filter(|c| !c.is_control() && *c != '`')
        .collect();
    let text = text.trim();
    let ok = text.chars().count() > 2 && text.chars().count() <= NOTE_MAX && !text.starts_with('?');
    ok.then(|| text.to_string())
}

async fn output(prog: &str, args: &[&str]) -> Option<String> {
    let child = Command::new(prog)
        .args(args)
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
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    (out.status.success() && !text.trim().is_empty()).then_some(text)
}

/// From the man page index, or the shell's own help for a builtin.
async fn described(tool: &str, shell: Shell) -> Option<String> {
    if tool.starts_with('-') {
        return None;
    }
    let text = match output("whatis", &["-s", "1,8", "--", tool]).await {
        Some(t) => t,
        None if shell == Shell::Bash => {
            output("bash", &["--norc", "-c", "help -d -- \"$1\"", "bash", tool]).await?
        }
        None => return None,
    };
    // `whatis d` also finds D: the name must be the same.
    text.lines().find_map(|l| {
        let (name, about) = l.split_once(" - ")?;
        (name.split_whitespace().next()? == tool).then(|| about.trim().to_string())
    })
}

fn explain_prompt(cmd: &str, about: &str, examples: &[Example]) -> Prompt {
    let mut user = String::new();
    if !about.is_empty() {
        user.push_str(&format!("about the tool: {about}\n"));
    }
    for e in examples.iter().take(8) {
        user.push_str(&format!("  {} -> {}\n", e.command, e.request));
    }
    user.push_str(&format!("\ncommand line: {cmd}\n"));
    Prompt {
        system: SYSTEM.into(),
        user,
    }
}

impl Router {
    pub(super) async fn explain(&self, req: &Request, tx: mpsc::Sender<Suggestion>) {
        let text = req.buffer.trim();
        let path = std::env::var("PATH").unwrap_or_default();
        if let Some(better) = installed::fix_self_update(text, &path) {
            let manager = better.split(' ').next().unwrap_or_default();
            let tool = text.split(' ').next().unwrap_or_default();
            let why = format!("{tool} was installed by {manager}, so it does not update itself");
            let _ = tx.send(line("problem", why, vec![])).await;
            let _ = tx.send(line("try", better, vec![])).await;
            return;
        }
        let stages = commands(text, req.shell);
        let Some(words) = stages.first() else { return };
        let tool = words[0].as_str();

        // Only what is certain: known names, documented options, finished words.
        let done = finished(&req.buffer);
        let builtins = self.builtins_for(req.shell).await;
        let resolver = self.resolver(req).await;
        let missing: Vec<String> = resolver
            .unknown(done, req.shell)
            .into_iter()
            .filter(|w| w != tool && !req.aliases.iter().any(|(n, _)| n == w))
            .collect();
        let aliased = req.aliases.iter().find(|(n, _)| n == tool);
        let options = if aliased.is_some() {
            Vec::new() // the alias may be another program
        } else {
            self.man.unknown(done, req.shell, &builtins).await
        };
        let mut problems = Vec::new();
        if !missing.is_empty() {
            problems.push(format!("command not found: {}", missing.join(", ")));
        }
        if !options.is_empty() {
            problems.push(format!("unknown option: {}", options.join(", ")));
        }
        if !problems.is_empty() {
            let _ = tx.send(line("problem", problems.join("; "), vec![])).await;
            return;
        }

        let real = expanded(words, &req.aliases);
        let page = real
            .as_ref()
            .and_then(|w| self.tldr.page(w))
            .or_else(|| self.tldr.page(words));
        let (title, about) = match &page {
            Some((title, about, _)) => (title.clone(), about.to_string()),
            None => (
                tool.to_string(),
                match (described(tool, req.shell).await, aliased) {
                    (Some(d), _) => d,
                    (None, Some((_, def))) => format!("alias for {def}"),
                    (None, None) => String::new(),
                },
            ),
        };
        let tags = if danger::is_destructive(text) {
            vec!["destructive".into()]
        } else {
            vec![]
        };
        let head = if about.is_empty() {
            title.clone()
        } else {
            format!("{title}: {}", shortened(&about, ABOUT_MAX))
        };
        if tx.send(line("ok", head, tags)).await.is_err() {
            return;
        }
        // A bare command needs no more, and about a tool nobody described a model
        // would only guess from its name.
        if about.is_empty() || stages.len() == 1 && words.len() <= title.split(' ').count() {
            return;
        }
        let examples = page.map_or(&[][..], |(_, _, ex)| ex);
        let shown = match &real {
            Some(w) if stages.len() == 1 => w.join(" "),
            _ => text.to_string(),
        };
        let prompt = self.outgoing(&explain_prompt(&shown, &about, examples));
        for (tier, backend) in self.tiers.iter().enumerate() {
            if !self.policies[tier].local {
                continue;
            }
            match backend.complete(&prompt).await {
                Ok(c) => {
                    if let Some(n) = note(&c.raw) {
                        let _ = tx.send(line("note", n, vec![])).await;
                    }
                    return;
                }
                Err(e) => eprintln!("explain: {}: {e}", backend.name()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_word_being_typed_is_not_judged() {
        assert_eq!(finished("tar --ext"), "tar");
        assert_eq!(finished("tar --ext "), "tar --ext ");
        assert_eq!(finished("tar"), "");
    }

    #[test]
    fn long_descriptions_are_cut_between_words() {
        assert_eq!(shortened("Archiving utility.", 80), "Archiving utility");
        assert_eq!(shortened("one two three", 9), "one two…");
        assert_eq!(shortened("שלום לכולם כאן", 11), "שלום לכולם…");
    }

    #[test]
    fn aliases_are_looked_through() {
        let a = [("d".to_string(), "docker".to_string())];
        let w = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        assert_eq!(expanded(&w("d ps"), &a), Some(w("docker ps")));
        assert_eq!(expanded(&w("ls"), &a), None);
    }

    #[test]
    fn notes_are_one_clean_line() {
        assert_eq!(note("Lists `x`.\x1b\nmore").as_deref(), Some("Lists x."));
        for bad in ["?", "", "? unknown", &"x".repeat(200)] {
            assert_eq!(note(bad), None);
        }
    }

    #[tokio::test]
    async fn builtins_have_a_description() {
        let d = described("export", Shell::Bash).await.unwrap();
        assert!(d.contains("export"), "{d}");
        assert_eq!(described("no-such-tool-xyz", Shell::Bash).await, None);
    }
}
