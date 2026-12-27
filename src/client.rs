//! `shellllm ask`: the thin client. std only — no tokio, TLS or config parsing.
//! See docs/DESIGN.md §1.1 and §2.

use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::paths;
use crate::proto::{Request, Response};

/// End-to-end budget for the daemon's answer (all tiers).
const READ_TIMEOUT: Duration = Duration::from_secs(30);
/// Generous: the first launch after an install or upgrade is slow (macOS scans
/// new binaries). Polling returns as soon as the socket is up, and a daemon
/// that exits at startup is caught at once, so this only bounds a hang.
const SPAWN_WAIT: Duration = Duration::from_secs(3);
const SPAWN_POLL: Duration = Duration::from_millis(5);

fn is_absent(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

/// Connect, auto-spawning the daemon if `spawn` and nobody is listening.
pub fn connect(socket: &Path, spawn: bool) -> io::Result<UnixStream> {
    paths::check_socket_path(socket)?;
    match UnixStream::connect(socket) {
        Ok(s) => return Ok(s),
        Err(e) if spawn && is_absent(&e) => {}
        Err(e) => return Err(e),
    }
    let dir = socket.parent().unwrap_or(Path::new("/"));
    paths::ensure_private_dir(dir)?;
    // Serialize spawners: two shells pressing the key at once spawn one daemon.
    let lock = File::create(dir.join("spawn.lock"))?;
    lock.lock()?;
    if let Ok(s) = UnixStream::connect(socket) {
        return Ok(s);
    }
    let mut child = spawn_daemon(socket)?;
    let deadline = Instant::now() + SPAWN_WAIT;
    loop {
        match UnixStream::connect(socket) {
            Ok(s) => return Ok(s),
            Err(e) if is_absent(&e) && Instant::now() < deadline => {
                if let Ok(Some(status)) = child.try_wait() {
                    return Err(io::Error::other(format!(
                        "daemon exited at startup ({status}); see {}",
                        paths::daemon_log().display()
                    )));
                }
                std::thread::sleep(SPAWN_POLL)
            }
            Err(e) => {
                return Err(io::Error::new(
                    e.kind(),
                    format!(
                        "daemon did not start within {SPAWN_WAIT:?} ({e}); see {}",
                        paths::daemon_log().display()
                    ),
                ));
            }
        }
    }
}

fn spawn_daemon(socket: &Path) -> io::Result<std::process::Child> {
    let log_path = paths::daemon_log();
    if let Some(d) = log_path.parent() {
        paths::ensure_private_dir(d)?;
    }
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;
    Command::new(std::env::current_exe()?)
        .arg("daemon")
        .env(paths::SOCKET_ENV, socket)
        .env(paths::CONFIG_ENV, paths::config_file())
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        // Own process group: not killed by ^C in, or hangup of, the spawning shell.
        .process_group(0)
        .spawn()
}

/// Send one request and read the response.
pub fn ask(req: &Request, socket: &Path, spawn: bool) -> io::Result<Response> {
    let mut stream = connect(socket, spawn)?;
    stream.set_read_timeout(Some(READ_TIMEOUT))?;
    let mut line = serde_json::to_vec(req)?;
    line.push(b'\n');
    stream.write_all(&line)?;
    let mut resp = String::new();
    BufReader::new(stream).read_line(&mut resp)?;
    if resp.is_empty() {
        return Err(io::Error::other("daemon closed the connection"));
    }
    serde_json::from_str(&resp).map_err(io::Error::other)
}

/// Send a suggest request and hand over each candidate as it arrives.
pub fn suggest(
    req: &Request,
    socket: &Path,
    mut on: impl FnMut(crate::proto::Suggestion),
) -> io::Result<()> {
    let mut stream = connect(socket, true)?;
    stream.set_read_timeout(Some(READ_TIMEOUT))?;
    let mut line = serde_json::to_vec(req)?;
    line.push(b'\n');
    stream.write_all(&line)?;
    for line in BufReader::new(stream).lines() {
        on(serde_json::from_str(&line?).map_err(io::Error::other)?);
    }
    Ok(())
}

/// History arrives NUL-separated on stdin, newest first (fish `history --null`
/// order). Returned most recent last, as the protocol expects.
pub fn read_history(input: impl io::Read, max: usize) -> io::Result<Vec<String>> {
    let mut buf = Vec::new();
    BufReader::new(input).read_to_end(&mut buf)?;
    let mut items: Vec<String> = buf
        .split(|b| *b == 0)
        .map(|s| String::from_utf8_lossy(s).trim().to_string())
        .filter(|s| !s.is_empty())
        .take(max)
        .collect();
    items.reverse();
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_newest_first_to_oldest_first() {
        let h = read_history(&b"c\0b\0\0a\0"[..], 10).unwrap();
        assert_eq!(h, vec!["a", "b", "c"]);
        let h = read_history(&b"c\0b\0a"[..], 2).unwrap();
        assert_eq!(h, vec!["b", "c"]);
    }
}
