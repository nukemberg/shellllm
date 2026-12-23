//! The daemon: unix-socket listener that turns requests into commands.
//! See docs/DESIGN.md §1.

pub mod context;
pub mod prompt;
pub mod redact;
pub mod router;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

use crate::backend::AnyBackend;
use crate::config::Config;
use crate::proto::{Request, Response, Shell, VERSION};
pub use router::Router;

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
pub async fn serve(
    listener: UnixListener,
    router: Arc<Router>,
    shutdown: impl std::future::Future<Output = ()>,
) {
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            conn = listener.accept() => match conn {
                Ok((stream, _)) => {
                    let r = router.clone();
                    tokio::spawn(async move {
                        if let Err(e) = handle_conn(stream, r).await {
                            eprintln!("connection error: {e:#}");
                        }
                    });
                }
                Err(e) => eprintln!("accept error: {e}"),
            }
        }
    }
}

async fn handle_conn(stream: UnixStream, router: Arc<Router>) -> Result<()> {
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
        Ok(req) => router.answer(&req).await,
        Err(e) => Response::error(format!("bad request: {e}")),
    };
    let mut out = serde_json::to_vec(&resp)?;
    out.push(b'\n');
    wr.write_all(&out).await?;
    wr.shutdown().await?;
    Ok(())
}

/// Build the tier list from config.
pub fn build_router(cfg: &Config) -> Result<Router> {
    use crate::backend::anthropic::{Anthropic, AnthropicConfig};
    use crate::backend::auth::Auth;
    use crate::config::BackendKind;
    let key_file = crate::paths::config_dir().join("anthropic.key");
    let mut tiers = Vec::new();
    let mut auth: Option<Arc<Auth>> = None;
    for t in &cfg.tiers {
        match t.backend {
            BackendKind::Anthropic => {
                let a = match &auth {
                    Some(a) => a.clone(),
                    None => {
                        let a = Arc::new(Auth::resolve(&key_file)?);
                        eprintln!("anthropic credentials: {}", a.source());
                        auth = Some(a.clone());
                        a
                    }
                };
                let ac = AnthropicConfig {
                    model: t.model.clone(),
                    max_tokens: t.max_tokens,
                    effort: t.effort.clone(),
                    thinking: t.thinking.clone(),
                    output: t.output,
                    base_url: t
                        .base_url
                        .clone()
                        .unwrap_or_else(|| AnthropicConfig::DEFAULT_BASE_URL.into()),
                };
                tiers.push(AnyBackend::Anthropic(Anthropic::new(ac, a)?));
            }
            BackendKind::OpenaiCompat => {
                use crate::backend::openai_compat::{OpenAiCompat, OpenAiCompatConfig};
                tiers.push(AnyBackend::OpenAiCompat(OpenAiCompat::new(
                    OpenAiCompatConfig {
                        base_url: t.base_url.clone().unwrap_or_default(),
                        model: t.model.clone(),
                        max_tokens: t.max_tokens,
                        temperature: t.temperature,
                        api_key_env: t.api_key_env.clone(),
                        api_key_file: t.api_key_file.as_deref().map(|f| {
                            match (f.strip_prefix("~/"), std::env::var_os("HOME")) {
                                (Some(rest), Some(h)) => std::path::PathBuf::from(h).join(rest),
                                _ => std::path::PathBuf::from(f),
                            }
                        }),
                        extra: t.extra.clone(),
                    },
                )?));
            }
        }
    }
    Ok(Router::new(tiers, cfg.router.clone())
        .with_context(cfg.context.clone())
        .with_redaction(cfg.privacy.redact))
}

/// Entry point for `shellllm daemon`.
pub fn run(socket: PathBuf) -> Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    rt.block_on(async {
        let cfg = Config::load(&crate::paths::config_file())?;
        let mut router = build_router(&cfg)?;
        match crate::log::Logger::spawn(&crate::paths::log_db()) {
            Ok(l) => router = router.with_logger(l),
            Err(e) => eprintln!("suggestion log disabled: {e:#}"),
        }
        let router = Arc::new(router);
        let listener = bind(&socket)?;
        eprintln!(
            "shellllm daemon listening on {} ({} tiers)",
            socket.display(),
            cfg.tiers.len()
        );
        let warm = router.clone();
        tokio::spawn(async move {
            if let AnyBackend::Anthropic(a) = warm.first_tier() {
                a.warm_up().await;
            }
            warm.prewarm(&[Shell::Fish, Shell::Nu, Shell::Zsh, Shell::Bash])
                .await;
        });
        serve(listener, router, shutdown_signal()).await;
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
