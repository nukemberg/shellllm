//! Model output is untrusted. Clean it before it reaches a terminal buffer.
//! See SPEC §6 and docs/DESIGN.md §8.3.

#[derive(Debug, PartialEq, Eq)]
pub enum SanitizeError {
    Empty,
    MultiLine,
}

impl std::fmt::Display for SanitizeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SanitizeError::Empty => f.write_str("model returned an empty command"),
            SanitizeError::MultiLine => f.write_str("model returned a multi-line command"),
        }
    }
}

impl std::error::Error for SanitizeError {}

/// Strip a surrounding markdown code fence or inline backticks, if present.
pub fn strip_fences(s: &str) -> &str {
    let t = s.trim();
    if let Some(rest) = t.strip_prefix("```") {
        // Drop the info string (```fish) up to the first newline.
        let body = rest.split_once('\n').map_or("", |(_, b)| b);
        return body.trim_end().strip_suffix("```").unwrap_or(body).trim();
    }
    if t.len() >= 2 && t.starts_with('`') && t.ends_with('`') && !t[1..t.len() - 1].contains('`') {
        return t[1..t.len() - 1].trim();
    }
    t
}

/// Remove ANSI escape sequences and control characters; reject multi-line output.
pub fn sanitize_command(raw: &str) -> Result<String, SanitizeError> {
    let joined = join_continuations(strip_fences(raw))?;
    let s = joined.as_str();
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => skip_escape(&mut chars),
            '\u{9b}' => skip_csi(&mut chars), // 8-bit CSI
            '\n' | '\r' => return Err(SanitizeError::MultiLine),
            '\t' => out.push(' '),
            c if c.is_control() => {}
            // Zero-width characters hide in a command.
            '\u{200b}'..='\u{200f}' | '\u{2060}' | '\u{feff}' => {}
            // Bidi overrides/isolates can disguise what a command does.
            '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => {}
            c => out.push(c),
        }
    }
    let out = out.trim().to_string();
    if out.is_empty() {
        return Err(SanitizeError::Empty);
    }
    Ok(out)
}

/// Models sometimes wrap a long pipeline over several lines. Rejoin lines that
/// continue a pipeline (`|` at the start or end) or end in a backslash; any
/// other line break means several commands, which we reject.
fn join_continuations(s: &str) -> Result<String, SanitizeError> {
    let lines: Vec<&str> = s
        .split(['\n', '\r'])
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let mut out = String::new();
    for (i, line) in lines.iter().enumerate() {
        if i > 0 {
            let prev = lines[i - 1];
            let continues = line.starts_with('|') || prev.ends_with('|') || prev.ends_with('\\');
            // `||` at a line start is a boolean chain, not a pipe.
            if !continues || line.starts_with("||") {
                return Err(SanitizeError::MultiLine);
            }
            if out.ends_with('\\') {
                out.pop();
            }
            out = out.trim_end().to_string();
            out.push(' ');
        }
        out.push_str(line);
    }
    Ok(out)
}

fn skip_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    match chars.next() {
        Some('[') => skip_csi(chars),
        // OSC / DCS / APC / PM / SOS: run until BEL or ST (ESC \).
        Some(']' | 'P' | '_' | '^' | 'X') => {
            while let Some(c) = chars.next() {
                if c == '\u{7}' {
                    break;
                }
                if c == '\u{1b}' && chars.peek() == Some(&'\\') {
                    chars.next();
                    break;
                }
            }
        }
        // Two-char escapes (ESC c, ESC 7, ...): already consumed.
        _ => {}
    }
}

fn skip_csi(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    // Parameter/intermediate bytes 0x20-0x3f, then one final byte 0x40-0x7e.
    for c in chars.by_ref() {
        if ('\u{40}'..='\u{7e}').contains(&c) {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_command_passes() {
        assert_eq!(sanitize_command("  ls -la \n").unwrap(), "ls -la");
    }

    #[test]
    fn strips_fences() {
        assert_eq!(
            sanitize_command("```fish\nfd -e rs\n```").unwrap(),
            "fd -e rs"
        );
        assert_eq!(sanitize_command("```\nfd -e rs\n```").unwrap(), "fd -e rs");
        assert_eq!(sanitize_command("`rg foo`").unwrap(), "rg foo");
    }

    #[test]
    fn keeps_inner_backticks() {
        assert_eq!(sanitize_command("echo `date` x").unwrap(), "echo `date` x");
    }

    #[test]
    fn strips_escapes_and_controls() {
        let s = "ls\u{1b}[31m -la\u{1b}[0m\u{7}\u{1b}]0;title\u{7} \u{0}x";
        assert_eq!(sanitize_command(s).unwrap(), "ls -la x");
        assert_eq!(sanitize_command("a\u{9b}2Jb").unwrap(), "ab");
        assert_eq!(sanitize_command("rm\u{202e}fr-").unwrap(), "rmfr-");
    }

    #[test]
    fn joins_wrapped_pipelines() {
        assert_eq!(
            sanitize_command("ps\n| where mem > 1gb\n| sort-by mem").unwrap(),
            "ps | where mem > 1gb | sort-by mem"
        );
        assert_eq!(
            sanitize_command("fd -e rs |\n  xargs wc -l").unwrap(),
            "fd -e rs | xargs wc -l"
        );
        assert_eq!(
            sanitize_command("tar -czf a.tgz \\\n  dir").unwrap(),
            "tar -czf a.tgz dir"
        );
        assert_eq!(
            sanitize_command("```nu\nls\n| first 3\n```").unwrap(),
            "ls | first 3"
        );
    }

    #[test]
    fn rejects_multiline_and_empty() {
        assert_eq!(
            sanitize_command("ls\nrm -rf /"),
            Err(SanitizeError::MultiLine)
        );
        assert_eq!(sanitize_command("a\rb"), Err(SanitizeError::MultiLine));
        assert_eq!(sanitize_command("```\n```"), Err(SanitizeError::Empty));
        assert_eq!(sanitize_command("\u{1b}[0m"), Err(SanitizeError::Empty));
    }
}
