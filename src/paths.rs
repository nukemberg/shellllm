//! Filesystem locations. XDG everywhere, including macOS. See docs/DESIGN.md §1.2.

use std::env;
use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

const APP: &str = "shellllm";

fn env_dir(var: &str) -> Option<PathBuf> {
    env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

fn home() -> PathBuf {
    env_dir("HOME").unwrap_or_else(|| PathBuf::from("/"))
}

/// `~/x` -> `$HOME/x`; anything else unchanged.
pub fn expand_home(p: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => home().join(rest),
        None => PathBuf::from(p),
    }
}

fn uid() -> u32 {
    // Owner of $HOME is a dependency-free stand-in for getuid().
    fs::metadata(home()).map(|m| m.uid()).unwrap_or(0)
}

/// Directory holding the socket and spawn lock.
pub fn runtime_dir() -> PathBuf {
    if let Some(d) = env_dir("XDG_RUNTIME_DIR") {
        return d.join(APP);
    }
    let tmp = env_dir("TMPDIR").unwrap_or_else(|| PathBuf::from("/tmp"));
    tmp.join(format!("{APP}-{}", uid()))
}

/// Output of the shell's `alias`, set by the shell snippets.
pub const ALIASES_ENV: &str = "SHELLLLM_ALIASES";
/// Shell functions used in the request, space separated.
pub const NAMES_ENV: &str = "SHELLLLM_NAMES";
/// Overrides the socket path (tests, multiple daemons).
pub const SOCKET_ENV: &str = "SHELLLLM_SOCKET";

pub fn socket_path() -> PathBuf {
    env_dir(SOCKET_ENV).unwrap_or_else(|| runtime_dir().join("sock"))
}

/// `sockaddr_un.sun_path` is 104 bytes on macOS (108 on Linux), incl. the NUL.
const SUN_PATH_MAX: usize = if cfg!(target_os = "macos") { 104 } else { 108 };

/// Fail early with a readable message instead of the kernel's EINVAL.
pub fn check_socket_path(p: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let len = p.as_os_str().as_bytes().len();
    if len >= SUN_PATH_MAX {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "socket path is {len} bytes, limit is {}: {} (set {SOCKET_ENV} to a shorter path)",
                SUN_PATH_MAX - 1,
                p.display()
            ),
        ));
    }
    Ok(())
}

pub fn config_dir() -> PathBuf {
    env_dir("XDG_CONFIG_HOME")
        .unwrap_or_else(|| home().join(".config"))
        .join(APP)
}

/// Overrides the config file path (evals, multiple daemons).
pub const CONFIG_ENV: &str = "SHELLLLM_CONFIG";

pub fn config_file() -> PathBuf {
    env_dir(CONFIG_ENV).unwrap_or_else(|| config_dir().join("config.toml"))
}

pub fn data_dir() -> PathBuf {
    env_dir("XDG_DATA_HOME")
        .unwrap_or_else(|| home().join(".local/share"))
        .join(APP)
}

pub fn log_db() -> PathBuf {
    data_dir().join("log.db")
}

pub fn state_dir() -> PathBuf {
    env_dir("XDG_STATE_HOME")
        .unwrap_or_else(|| home().join(".local/state"))
        .join(APP)
}

pub fn daemon_log() -> PathBuf {
    state_dir().join("daemon.log")
}

/// Create `dir` with mode 0700, or verify an existing one is ours and private.
pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    match fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
    {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let meta = fs::metadata(dir)?;
    if !meta.is_dir() {
        return Err(io::Error::other(format!(
            "{} is not a directory",
            dir.display()
        )));
    }
    if meta.uid() != uid() {
        return Err(io::Error::other(format!(
            "{} is owned by another user",
            dir.display()
        )));
    }
    if meta.mode() & 0o077 != 0 {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_dir_is_0700() {
        let base = env::temp_dir().join(format!("shellllm-test-{}", std::process::id()));
        let d = base.join("a/b");
        ensure_private_dir(&d).unwrap();
        assert_eq!(fs::metadata(&d).unwrap().mode() & 0o777, 0o700);
        fs::set_permissions(&d, fs::Permissions::from_mode(0o755)).unwrap();
        ensure_private_dir(&d).unwrap();
        assert_eq!(fs::metadata(&d).unwrap().mode() & 0o777, 0o700);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn long_socket_path_rejected() {
        let long = PathBuf::from(format!("/tmp/{}/sock", "x".repeat(120)));
        assert!(check_socket_path(&long).is_err());
        assert!(check_socket_path(Path::new("/tmp/s/sock")).is_ok());
    }

    #[test]
    fn paths_are_under_app_dirs() {
        assert!(socket_path().ends_with("sock"));
        assert!(config_file().ends_with("shellllm/config.toml"));
        assert!(log_db().ends_with("shellllm/log.db"));
    }
}
