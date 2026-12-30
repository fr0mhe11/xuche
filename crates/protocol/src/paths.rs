//! Shared Unix domain socket path resolution for daemon and clients.

use std::env;
use std::path::{Path, PathBuf};

pub const ENV_SOCKET_DIR: &str = "MY_IME_SOCKET_DIR";
pub const INPUT_SOCKET_NAME: &str = "input.sock";
pub const EVENTS_SOCKET_NAME: &str = "events.sock";

/// Resolves the socket directory:
/// 1. `$MY_IME_SOCKET_DIR` if set and non-empty (useful for tests/overrides)
/// 2. `$XDG_RUNTIME_DIR/my-ime` if set and non-empty
/// 3. `<temp_dir>/my-ime` fallback
pub fn default_socket_dir() -> PathBuf {
    if let Ok(dir) = env::var(ENV_SOCKET_DIR) {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    if let Ok(xdg) = env::var("XDG_RUNTIME_DIR") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("my-ime");
        }
    }
    env::temp_dir().join("my-ime")
}

pub fn input_socket_path(dir: &Path) -> PathBuf {
    dir.join(INPUT_SOCKET_NAME)
}

pub fn events_socket_path(dir: &Path) -> PathBuf {
    dir.join(EVENTS_SOCKET_NAME)
}
