//! Secret redaction. Runs on every outgoing prompt at one choke point
//! (`Router::outgoing`). See docs/DESIGN.md §7.
//!
//! Errs towards over-redacting: a lost token of context is cheap, a leaked
//! credential is not.

use std::sync::LazyLock;

use regex::{Captures, Regex};

struct Rule {
    kind: &'static str,
    re: Regex,
    /// Capture group to replace; 0 = whole match. Lower groups are kept.
    group: usize,
}

fn rule(kind: &'static str, re: &str, group: usize) -> Rule {
    Rule {
        kind,
        re: Regex::new(re).expect("redact regex compiles"),
        group,
    }
}

static RULES: LazyLock<Vec<Rule>> = LazyLock::new(|| {
    vec![
        rule(
            "private-key",
            r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----.*?(-----END [A-Z ]*PRIVATE KEY-----|$)",
            0,
        ),
        rule("anthropic-key", r"\bsk-ant-[A-Za-z0-9_\-]{8,}", 0),
        rule("api-key", r"\bsk-(proj-)?[A-Za-z0-9_\-]{20,}", 0),
        rule(
            "github-token",
            r"\b(gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,})",
            0,
        ),
        rule("gitlab-token", r"\bglpat-[A-Za-z0-9_\-]{20,}", 0),
        rule("slack-token", r"\bxox[abprs]-[A-Za-z0-9\-]{10,}", 0),
        rule("aws-key-id", r"\b(AKIA|ASIA)[0-9A-Z]{16}\b", 0),
        rule("npm-token", r"\bnpm_[A-Za-z0-9]{30,}", 0),
        rule(
            "jwt",
            r"\beyJ[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}",
            0,
        ),
        // Header values: keep the header name.
        rule(
            "auth-header",
            r#"(?i)\b((?:proxy-)?authorization|x-api-key|api-key|cookie|set-cookie|x-auth-token)\s*:\s*([^'"\n]+)"#,
            2,
        ),
        // URL userinfo password: scheme://user:PASS@host
        rule(
            "url-password",
            r"([a-zA-Z][a-zA-Z0-9+.\-]*://[^\s:/@]+):([^\s@/]+)@",
            2,
        ),
        // Flags carrying secrets: --password=x, --token x, -p'x' (mysql-likes)
        rule(
            "secret-flag",
            r#"(?i)(--(?:password|passwd|pass|token|api-?key|secret|auth|access-key|secret-key|client-secret)(?:=|\s+))('[^']*'|"[^"]*"|\S+)"#,
            2,
        ),
        rule(
            "secret-flag",
            r"\b((?:mysql|mysqldump|mariadb)\b[^\n|;]*?\s-p)(\S+)",
            2,
        ),
        // NAME=value / set -x NAME value / $env.NAME = value, NAME looks secret
        rule(
            "secret-var",
            r#"(?i)\b([A-Z0-9_]*(?:SECRET|TOKEN|PASSWO?R?D|PASSWD|API_?KEY|ACCESS_?KEY|AUTH|CREDENTIALS?|PRIVATE_?KEY|_PASS)[A-Z0-9_]*\s*=\s*)('[^']*'|"[^"]*"|\S+)"#,
            2,
        ),
        rule(
            "secret-var",
            r#"(?i)(\bset\s+(?:-[a-zA-Z]+\s+)*[A-Z0-9_]*(?:SECRET|TOKEN|PASSWO?R?D|API_?KEY|ACCESS_?KEY|AUTH|CREDENTIALS?)[A-Z0-9_]*\s+)('[^']*'|"[^"]*"|\S+)"#,
            2,
        ),
    ]
});

static CANDIDATE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Za-z0-9+/_=\-]{20,}").expect("regex"));

fn shannon_bits(s: &str) -> f64 {
    let mut counts = [0u32; 256];
    for b in s.bytes() {
        counts[b as usize] += 1;
    }
    let n = s.len() as f64;
    counts
        .iter()
        .filter(|&&c| c > 0)
        .map(|&c| {
            let p = c as f64 / n;
            -p * p.log2()
        })
        .sum()
}

/// Random-looking tokens: long, mixed letters and digits, high entropy.
/// Pure hex (git SHAs, UUID parts) tops out at 4 bits/char and passes.
fn looks_random(tok: &str) -> bool {
    if tok.contains('/') && !tok.contains('+') {
        return false; // a path, not base64
    }
    let has_digit = tok.bytes().any(|b| b.is_ascii_digit());
    let has_upper = tok.bytes().any(|b| b.is_ascii_uppercase());
    let has_lower = tok.bytes().any(|b| b.is_ascii_lowercase());
    has_digit && has_lower && has_upper && shannon_bits(tok) > 4.2
}

fn mark(kind: &str) -> String {
    format!("«redacted:{kind}»")
}

pub fn redact(text: &str) -> String {
    let mut out = text.to_string();
    for r in RULES.iter() {
        out =
            r.re.replace_all(&out, |c: &Captures| {
                if r.group == 0 {
                    return mark(r.kind);
                }
                let whole = c.get(0).unwrap();
                let g = c.get(r.group).unwrap();
                // Already redacted by an earlier, more specific rule.
                if g.as_str().contains("«redacted") {
                    return whole.as_str().to_string();
                }
                let start = g.start() - whole.start();
                let end = g.end() - whole.start();
                let w = whole.as_str();
                format!("{}{}{}", &w[..start], mark(r.kind), &w[end..])
            })
            .into_owned();
    }
    CANDIDATE
        .replace_all(&out, |c: &Captures| {
            let t = &c[0];
            if looks_random(t) {
                mark("high-entropy")
            } else {
                t.to_string()
            }
        })
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gone(input: &str, secret: &str) {
        let r = redact(input);
        assert!(!r.contains(secret), "leaked {secret:?} in {r:?}");
        assert!(r.contains("«redacted"), "no marker in {r:?}");
    }

    #[test]
    fn token_shapes() {
        gone(
            "export ANTHROPIC_API_KEY=sk-ant-api03-abcDEF123456",
            "abcDEF123456",
        );
        gone("curl -H 'x-api-key: sk-ant-api03-xyzXYZ987'", "xyzXYZ987");
        gone(
            "gh auth login --with-token ghp_aB3dE5fG7hI9jK1lM3nO5pQ7",
            "ghp_aB3dE5",
        );
        gone(
            "git clone https://github_pat_11ABCDEFG0abcdefghij_klmn@github.com/x",
            "github_pat_11",
        );
        gone(
            "aws configure set aws_access_key_id AKIAIOSFODNN7EXAMPLE",
            "AKIAIOSFODNN7EXAMPLE",
        );
        gone("SLACK=xoxb-123456789012-abcdefghij", "xoxb-1234");
        gone(
            "echo eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U",
            "eyJhbGci",
        );
        gone(
            "cat <<EOF\n-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXk\n-----END OPENSSH PRIVATE KEY-----",
            "b3BlbnNzaC1rZXk",
        );
    }

    #[test]
    fn headers_flags_vars_urls() {
        let r = redact("curl -H 'Authorization: Bearer abc.def.ghi' https://x");
        assert!(r.contains("Authorization: «redacted:auth-header»'"), "{r}");
        gone("curl -H \"Cookie: session=deadbeefcafe\" x", "deadbeefcafe");
        gone("psql postgres://admin:hunter2@db:5432/app", "hunter2");
        gone("mytool --password=hunter2 --user bob", "hunter2");
        gone("mytool --token 'hunter2 two'", "hunter2");
        gone("mysql -u root -phunter2 db", "hunter2");
        gone("DB_PASSWORD=hunter2 ./run", "hunter2");
        gone("export GITHUB_TOKEN=\"hunter2\"", "hunter2");
        gone("set -gx OPENAI_API_KEY hunter2", "hunter2");
        gone("$env.MY_SECRET = 'hunter2'", "hunter2");
        // the variable name survives, the value doesn't
        assert!(redact("DB_PASSWORD=hunter2").starts_with("DB_PASSWORD=«redacted"));
    }

    #[test]
    fn high_entropy_strings() {
        gone(
            "tool --key Zx9Qm2Lp7Rt4Vw8Ny3Bk6Hd1",
            "Zx9Qm2Lp7Rt4Vw8Ny3Bk6Hd1",
        );
    }

    #[test]
    fn leaves_ordinary_commands_alone() {
        for c in [
            "fd -t f -S +100m --changed-within 1w",
            "git checkout 3f2a9c1e8b7d6a5f4e3d2c1b0a9f8e7d6c5b4a39",
            "cd /Users/me/code/some-project/src/components/very_long_name",
            "ls | where size > 1mb | sort-by modified",
            "docker run --rm -v $PWD:/work ubuntu:24.04 bash",
            "echo 550e8400-e29b-41d4-a716-446655440000",
            "rg --password-store foo",
            "kubectl get pods -n kube-system --sort-by=.metadata.creationTimestamp",
        ] {
            assert_eq!(redact(c), c);
        }
    }
}
