//! The daemon: unix-socket listener that turns requests into commands.
//! See docs/DESIGN.md §1.

pub mod prompt;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

use crate::backend::Backend;
use crate::proto::{Attempt, Request, Response, VERSION};
use crate::sanitize::sanitize_command;

/// Max request line size; anything bigger is a misbehaving client.
const MAX_REQUEST: usize = 1 << 20;

/// Bind the socket: private parent dir, stale socket removed, mode 0600.
pub fn bind(socket: &Path) -> Result<UnixListener> {
    use std::os::unix::fs::PermissionsExt;
    crate::paths::check_socket_path(socket)?;
    let dir = socket.parent().context("socket path has no parent")?;
    crate::paths::ensure_private_dir(dir)?;
    if socket.exists() {
        // A live daemon would answer; a stale file just blocks bind.
        if std::os::unix::net::UnixStream::connect(socket).is_ok() {
            anyhow::bail!("daemon already running on {}", socket.display());
        }
        std::fs::remove_file(socket).ok();
    }
    let l = UnixListener::bind(socket).with_context(|| format!("bind {}", socket.display()))?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))?;
    Ok(l)
}

/// Accept connections until `shutdown` resolves.
pub async fn serve<B: Backend + 'static>(
    listener: UnixListener,
    backend: Arc<B>,
    shutdown: impl std::future::Future<Output = ()>,
) {
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            conn = listener.accept() => match conn {
                Ok((stream, _)) => {
                    let b = backend.clone();
                    tokio::spawn(async move {
                        if let Err(e) = handle_conn(stream, b).await {
                            eprintln!("connection error: {e:#}");
                        }
                    });
                }
                Err(e) => eprintln!("accept error: {e}"),
            }
        }
    }
}

async fn handle_conn<B: Backend>(stream: UnixStream, backend: Arc<B>) -> Result<()> {
    let (rd, mut wr) = stream.into_split();
    let mut line = String::new();
    let n = BufReader::new(rd.take(MAX_REQUEST as u64))
        .read_line(&mut line)
        .await?;
    if n == 0 {
        return Ok(());
    }
    let resp = match serde_json::from_str::<Request>(&line) {
        Ok(req) if req.v != VERSION => {
            Response::error(format!("protocol version {} not supported", req.v))
        }
        Ok(req) => answer(&req, backend.as_ref()).await,
        Err(e) => Response::error(format!("bad request: {e}")),
    };
    let mut out = serde_json::to_vec(&resp)?;
    out.push(b'\n');
    wr.write_all(&out).await?;
    wr.shutdown().await?;
    Ok(())
}

/// One request → one response. M0: single tier, no validation beyond sanitize.
pub async fn answer<B: Backend>(req: &Request, backend: &B) -> Response {
    let prompt = prompt::build(req);
    if req.dry_run {
        return Response {
            v: VERSION,
            payload: Some(serde_json::json!([backend.payload(&prompt)])),
            ..Default::default()
        };
    }
    let start = Instant::now();
    let result = backend.complete(&prompt).await;
    let ms = start.elapsed().as_millis() as u64;
    match result {
        Ok(c) => match sanitize_command(&c.raw) {
            Ok(command) => Response {
                v: VERSION,
                command,
                tier: Some(0),
                attempts: vec![Attempt {
                    tier: 0,
                    ms,
                    ok: true,
                    reason: None,
                }],
                ..Default::default()
            },
            Err(e) => Response {
                attempts: vec![Attempt {
                    tier: 0,
                    ms,
                    ok: false,
                    reason: Some(e.to_string()),
                }],
                ..Response::error(e.to_string())
            },
        },
        Err(e) => Response {
            attempts: vec![Attempt {
                tier: 0,
                ms,
                ok: false,
                reason: Some(e.to_string()),
            }],
            ..Response::error(e.to_string())
        },
    }
}

/// Entry point for `shellllm daemon`.
pub fn run(socket: PathBuf) -> Result<()> {
    use crate::backend::anthropic::{Anthropic, AnthropicConfig, load_api_key};
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    rt.block_on(async {
        let key = load_api_key(&crate::paths::config_dir().join("anthropic.key"))?;
        let backend = Arc::new(Anthropic::new(AnthropicConfig::haiku(), key)?);
        let listener = bind(&socket)?;
        eprintln!("shellllm daemon listening on {}", socket.display());
        let warm = backend.clone();
        tokio::spawn(async move { warm.warm_up().await });
        serve(listener, backend, shutdown_signal()).await;
        std::fs::remove_file(&socket).ok();
        eprintln!("shellllm daemon stopped");
        Ok(())
    })
}

async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
    let mut int = signal(SignalKind::interrupt()).expect("SIGINT handler");
    // Ignore SIGHUP so closing the terminal that spawned us doesn't kill the daemon.
    let mut hup = signal(SignalKind::hangup()).expect("SIGHUP handler");
    loop {
        tokio::select! {
            _ = term.recv() => break,
            _ = int.recv() => break,
            _ = hup.recv() => continue,
        }
    }
}
