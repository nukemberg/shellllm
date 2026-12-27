//! Daemon + client end to end over a real unix socket, with the mock backend.

use std::path::PathBuf;
use std::sync::Arc;

use shellllm::backend::AnyBackend;
use shellllm::backend::mock::Mock;
use shellllm::config::RouterConfig;
use shellllm::daemon::Router;
use shellllm::proto::{Request, Shell, VERSION};
use shellllm::{client, daemon};

fn socket(name: &str) -> PathBuf {
    std::env::temp_dir()
        .join(format!("shellllm-it-{}-{name}", std::process::id()))
        .join("sock")
}

fn request(buffer: &str) -> Request {
    Request {
        v: VERSION,
        shell: Shell::Fish,
        shell_version: None,
        buffer: buffer.into(),
        cwd: "/tmp".into(),
        exit_code: Some(0),
        last_cmd: None,
        history: vec![],
        known_names: None,
        aliases: vec![],
        session: None,
        dry_run: false,
        suggest: None,
    }
}

async fn with_daemon<F, T>(name: &str, answers: Vec<Result<String, String>>, f: F) -> T
where
    F: FnOnce(PathBuf) -> T + Send + 'static,
    T: Send + 'static,
{
    let sock = socket(name);
    let listener = daemon::bind(&sock).unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(daemon::serve(
        listener,
        Arc::new(Router::new(
            vec![AnyBackend::Mock(Mock::new("mock", answers))],
            RouterConfig::default(),
        )),
        async {
            rx.await.ok();
        },
    ));
    let s = sock.clone();
    let out = tokio::task::spawn_blocking(move || f(s)).await.unwrap();
    tx.send(()).ok();
    server.await.unwrap();
    std::fs::remove_dir_all(sock.parent().unwrap()).ok();
    out
}

#[tokio::test]
async fn returns_sanitized_command() {
    let resp = with_daemon("ok", vec![Ok("```fish\nls -S | head\n```".into())], |s| {
        client::ask(&request("big files"), &s, false).unwrap()
    })
    .await;
    assert_eq!(resp.command, "ls -S | head");
    assert_eq!(resp.tier, Some(0));
    assert!(resp.error.is_none());
}

#[tokio::test]
async fn multiline_answer_is_an_error() {
    let resp = with_daemon("multi", vec![Ok("ls\nrm -rf ~".into())], |s| {
        client::ask(&request("x"), &s, false).unwrap()
    })
    .await;
    assert!(resp.command.is_empty());
    assert!(resp.error.unwrap().contains("multi-line"));
}

#[tokio::test]
async fn backend_error_is_reported() {
    let resp = with_daemon("err", vec![Err("overloaded".into())], |s| {
        client::ask(&request("x"), &s, false).unwrap()
    })
    .await;
    assert!(resp.error.unwrap().contains("overloaded"));
}

#[tokio::test]
async fn dry_run_returns_payload_without_calling_backend() {
    let resp = with_daemon("dry", vec![], |s| {
        let mut r = request("list files");
        r.dry_run = true;
        client::ask(&r, &s, false).unwrap()
    })
    .await;
    let p = resp.payload.unwrap();
    assert!(
        p[0]["user"]
            .as_str()
            .unwrap()
            .contains("request: list files")
    );
    assert!(resp.error.is_none());
}

#[test]
fn no_daemon_no_spawn_fails_fast() {
    let s = socket("absent");
    let err = client::ask(&request("x"), &s, false).unwrap_err();
    assert!(matches!(
        err.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
    ));
}

#[test]
fn socket_is_private() {
    use std::os::unix::fs::MetadataExt;
    let rt = tokio::runtime::Runtime::new().unwrap();
    let s = socket("perm");
    let _guard = rt.enter();
    let _l = daemon::bind(&s).unwrap();
    assert_eq!(std::fs::metadata(&s).unwrap().mode() & 0o777, 0o600);
    assert_eq!(
        std::fs::metadata(s.parent().unwrap()).unwrap().mode() & 0o777,
        0o700
    );
    std::fs::remove_dir_all(s.parent().unwrap()).ok();
}
