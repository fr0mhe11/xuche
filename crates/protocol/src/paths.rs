//! Shared Unix domain socket path resolution for daemon and clients.

use std::env;
use std::path::{Path, PathBuf};

pub const ENV_SOCKET_DIR: &str = "XUCHE_SOCKET_DIR";
pub const INPUT_SOCKET_NAME: &str = "input.sock";
pub const EVENTS_SOCKET_NAME: &str = "events.sock";
pub const PID_FILE_NAME: &str = "daemon.pid";
pub const TRAY_PID_FILE_NAME: &str = "output-tray.pid";

/// Resolves the socket directory:
/// 1. `$XUCHE_SOCKET_DIR` if set and non-empty (useful for tests/overrides)
/// 2. `$XDG_RUNTIME_DIR/xuche` if set and non-empty
/// 3. `<temp_dir>/xuche` fallback
pub fn default_socket_dir() -> PathBuf {
    if let Ok(dir) = env::var(ENV_SOCKET_DIR) {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    if let Ok(xdg) = env::var("XDG_RUNTIME_DIR") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("xuche");
        }
    }
    env::temp_dir().join("xuche")
}

/// Resolves the default user configuration file path:
/// 1. `$XDG_CONFIG_HOME/xuche/config.toml` if set and non-empty
/// 2. `$HOME/.config/xuche/config.toml` if set and non-empty
pub fn default_config_path() -> Option<PathBuf> {
    if let Ok(xdg) = env::var("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return Some(PathBuf::from(xdg).join("xuche").join("config.toml"));
        }
    }
    env::var("HOME")
        .ok()
        .filter(|h| !h.is_empty())
        .map(|h| PathBuf::from(h).join(".config/xuche/config.toml"))
}

pub fn input_socket_path(dir: &Path) -> PathBuf {
    dir.join(INPUT_SOCKET_NAME)
}

pub fn events_socket_path(dir: &Path) -> PathBuf {
    dir.join(EVENTS_SOCKET_NAME)
}

pub fn pid_file_path(dir: &Path) -> PathBuf {
    dir.join(PID_FILE_NAME)
}

pub fn frontend_pid_file_path(dir: &Path, frontend: &str) -> PathBuf {
    dir.join(format!("frontend-{frontend}.pid"))
}

pub fn tray_pid_file_path(dir: &Path) -> PathBuf {
    dir.join(TRAY_PID_FILE_NAME)
}
