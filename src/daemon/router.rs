//! Tier router: ask tier N, validate, escalate on failure, within a time
//! budget. See docs/DESIGN.md §6.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use crate::backend::{AnyBackend, Backend, BackendError, Prompt};
use crate::config::{ContextConfig, ContextLevel, RouterConfig, TierConfig};
use crate::installed;
use crate::knowledge::{self, Example, Tldr};
use crate::log::Logger;
use crate::proto::{Attempt, Request, Response, Shell, Suggest, Suggestion, VERSION};
use crate::sanitize::sanitize_command;
use crate::validate::binaries::{Resolver, shell_builtins};
use crate::validate::flags::ManPages;
use crate::validate::syntax::{self, Syntax};
use crate::validate::{Verdict, danger};

use super::context::{ContextCache, DirContext};
use super::{prompt, redact};

/// Candidates asked for, and past answers offered, per suggest request.
const LIST_MAX: usize = 4;
const LEARNED_MAX: usize = 2;
/// Word overlap at which a past request counts as the same / as related.
const SAME: f32 = 0.6;
const RELATED: f32 = 0.2;

/// What a tier may see. Remote tiers can be kept to the bare request while a
/// local one gets everything: knowledge flows in, not out.
#[derive(Debug, Clone, Default)]
pub struct TierPolicy {
    pub local: bool,
    pub context: ContextLevel,
    pub examples: usize,
}

impl From<&TierConfig> for TierPolicy {
    fn from(t: &TierConfig) -> Self {
        TierPolicy {
            local: t.is_local(),
            context: t.context,
            examples: t.examples,
        }
    }
}

pub struct Router {
    pub(super) policies: Vec<TierPolicy>,
    pub(super) tldr: Tldr,
    log_db: Option<std::path::PathBuf>,
    pub(super) man: ManPages,
    pub(super) tiers: Vec<AnyBackend>,
    cfg: RouterConfig,
    ctx: ContextConfig,
    redact: bool,
    builtins: Mutex<HashMap<Shell, Arc<Vec<String>>>>,
    dir_cache: ContextCache,
    logger: Option<Logger>,
}

/// One tier's answer after sanitizing and validation.
struct Candidate {
    command: String,
    verdict: Verdict,
    syntax_ok: bool,
}

/// Models number lists even when told not to: `1. ls` -> `ls`.
fn unnumbered(line: &str) -> &str {
    let rest = line.trim_start_matches(|c: char| c.is_ascii_digit());
    match rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")) {
        Some(cmd) if rest.len() < line.len() => cmd,
        _ => line,
    }
}

impl Candidate {
    fn suggestion(self, source: &str) -> Suggestion {
        Suggestion {
            command: self.command,
            source: source.into(),
            tags: self.verdict.tags,
            error: None,
        }
    }
}

impl Router {
    pub fn new(tiers: Vec<AnyBackend>, cfg: RouterConfig) -> Self {
        assert!(!tiers.is_empty(), "router needs at least one tier");
        Router {
            policies: vec![TierPolicy::default(); tiers.len()],
            tldr: Tldr::default(),
            log_db: None,
            man: ManPages::default(),
            tiers,
            cfg,
            ctx: ContextConfig::default(),
            redact: true,
            builtins: Mutex::new(HashMap::new()),
            dir_cache: ContextCache::default(),
            logger: None,
        }
    }

    pub fn with_logger(mut self, logger: Logger) -> Self {
        self.logger = Some(logger);
        self
    }

    /// One policy per tier, in order.
    pub fn with_policies(mut self, p: Vec<TierPolicy>) -> Self {
        assert_eq!(p.len(), self.tiers.len());
        self.policies = p;
        self
    }

    pub fn with_tldr(mut self, t: Tldr) -> Self {
        self.tldr = t;
        self
    }

    /// Where past answers are read from, for local tiers.
    pub fn with_log_db(mut self, p: std::path::PathBuf) -> Self {
        self.log_db = Some(p);
        self
    }

    pub fn with_context(mut self, ctx: ContextConfig) -> Self {
        self.ctx = ctx;
        self
    }

    /// `privacy.redact`; on by default.
    pub fn with_redaction(mut self, on: bool) -> Self {
        self.redact = on;
        self
    }

    /// The single choke point: every prompt sent to (or shown as) a provider
    /// payload passes through here.
    pub(super) fn outgoing(&self, p: &Prompt) -> Prompt {
        if !self.redact {
            return p.clone();
        }
        Prompt {
            system: redact::redact(&p.system),
            user: redact::redact(&p.user),
        }
    }

    /// Pre-seed builtin names (tests, or to skip asking the shell).
    pub fn with_builtins(self, shell: Shell, names: Vec<String>) -> Self {
        self.builtins.lock().unwrap().insert(shell, Arc::new(names));
        self
    }

    pub fn first_tier(&self) -> &AnyBackend {
        &self.tiers[0]
    }

    /// Ask each shell for its builtins in the background so the first request doesn't pay.
    pub async fn prewarm(&self, shells: &[Shell]) {
        for s in shells {
            self.builtins_for(*s).await;
        }
    }

    pub(super) async fn builtins_for(&self, shell: Shell) -> Arc<Vec<String>> {
        if let Some(b) = self.builtins.lock().unwrap().get(&shell) {
            return b.clone();
        }
        let names = tokio::task::spawn_blocking(move || shell_builtins(shell))
            .await
            .unwrap_or_default();
        let names = Arc::new(names);
        self.builtins.lock().unwrap().insert(shell, names.clone());
        names
    }

    pub(super) async fn resolver(&self, req: &Request) -> Resolver {
        let builtins = self.builtins_for(req.shell).await;
        Resolver::new(
            &std::env::var("PATH").unwrap_or_default(),
            builtins.iter().cloned(),
            req.known_names.iter().flatten().cloned(),
            Path::new(&req.cwd),
        )
    }

    /// What the user wants, in words: the request, or the command to fix.
    fn query(req: &Request) -> &str {
        if prompt::is_fix_mode(req) {
            req.last_cmd.as_deref().unwrap_or_default()
        } else {
            &req.buffer
        }
    }

    /// Validated answers that need no model: the user's aliases, tool managers.
    async fn known(&self, req: &Request) -> Vec<Candidate> {
        let path = std::env::var("PATH").unwrap_or_default();
        let mut out: Vec<Candidate> = Vec::new();
        for command in installed::answers(Self::query(req), &req.aliases, &path) {
            if let Ok(c) = self.validate(req, &command).await
                && c.verdict.ok()
                && !out.iter().any(|o| o.command == c.command)
            {
                out.push(c);
            }
        }
        out
    }

    fn learned(&self, shell: Shell) -> Vec<Example> {
        let Some(db) = self.log_db.as_deref().filter(|p| p.exists()) else {
            return Vec::new();
        };
        match crate::log::open(db).and_then(|c| crate::log::learned(&c, shell)) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("reading past answers failed: {e:#}");
                Vec::new()
            }
        }
    }

    /// The prompt for one tier, limited to what that tier may see.
    async fn prompt_for(&self, tier: usize, req: &Request, dir: &DirContext) -> Prompt {
        let p = &self.policies[tier];
        let mut out = match p.context {
            ContextLevel::Full => prompt::build(req, &self.ctx, &dir.render()),
            ContextLevel::Minimal => prompt::build_minimal(req, &self.ctx, &dir.tools),
        };
        if p.examples == 0 {
            return out;
        }
        let query = Self::query(req);
        if p.local {
            let past = knowledge::similar(&self.learned(req.shell), query, p.examples, RELATED);
            out = prompt::with_examples(&out, "similar past requests on this machine:", &past);
        }
        let tldr = self
            .tldr
            .search(query, p.examples, &self.resolver(req).await);
        prompt::with_examples(
            &out,
            "reference examples (adapt the relevant ones, ignore the rest):",
            &tldr,
        )
    }

    /// Stream candidates. Every one passed validation; the caller dropping the
    /// receiver cancels the work.
    pub async fn suggest(&self, req: &Request, who: Suggest, tx: mpsc::Sender<Suggestion>) {
        if Self::query(req).trim().is_empty() {
            return;
        }
        if who == Suggest::Explain {
            return self.explain(req, tx).await;
        }
        if who == Suggest::Local {
            let known = self.known(req).await;
            if !known.is_empty() {
                for c in known {
                    if tx.send(c.suggestion("installed")).await.is_err() {
                        break;
                    }
                }
                return;
            }
        }
        let mut seen = std::collections::HashSet::new();
        if who == Suggest::Local {
            let past = self.learned(req.shell);
            for e in knowledge::similar(&past, Self::query(req), LEARNED_MAX, SAME) {
                if let Ok(c) = self.validate(req, &e.command).await
                    && c.verdict.ok()
                    && seen.insert(c.command.clone())
                    && tx.send(c.suggestion("history")).await.is_err()
                {
                    return;
                }
            }
        }
        let dir = self.dir_cache.get(Path::new(&req.cwd), &self.ctx).await;
        for (tier, backend) in self.tiers.iter().enumerate() {
            if self.policies[tier].local != (who == Suggest::Local) {
                continue;
            }
            let base = self.prompt_for(tier, req, &dir).await;
            let name = backend.name().to_string();
            let mut sent = 0;
            let result = match backend {
                AnyBackend::OpenAiCompat(b) => {
                    let p = self.outgoing(&prompt::as_list(&base, LIST_MAX));
                    let (line_tx, mut lines) = mpsc::channel::<String>(8);
                    let check = async {
                        while let Some(line) = lines.recv().await {
                            if let Ok(c) = self.validate(req, unnumbered(&line)).await
                                && c.verdict.ok()
                                && seen.insert(c.command.clone())
                            {
                                sent += 1;
                                if tx.send(c.suggestion(&name)).await.is_err() {
                                    break;
                                }
                            }
                        }
                        drop(lines);
                    };
                    tokio::join!(b.stream_lines(&p, line_tx), check).0
                }
                b => match b.complete(&self.outgoing(&base)).await {
                    Ok(c) => {
                        if let Ok(c) = self.validate(req, &c.raw).await
                            && c.verdict.ok()
                            && seen.insert(c.command.clone())
                        {
                            sent += 1;
                            let _ = tx.send(c.suggestion(&name)).await;
                        }
                        Ok(())
                    }
                    Err(e) => Err(e),
                },
            };
            if sent > 0 {
                return;
            }
            if let Err(e) = result {
                eprintln!("suggest: {name}: {e}");
                let error = Suggestion {
                    source: name,
                    error: Some(e.to_string()),
                    ..Default::default()
                };
                if tx.send(error).await.is_err() {
                    return;
                }
            }
        }
    }

    async fn validate(&self, req: &Request, raw: &str) -> Result<Candidate, String> {
        let mut command = sanitize_command(raw).map_err(|e| e.to_string())?;
        let path = std::env::var("PATH").unwrap_or_default();
        if let Some(fixed) = installed::fix_self_update(&command, &path) {
            command = fixed;
        }
        let mut verdict = Verdict::default();
        let syntax_ok = match syntax::check(req.shell, &command).await {
            Syntax::Ok | Syntax::Unknown(_) => true,
            Syntax::Error(e) => {
                verdict.failures.push(format!("syntax error: {e}"));
                false
            }
        };
        if prompt::is_fix_mode(req) && req.last_cmd.as_deref().map(str::trim) == Some(&command) {
            verdict
                .failures
                .push("this is the command that failed".into());
        }
        let unknown_flags = if self.cfg.check_flags && syntax_ok {
            let builtins = self.builtins_for(req.shell).await;
            self.man.unknown(&command, req.shell, &builtins).await
        } else {
            Vec::new()
        };
        if !unknown_flags.is_empty() {
            verdict
                .failures
                .push(format!("unknown option: {}", unknown_flags.join(", ")));
        }
        let resolver = self.resolver(req).await;
        let unknown = resolver.unknown(&command, req.shell);
        if !unknown.is_empty() {
            verdict
                .failures
                .push(format!("command not found: {}", unknown.join(", ")));
        }
        if danger::is_destructive(&command) {
            verdict.tags.push("destructive".into());
        }
        Ok(Candidate {
            command,
            verdict,
            syntax_ok,
        })
    }

    pub async fn answer(&self, req: &Request) -> Response {
        let resp = self.answer_unlogged(req).await;
        if let Some(l) = &self.logger {
            l.log(req, &resp);
        }
        resp
    }

    async fn answer_unlogged(&self, req: &Request) -> Response {
        let dir = self.dir_cache.get(Path::new(&req.cwd), &self.ctx).await;
        if req.dry_run {
            // Every tier: they may be allowed to see different things.
            let mut bodies = Vec::new();
            for (i, t) in self.tiers.iter().enumerate() {
                bodies.push(t.payload(&self.outgoing(&self.prompt_for(i, req, &dir).await)));
            }
            return Response {
                v: VERSION,
                payload: Some(bodies.into()),
                ..Default::default()
            };
        }
        if let Some(c) = self.known(req).await.into_iter().next() {
            return Response {
                v: VERSION,
                command: c.command,
                tags: c.verdict.tags,
                ..Default::default()
            };
        }
        let start = Instant::now();
        let budget = Duration::from_millis(self.cfg.max_total_ms);
        let mut attempts = Vec::new();
        let mut rejected: Option<(String, String)> = None;
        // Best rejected answer so far: prefer one that at least parses.
        let mut best: Option<(usize, Candidate)> = None;

        for (tier, backend) in self.tiers.iter().enumerate() {
            let Some(remaining) = budget.checked_sub(start.elapsed()) else {
                break;
            };
            let t0 = Instant::now();
            let mut prompt = self.prompt_for(tier, req, &dir).await;
            // An earlier tier's answer may quote local context: full tiers only.
            if let Some((command, reason)) = &rejected
                && self.policies[tier].context == ContextLevel::Full
            {
                prompt = prompt::with_rejection(&prompt, command, reason);
            }
            let sent = self.outgoing(&prompt);
            let result = tokio::time::timeout(remaining, backend.complete(&sent)).await;
            let mut attempt = Attempt {
                tier,
                local: self.policies[tier].local,
                model: Some(backend.name().to_string()),
                ..Default::default()
            };
            // Auth failures won't get better on the next tier (same key).
            let mut fatal = false;
            let outcome = match result {
                Err(_) => Err("time budget exhausted".to_string()),
                Ok(Err(e)) => {
                    fatal = matches!(
                        e,
                        BackendError::Api {
                            status: 401 | 403,
                            ..
                        } | BackendError::NoKey(_)
                    );
                    Err(e.to_string())
                }
                Ok(Ok(c)) => {
                    attempt.tokens_in = c.usage.input_tokens + c.usage.cache_write_tokens;
                    attempt.tokens_out = c.usage.output_tokens;
                    attempt.tokens_cached = c.usage.cache_read_tokens;
                    let mut v = self.validate(req, &c.raw).await;
                    // Self-report only matters if someone stronger is left to ask.
                    let more_tiers = tier + 1 < self.tiers.len();
                    if let Ok(cand) = &mut v
                        && c.needs_escalation
                        && more_tiers
                    {
                        cand.verdict
                            .failures
                            .push("model asked for escalation".into());
                    }
                    v
                }
            };
            attempt.ms = t0.elapsed().as_millis() as u64;
            match outcome {
                Ok(cand) if cand.verdict.ok() => {
                    attempt.ok = true;
                    attempts.push(attempt);
                    return Response {
                        v: VERSION,
                        command: cand.command,
                        tier: Some(tier),
                        attempts,
                        tags: cand.verdict.tags,
                        ..Default::default()
                    };
                }
                Ok(cand) => {
                    let reason = cand.verdict.failures.join("; ");
                    attempt.reason = Some(reason.clone());
                    if self.cfg.retry_with_reason {
                        rejected = Some((cand.command.clone(), reason));
                    }
                    let better = match &best {
                        None => true,
                        Some((_, b)) => cand.syntax_ok || !b.syntax_ok,
                    };
                    if better {
                        best = Some((tier, cand));
                    }
                }
                Err(reason) => attempt.reason = Some(reason),
            }
            attempts.push(attempt);
            if fatal {
                break;
            }
        }

        let summary = attempts
            .iter()
            .filter_map(|a| a.reason.as_deref())
            .collect::<Vec<_>>()
            .join(" | ");
        match best {
            Some((tier, cand)) => Response {
                v: VERSION,
                command: cand.command,
                tier: Some(tier),
                attempts,
                tags: cand.verdict.tags,
                note: Some("best effort: no tier passed validation".into()),
                error: Some(summary),
                payload: None,
            },
            None => Response {
                attempts,
                ..Response::error(summary)
            },
        }
    }
}
