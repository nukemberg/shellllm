//! Tier router: ask tier N, validate, escalate on failure, within a time
//! budget. See docs/DESIGN.md §6.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::backend::{AnyBackend, Backend, BackendError, Prompt};
use crate::config::{ContextConfig, RouterConfig};
use crate::log::Logger;
use crate::proto::{Attempt, Request, Response, Shell, VERSION};
use crate::sanitize::sanitize_command;
use crate::validate::binaries::{Resolver, shell_builtins};
use crate::validate::syntax::{self, Syntax};
use crate::validate::{Verdict, danger};

use super::context::ContextCache;
use super::{prompt, redact};

pub struct Router {
    tiers: Vec<AnyBackend>,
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

impl Router {
    pub fn new(tiers: Vec<AnyBackend>, cfg: RouterConfig) -> Self {
        assert!(!tiers.is_empty(), "router needs at least one tier");
        Router {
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
    fn outgoing(&self, p: &Prompt) -> Prompt {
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

    async fn builtins_for(&self, shell: Shell) -> Arc<Vec<String>> {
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

    async fn validate(&self, req: &Request, raw: &str) -> Result<Candidate, String> {
        let command = sanitize_command(raw).map_err(|e| e.to_string())?;
        let mut verdict = Verdict::default();
        let syntax_ok = match syntax::check(req.shell, &command).await {
            Syntax::Ok | Syntax::Unknown(_) => true,
            Syntax::Error(e) => {
                verdict.failures.push(format!("syntax error: {e}"));
                false
            }
        };
        let builtins = self.builtins_for(req.shell).await;
        let resolver = Resolver::new(
            &std::env::var("PATH").unwrap_or_default(),
            builtins.iter().cloned(),
            req.known_names.iter().flatten().cloned(),
            Path::new(&req.cwd),
        );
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
        let base = prompt::build(req, &self.ctx, &dir.render());
        if req.dry_run {
            return Response {
                v: VERSION,
                payload: Some(serde_json::json!([
                    self.tiers[0].payload(&self.outgoing(&base))
                ])),
                ..Default::default()
            };
        }
        let start = Instant::now();
        let budget = Duration::from_millis(self.cfg.max_total_ms);
        let mut attempts = Vec::new();
        // Best rejected answer so far: prefer one that at least parses.
        let mut best: Option<(usize, Candidate)> = None;
        let mut prompt = base.clone();

        for (tier, backend) in self.tiers.iter().enumerate() {
            let Some(remaining) = budget.checked_sub(start.elapsed()) else {
                break;
            };
            let t0 = Instant::now();
            let sent = self.outgoing(&prompt);
            let result = tokio::time::timeout(remaining, backend.complete(&sent)).await;
            let mut attempt = Attempt {
                tier,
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
                        prompt = prompt::with_rejection(&base, &cand.command, &reason);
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
