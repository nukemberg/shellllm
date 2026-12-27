//! Tier routing, validation and escalation with scripted backends.

use std::time::Duration;

use shellllm::backend::AnyBackend;
use shellllm::backend::mock::Mock;
use shellllm::config::{ContextLevel, RouterConfig};
use shellllm::daemon::Router;
use shellllm::daemon::router::TierPolicy;
use shellllm::proto::{Request, Shell, Suggest, VERSION};

fn req(shell: Shell) -> Request {
    Request {
        v: VERSION,
        shell,
        shell_version: None,
        buffer: "list files".into(),
        cwd: "/tmp".into(),
        exit_code: None,
        last_cmd: None,
        history: vec![],
        known_names: None,
        aliases: vec![],
        session: None,
        dry_run: false,
        suggest: None,
    }
}

fn mock(answers: &[&str]) -> Mock {
    Mock::new("m", answers.iter().map(|a| Ok(a.to_string())).collect())
}

fn router(tiers: Vec<Mock>) -> Router {
    Router::new(
        tiers.into_iter().map(AnyBackend::Mock).collect(),
        RouterConfig::default(),
    )
}

#[tokio::test]
async fn unknown_binary_escalates_to_next_tier() {
    let t1 = mock(&["ls -la"]);
    let seen = t1.seen();
    let r = router(vec![mock(&["fdd -e rs"]), t1]);
    let resp = r.answer(&req(Shell::Bash)).await;
    assert_eq!(resp.command, "ls -la");
    assert_eq!(resp.tier, Some(1));
    assert_eq!(resp.attempts.len(), 2);
    assert!(!resp.attempts[0].ok && resp.attempts[1].ok);
    assert!(
        resp.attempts[0]
            .reason
            .as_deref()
            .unwrap()
            .contains("command not found: fdd")
    );
    assert!(resp.error.is_none());
    // Escalation prompt carries the rejected answer and the reason.
    let p = &seen.lock().unwrap()[0];
    assert!(p.contains("rejected: fdd -e rs") && p.contains("command not found: fdd"));
}

#[tokio::test]
async fn syntax_error_escalates() {
    if std::process::Command::new("fish")
        .arg("--version")
        .output()
        .is_err()
    {
        return; // no fish: syntax check is Unknown and passes
    }
    let r = router(vec![mock(&["echo (date"]), mock(&["echo (date)"])]);
    let resp = r.answer(&req(Shell::Fish)).await;
    assert_eq!(resp.command, "echo (date)");
    assert_eq!(resp.tier, Some(1));
    assert!(
        resp.attempts[0]
            .reason
            .as_deref()
            .unwrap()
            .contains("syntax")
    );
}

#[tokio::test]
async fn all_tiers_fail_returns_best_effort() {
    // tier 0 parses but has an unknown binary; tier 1 doesn't even parse.
    let r = router(vec![mock(&["fdd x"]), mock(&["ls |"])]);
    let resp = r.answer(&req(Shell::Bash)).await;
    assert_eq!(resp.command, "fdd x");
    assert_eq!(resp.tier, Some(0));
    assert!(resp.error.is_some() && resp.note.is_some());
    assert_eq!(resp.attempts.len(), 2);
}

#[tokio::test]
async fn backend_errors_escalate_and_report() {
    let r = Router::new(
        vec![
            AnyBackend::Mock(Mock::new("a", vec![Err("overloaded".into())])),
            AnyBackend::Mock(mock(&["ls"])),
        ],
        RouterConfig::default(),
    );
    let resp = r.answer(&req(Shell::Bash)).await;
    assert_eq!(resp.command, "ls");
    assert!(
        resp.attempts[0]
            .reason
            .as_deref()
            .unwrap()
            .contains("overloaded")
    );
}

#[tokio::test]
async fn time_budget_stops_escalation() {
    let slow = mock(&["fdd"]).with_delay(Duration::from_millis(300));
    let never = mock(&["ls"]);
    let never_seen = never.seen();
    let r = Router::new(
        vec![AnyBackend::Mock(slow), AnyBackend::Mock(never)],
        RouterConfig {
            max_total_ms: 100,
            ..RouterConfig::default()
        },
    );
    let resp = r.answer(&req(Shell::Bash)).await;
    assert!(resp.command.is_empty());
    assert_eq!(resp.attempts.len(), 1);
    assert!(resp.error.unwrap().contains("budget"));
    assert!(never_seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn destructive_is_tagged_not_escalated() {
    let r = router(vec![mock(&["rm -rf build"]), mock(&["ls"])]);
    let resp = r.answer(&req(Shell::Bash)).await;
    assert_eq!(resp.command, "rm -rf build");
    assert_eq!(resp.tier, Some(0));
    assert_eq!(resp.tags, vec!["destructive"]);
}

#[tokio::test]
async fn known_names_count_as_commands() {
    let r = router(vec![mock(&["gst --short"])]);
    let mut q = req(Shell::Fish);
    q.known_names = Some(vec!["gst".into()]);
    let resp = r.answer(&q).await;
    assert_eq!(resp.command, "gst --short");
    assert!(resp.error.is_none());
}

#[tokio::test]
async fn secrets_in_history_never_reach_the_backend() {
    let m = mock(&["ls"]);
    let seen = m.seen();
    let r = router(vec![m]);
    let mut q = req(Shell::Fish);
    q.last_cmd = Some("export ANTHROPIC_API_KEY=sk-ant-api03-PLANTEDsecret123".into());
    q.history = vec![
        "curl -H 'Authorization: Bearer PLANTEDbearer456' https://api".into(),
        "set -gx GITHUB_TOKEN ghp_PLANTEDghtoken7890abcdefghij".into(),
    ];
    r.answer(&q).await;
    let sent = seen.lock().unwrap().join("\n");
    assert!(
        sent.contains("recent history"),
        "history should be included"
    );
    assert!(!sent.contains("PLANTED"), "secret leaked: {sent}");

    // --dry-run shows exactly the redacted payload.
    q.dry_run = true;
    let dry = serde_json::to_string(&r.answer(&q).await.payload).unwrap();
    assert!(
        dry.contains("redacted") && !dry.contains("PLANTED"),
        "{dry}"
    );
}

#[tokio::test]
async fn auth_error_does_not_escalate() {
    let next = mock(&["ls"]);
    let next_seen = next.seen();
    let r = Router::new(
        vec![
            AnyBackend::Mock(Mock::new("a", vec![Err("401: invalid x-api-key".into())])),
            AnyBackend::Mock(next),
        ],
        RouterConfig::default(),
    );
    let resp = r.answer(&req(Shell::Bash)).await;
    assert_eq!(resp.attempts.len(), 1);
    assert!(resp.error.unwrap().contains("401"));
    assert!(next_seen.lock().unwrap().is_empty());
}

fn policy(local: bool, context: ContextLevel, examples: usize) -> TierPolicy {
    TierPolicy {
        local,
        context,
        examples,
    }
}

/// Local context must not reach a minimal tier, not even through the answer
/// that was rejected before it.
#[tokio::test]
async fn minimal_tier_never_sees_local_context() {
    let (local, cloud) = (mock(&["fdd /srv/private-name"]), mock(&["ls -la"]));
    let (seen_local, seen_cloud) = (local.seen(), cloud.seen());
    let r = router(vec![local, cloud]).with_policies(vec![
        policy(true, ContextLevel::Full, 0),
        policy(false, ContextLevel::Minimal, 0),
    ]);
    let mut q = req(Shell::Bash);
    q.cwd = "/srv/private-name".into();
    q.history = vec!["ssh private-host".into()];
    q.last_cmd = Some("cat private-file".into());
    q.exit_code = Some(0);
    let resp = r.answer(&q).await;
    assert_eq!(resp.command, "ls -la");
    let local = &seen_local.lock().unwrap()[0];
    assert!(local.contains("private-name") && local.contains("private-host"));
    let cloud = &seen_cloud.lock().unwrap()[0];
    assert!(cloud.contains("request: list files"));
    assert!(
        !cloud.contains("private") && !cloud.contains("fdd"),
        "{cloud}"
    );
}

#[tokio::test]
async fn suggest_asks_only_the_requested_side() {
    let (local, cloud) = (mock(&["ls -l"]), mock(&["ls -la"]));
    let (seen_local, seen_cloud) = (local.seen(), cloud.seen());
    let r = router(vec![local, cloud]).with_policies(vec![
        policy(true, ContextLevel::Full, 0),
        policy(false, ContextLevel::Minimal, 0),
    ]);
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    r.suggest(&req(Shell::Bash), Suggest::Local, tx).await;
    assert_eq!(rx.recv().await.unwrap().command, "ls -l");
    assert!(rx.recv().await.is_none());
    assert!(seen_cloud.lock().unwrap().is_empty());
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    r.suggest(&req(Shell::Bash), Suggest::Remote, tx).await;
    assert_eq!(rx.recv().await.unwrap().command, "ls -la");
    assert_eq!(seen_local.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn fix_mode_rejects_the_failed_command() {
    let r = router(vec![mock(&["ls --size"]), mock(&["ls -s"])]);
    let mut q = req(Shell::Bash);
    q.buffer = String::new();
    q.last_cmd = Some("ls --size".into());
    q.exit_code = Some(2);
    let resp = r.answer(&q).await;
    assert_eq!(resp.command, "ls -s");
    let reason = resp.attempts[0].reason.as_deref().unwrap();
    assert!(
        reason.contains("this is the command that failed"),
        "{reason}"
    );
}

#[tokio::test]
async fn an_alias_answers_before_any_model() {
    let m = mock(&["claude update"]);
    let seen = m.seen();
    let r = router(vec![m]);
    let mut q = req(Shell::Bash);
    q.buffer = "update claude".into();
    q.aliases = vec![(
        "claude-update".into(),
        "echo upgrading claude-desktop".into(),
    )];
    let resp = r.answer(&q).await;
    assert_eq!(resp.command, "echo upgrading claude-desktop");
    assert!(seen.lock().unwrap().is_empty(), "no model was needed");
    // The same after the words were run and failed.
    q.last_cmd = Some(std::mem::take(&mut q.buffer));
    q.exit_code = Some(127);
    assert_eq!(r.answer(&q).await.command, "echo upgrading claude-desktop");
}

#[tokio::test]
async fn aliases_are_never_in_a_prompt() {
    let m = mock(&["ls"]);
    let seen = m.seen();
    let mut q = req(Shell::Bash);
    q.aliases = vec![("my-deploy".into(), "deploy --token hunter2".into())];
    router(vec![m]).answer(&q).await;
    let p = seen.lock().unwrap().join("");
    assert!(!p.is_empty() && !p.contains("hunter2") && !p.contains("my-deploy"));
}

async fn explained(r: &Router, buffer: &str) -> Vec<(String, String)> {
    let mut q = req(Shell::Bash);
    q.buffer = buffer.into();
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    r.suggest(&q, Suggest::Explain, tx).await;
    let mut out = vec![];
    while let Some(s) = rx.recv().await {
        out.push((s.source, s.command));
    }
    out
}

#[tokio::test]
async fn explain_asks_only_local_tiers_and_only_about_arguments() {
    let (cloud, local) = (mock(&["never"]), mock(&["Lists /tmp in long format."]));
    let (cloud_seen, local_seen) = (cloud.seen(), local.seen());
    let r = router(vec![cloud, local]).with_policies(vec![
        TierPolicy::default(),
        TierPolicy {
            local: true,
            ..Default::default()
        },
    ]);
    let bare = explained(&r, "ls").await;
    assert_eq!(bare.len(), 1, "{bare:?}");
    assert_eq!(bare[0].0, "ok");
    assert!(
        local_seen.lock().unwrap().is_empty(),
        "no model for a bare command"
    );
    let full = explained(&r, "ls -l /tmp").await;
    assert_eq!(
        full[1],
        ("note".into(), "Lists /tmp in long format.".into())
    );
    assert!(cloud_seen.lock().unwrap().is_empty());
    // A certain mistake is reported instead, without a model.
    let bad = explained(&r, "ls /tmp | no-such-tool-xyz x").await;
    assert_eq!(
        bad,
        [(
            "problem".into(),
            "command not found: no-such-tool-xyz".into()
        )]
    );
}
