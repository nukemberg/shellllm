//! Suggestion log: SQLite, local only. One writer thread fed by a channel so
//! the daemon never blocks a response on disk I/O. See docs/DESIGN.md §9.

use std::path::Path;
use std::sync::mpsc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};

use crate::proto::{Request, Response};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS request (
  id            INTEGER PRIMARY KEY,
  ts            INTEGER NOT NULL,
  shell         TEXT NOT NULL,
  session       TEXT,
  cwd           TEXT,
  request       TEXT NOT NULL,
  suggestion    TEXT,
  tier          INTEGER,
  attempts_json TEXT NOT NULL,
  total_ms      INTEGER NOT NULL,
  tokens_in     INTEGER NOT NULL DEFAULT 0,
  tokens_out    INTEGER NOT NULL DEFAULT 0,
  tokens_cached INTEGER NOT NULL DEFAULT 0,
  error         TEXT,
  tags          TEXT,
  hist_tail     TEXT,
  outcome       TEXT NOT NULL DEFAULT 'unknown',
  final_cmd     TEXT
);
CREATE INDEX IF NOT EXISTS request_session ON request(session, id);
CREATE INDEX IF NOT EXISTS request_ts ON request(ts);
";

pub fn open(path: &Path) -> Result<Connection> {
    if let Some(d) = path.parent() {
        crate::paths::ensure_private_dir(d)?;
    }
    let c = Connection::open(path)?;
    c.pragma_update(None, "journal_mode", "WAL")?;
    c.pragma_update(None, "synchronous", "NORMAL")?;
    c.execute_batch(SCHEMA)?;
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).ok();
    }
    Ok(c)
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Similarity in [0, 1] from Levenshtein distance over chars.
pub fn similarity(a: &str, b: &str) -> f64 {
    let a: Vec<char> = a.trim().chars().collect();
    let b: Vec<char> = b.trim().chars().collect();
    let n = a.len().max(b.len());
    if n == 0 {
        return 1.0;
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let sub = prev[j] + usize::from(ca != cb);
            cur[j + 1] = sub.min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    1.0 - prev[b.len()] as f64 / n as f64
}

pub const EDITED_MIN_SIMILARITY: f64 = 0.6;

/// Entries the user ran after a suggestion was made: everything after
/// `tail` (the newest entry at suggestion time). `None` = can't tell yet.
fn new_entries<'a>(history: &'a [String], tail: Option<&str>) -> Option<&'a [String]> {
    match tail {
        Some(t) => {
            let pos = history.iter().rposition(|h| h == t)?;
            Some(&history[pos + 1..])
        }
        None => Some(history),
    }
}

/// Classify what happened to `suggestion`, given commands run since.
pub fn classify(suggestion: &str, ran: &[String]) -> Option<(&'static str, Option<String>)> {
    if ran.is_empty() {
        return None;
    }
    if let Some(r) = ran.iter().find(|r| r.trim() == suggestion.trim()) {
        return Some(("accepted", Some(r.clone())));
    }
    let best = ran
        .iter()
        .map(|r| (similarity(suggestion, r), r))
        .max_by(|a, b| a.0.total_cmp(&b.0))?;
    if best.0 >= EDITED_MIN_SIMILARITY {
        Some(("edited", Some(best.1.clone())))
    } else {
        Some(("discarded", None))
    }
}

/// Resolve the session's pending suggestion from this request's history.
fn resolve_outcome(c: &Connection, req: &Request) -> Result<()> {
    let Some(session) = &req.session else {
        return Ok(());
    };
    let pending: Option<(i64, String, Option<String>)> = c
        .query_row(
            "SELECT id, suggestion, hist_tail FROM request
             WHERE session = ?1 AND outcome = 'unknown' AND suggestion IS NOT NULL
             ORDER BY id DESC LIMIT 1",
            params![session],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((id, suggestion, tail)) = pending else {
        return Ok(());
    };
    // Only look at what's new since the suggestion; nothing new = still pending.
    let Some(ran) = new_entries(&req.history, tail.as_deref()) else {
        return Ok(());
    };
    if let Some((outcome, final_cmd)) = classify(&suggestion, ran) {
        c.execute(
            "UPDATE request SET outcome = ?1, final_cmd = ?2 WHERE id = ?3",
            params![outcome, final_cmd, id],
        )?;
    }
    Ok(())
}

pub fn record(c: &Connection, req: &Request, resp: &Response, ts: i64) -> Result<()> {
    resolve_outcome(c, req)?;
    if req.dry_run {
        return Ok(());
    }
    let total_ms: u64 = resp.attempts.iter().map(|a| a.ms).sum();
    let sum = |f: fn(&crate::proto::Attempt) -> u64| resp.attempts.iter().map(f).sum::<u64>();
    let suggestion = (!resp.command.is_empty()).then_some(resp.command.as_str());
    c.execute(
        "INSERT INTO request (ts, shell, session, cwd, request, suggestion, tier, attempts_json,
           total_ms, tokens_in, tokens_out, tokens_cached, error, tags, hist_tail)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
        params![
            ts,
            req.shell.as_str(),
            req.session,
            req.cwd,
            req.buffer,
            suggestion,
            resp.tier.map(|t| t as i64),
            serde_json::to_string(&resp.attempts)?,
            total_ms as i64,
            sum(|a| a.tokens_in) as i64,
            sum(|a| a.tokens_out) as i64,
            sum(|a| a.tokens_cached) as i64,
            resp.error,
            resp.tags.join(","),
            req.history.last(),
        ],
    )?;
    Ok(())
}

/// Handle to the writer thread. Dropping it stops the thread.
#[derive(Clone)]
pub struct Logger {
    tx: mpsc::Sender<(Request, Response, i64)>,
}

impl Logger {
    pub fn spawn(path: &Path) -> Result<Self> {
        let conn = open(path)?;
        let (tx, rx) = mpsc::channel::<(Request, Response, i64)>();
        std::thread::Builder::new()
            .name("shellllm-log".into())
            .spawn(move || {
                for (req, resp, ts) in rx {
                    if let Err(e) = record(&conn, &req, &resp, ts) {
                        eprintln!("log write failed: {e:#}");
                    }
                }
            })?;
        Ok(Logger { tx })
    }

    /// Never blocks; a full or closed channel just drops the row.
    pub fn log(&self, req: &Request, resp: &Response) {
        let _ = self.tx.send((req.clone(), resp.clone(), now()));
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct Summary {
    pub requests: u64,
    pub answered: u64,
    pub by_tier: Vec<(i64, u64)>,
    pub escalated: u64,
    pub accepted: u64,
    pub edited: u64,
    pub discarded: u64,
    pub unknown: u64,
    pub p50_ms: u64,
    pub p95_ms: u64,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub tokens_cached: u64,
}

pub fn summarize(c: &Connection, since_ts: i64) -> Result<Summary> {
    let mut s = Summary::default();
    let mut q = c.prepare(
        "SELECT tier, outcome, total_ms, tokens_in, tokens_out, tokens_cached, attempts_json
         FROM request WHERE ts >= ?1",
    )?;
    let mut lat = Vec::new();
    let mut tiers = std::collections::BTreeMap::new();
    let rows = q.query_map(params![since_ts], |r| {
        Ok((
            r.get::<_, Option<i64>>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, i64>(4)?,
            r.get::<_, i64>(5)?,
            r.get::<_, String>(6)?,
        ))
    })?;
    for row in rows {
        let (tier, outcome, ms, ti, to, tc, attempts) = row?;
        s.requests += 1;
        s.tokens_in += ti as u64;
        s.tokens_out += to as u64;
        s.tokens_cached += tc as u64;
        if let Some(t) = tier {
            s.answered += 1;
            *tiers.entry(t).or_insert(0u64) += 1;
            lat.push(ms as u64);
        }
        let n_attempts = serde_json::from_str::<Vec<serde_json::Value>>(&attempts)
            .map(|v| v.len())
            .unwrap_or(0);
        if n_attempts > 1 {
            s.escalated += 1;
        }
        match outcome.as_str() {
            "accepted" => s.accepted += 1,
            "edited" => s.edited += 1,
            "discarded" => s.discarded += 1,
            _ => s.unknown += 1,
        }
    }
    s.by_tier = tiers.into_iter().collect();
    lat.sort_unstable();
    let pct = |p: f64| -> u64 {
        if lat.is_empty() {
            0
        } else {
            lat[((lat.len() - 1) as f64 * p).round() as usize]
        }
    };
    s.p50_ms = pct(0.5);
    s.p95_ms = pct(0.95);
    Ok(s)
}

pub fn purge(c: &Connection) -> Result<u64> {
    let n = c.execute("DELETE FROM request", [])?;
    c.execute_batch("VACUUM")?;
    Ok(n as u64)
}

/// Request/command pairs worth showing a local model, newest first: what the
/// user ran, and answers from remote models (local ones are left out unless
/// the user ran them, so a weak model does not learn from its own mistakes).
pub fn learned(
    c: &Connection,
    shell: crate::proto::Shell,
) -> Result<Vec<crate::knowledge::Example>> {
    let mut q = c.prepare(
        "SELECT request, COALESCE(final_cmd, suggestion), outcome, attempts_json FROM request
         WHERE shell = ?1 AND suggestion IS NOT NULL AND error IS NULL
           AND outcome != 'discarded' AND trim(request) != ''
         ORDER BY id DESC LIMIT 2000",
    )?;
    let rows = q.query_map(params![shell.as_str()], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (request, command, outcome, attempts) = row?;
        let used = matches!(outcome.as_str(), "accepted" | "edited");
        let attempts: Vec<crate::proto::Attempt> =
            serde_json::from_str(&attempts).unwrap_or_default();
        let remote = attempts.iter().rfind(|a| a.ok).is_some_and(|a| !a.local);
        if used || remote {
            out.push(crate::knowledge::Example { request, command });
        }
    }
    Ok(out)
}

/// The user picked `command` for `request` from the menu.
pub fn accept(
    c: &Connection,
    shell: crate::proto::Shell,
    request: &str,
    command: &str,
) -> Result<()> {
    c.execute(
        "INSERT INTO request (ts, shell, request, suggestion, attempts_json, total_ms, outcome, final_cmd)
         VALUES (?1, ?2, ?3, ?4, '[]', 0, 'accepted', ?4)",
        params![now(), shell.as_str(), request, command],
    )?;
    Ok(())
}

pub struct RecentRow {
    pub ts: i64,
    pub request: String,
    /// The suggestion, or `<error>` when there was none.
    pub suggestion: String,
    pub tier: Option<i64>,
    pub total_ms: i64,
    pub outcome: String,
}

pub fn recent(c: &Connection, limit: u32) -> Result<Vec<RecentRow>> {
    let mut q = c.prepare(
        "SELECT ts, request, COALESCE(suggestion, '<' || COALESCE(error, 'none') || '>'),
                tier, total_ms, outcome
         FROM request ORDER BY id DESC LIMIT ?1",
    )?;
    let rows = q.query_map(params![limit], |r| {
        Ok(RecentRow {
            ts: r.get(0)?,
            request: r.get(1)?,
            suggestion: r.get(2)?,
            tier: r.get(3)?,
            total_ms: r.get(4)?,
            outcome: r.get(5)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{Attempt, Shell, VERSION};

    fn req(session: &str, history: &[&str], buffer: &str) -> Request {
        Request {
            v: VERSION,
            shell: Shell::Fish,
            shell_version: None,
            buffer: buffer.into(),
            cwd: "/tmp".into(),
            exit_code: Some(0),
            last_cmd: None,
            history: history.iter().map(|s| s.to_string()).collect(),
            known_names: None,
            aliases: vec![],
            session: Some(session.into()),
            dry_run: false,
            suggest: None,
        }
    }

    fn resp(cmd: &str, tier: usize, attempts: usize) -> Response {
        Response {
            v: VERSION,
            command: cmd.into(),
            tier: Some(tier),
            attempts: (0..attempts)
                .map(|t| Attempt {
                    tier: t,
                    ms: 500,
                    ok: t == tier,
                    tokens_in: 100,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    fn outcome(c: &Connection, id: i64) -> (String, Option<String>) {
        c.query_row(
            "SELECT outcome, final_cmd FROM request WHERE id = ?1",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    }

    #[test]
    fn similarity_basics() {
        assert_eq!(similarity("abc", "abc"), 1.0);
        assert!(similarity("fd -e rs", "fd -e rs -H") > 0.6);
        assert!(similarity("fd -e rs", "git push") < 0.4);
    }

    #[test]
    fn outcome_lifecycle() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(SCHEMA).unwrap();
        // 1st request: suggestion made, history tail "ls".
        record(
            &c,
            &req("s", &["cd x", "ls"], "big files"),
            &resp("fd -S +1m", 0, 1),
            1,
        )
        .unwrap();
        // Pressed again before running anything: still unknown.
        record(
            &c,
            &req("s", &["cd x", "ls"], "other"),
            &resp("rg foo", 0, 1),
            2,
        )
        .unwrap();
        assert_eq!(outcome(&c, 1).0, "unknown");
        // User ran the 2nd suggestion with a tweak.
        record(
            &c,
            &req("s", &["cd x", "ls", "rg foo -i"], "x"),
            &resp("echo", 0, 1),
            3,
        )
        .unwrap();
        assert_eq!(outcome(&c, 2), ("edited".into(), Some("rg foo -i".into())));
        // Ran the 3rd exactly.
        record(
            &c,
            &req("s", &["ls", "rg foo -i", "echo"], "y"),
            &resp("tar xf a", 1, 2),
            4,
        )
        .unwrap();
        assert_eq!(outcome(&c, 3).0, "accepted");
        // Ran something unrelated.
        record(
            &c,
            &req("s", &["rg foo -i", "echo", "make test"], "z"),
            &resp("ls", 0, 1),
            5,
        )
        .unwrap();
        assert_eq!(outcome(&c, 4).0, "discarded");
        // Other sessions don't interfere.
        record(&c, &req("t", &["fd"], "q"), &resp("ls", 0, 1), 6).unwrap();
        assert_eq!(outcome(&c, 5).0, "unknown");

        let s = summarize(&c, 0).unwrap();
        assert_eq!(s.requests, 6);
        assert_eq!(s.by_tier, vec![(0, 5), (1, 1)]);
        assert_eq!(s.escalated, 1);
        assert_eq!((s.accepted, s.edited, s.discarded), (1, 1, 1));
        assert_eq!(s.p50_ms, 500);
        assert_eq!(recent(&c, 2).unwrap().len(), 2);
        assert_eq!(purge(&c).unwrap(), 6);
    }

    #[test]
    fn dry_run_not_recorded() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(SCHEMA).unwrap();
        let mut r = req("s", &[], "x");
        r.dry_run = true;
        record(&c, &r, &resp("ls", 0, 1), 1).unwrap();
        assert_eq!(summarize(&c, 0).unwrap().requests, 0);
    }

    #[test]
    fn learned_skips_unproven_local_answers() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(SCHEMA).unwrap();
        let answer = |model: &str, cmd: &str| Response {
            v: VERSION,
            command: cmd.into(),
            tier: Some(0),
            attempts: vec![Attempt {
                ok: true,
                model: Some(model.into()),
                local: model == "tiny",
                ..Default::default()
            }],
            ..Default::default()
        };
        record(&c, &req("a", &[], "from local"), &answer("tiny", "bad"), 1).unwrap();
        record(
            &c,
            &req("b", &[], "from cloud"),
            &answer("haiku", "good"),
            2,
        )
        .unwrap();
        accept(&c, Shell::Fish, "picked", "chosen").unwrap();
        let got = learned(&c, Shell::Fish).unwrap();
        let cmds: Vec<&str> = got.iter().map(|e| e.command.as_str()).collect();
        assert_eq!(cmds, ["chosen", "good"]);
        assert!(learned(&c, Shell::Bash).unwrap().is_empty());
    }
}
