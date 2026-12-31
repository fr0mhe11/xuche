//! IBus private D-Bus address discovery and connection setup.
//!
//! `ibus-daemon` hosts its own private D-Bus server (not the standard desktop
//! session bus). Resolution order:
//! 1. `MY_IME_IBUS_ADDRESS`
//! 2. `IBUS_ADDRESS`
//! 3. `~/.config/ibus/bus/*` matched by `/etc/machine-id` + `WAYLAND_DISPLAY`/`DISPLAY`,
//!    falling back to the most recently modified bus file.

use std::env;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use zbus::connection::Builder;
use zbus::Connection;

const ENV_MY_IME_IBUS_ADDRESS: &str = "MY_IME_IBUS_ADDRESS";
const ENV_IBUS_ADDRESS: &str = "IBUS_ADDRESS";
const MACHINE_ID_PATHS: [&str; 2] = ["/etc/machine-id", "/var/lib/dbus/machine-id"];

#[derive(Debug)]
pub enum BusError {
    AddressNotFound(String),
    Connect(zbus::Error),
}

impl fmt::Display for BusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AddressNotFound(msg) => write!(f, "IBus private D-Bus address not found: {msg}"),
            Self::Connect(err) => write!(f, "failed to connect to IBus private D-Bus: {err}"),
        }
    }
}

impl std::error::Error for BusError {}

/// Discovers the `ibus-daemon` private D-Bus address and opens a `zbus::Connection`.
pub async fn connect_ibus_daemon() -> Result<(Connection, String), BusError> {
    let addr = discover_ibus_address()?;
    let conn = Builder::address(addr.as_str())
        .map_err(BusError::Connect)?
        .build()
        .await
        .map_err(BusError::Connect)?;
    Ok((conn, addr))
}

/// Resolves the private IBus D-Bus address from the current process environment and filesystem.
pub fn discover_ibus_address() -> Result<String, BusError> {
    let my_ime_addr = env::var(ENV_MY_IME_IBUS_ADDRESS).ok();
    let ibus_addr = env::var(ENV_IBUS_ADDRESS).ok();
    let bus_dir = default_ibus_bus_dir();
    let machine_id = read_machine_id();
    let wayland_display = env::var("WAYLAND_DISPLAY").ok();
    let x_display = env::var("DISPLAY").ok();

    resolve_ibus_address(
        my_ime_addr.as_deref(),
        ibus_addr.as_deref(),
        bus_dir.as_deref(),
        machine_id.as_deref(),
        wayland_display.as_deref(),
        x_display.as_deref(),
    )
}

fn default_ibus_bus_dir() -> Option<PathBuf> {
    if let Ok(xdg) = env::var("XDG_CONFIG_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed).join("ibus").join("bus"));
        }
    }
    env::var_os("HOME").map(|home| PathBuf::from(home).join(".config").join("ibus").join("bus"))
}

fn read_machine_id() -> Option<String> {
    for path in MACHINE_ID_PATHS {
        if let Ok(content) = fs::read_to_string(path) {
            let trimmed = content.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Pure resolver separated for deterministic unit testing without mutating global env vars.
pub fn resolve_ibus_address(
    my_ime_addr: Option<&str>,
    ibus_addr: Option<&str>,
    bus_dir: Option<&Path>,
    machine_id: Option<&str>,
    wayland_display: Option<&str>,
    x_display: Option<&str>,
) -> Result<String, BusError> {
    if let Some(addr) = non_empty_trimmed(my_ime_addr) {
        return Ok(addr.to_string());
    }
    if let Some(addr) = non_empty_trimmed(ibus_addr) {
        return Ok(addr.to_string());
    }

    let dir = bus_dir.ok_or_else(|| {
        BusError::AddressNotFound(
            "neither MY_IME_IBUS_ADDRESS, IBUS_ADDRESS, nor HOME is set".into(),
        )
    })?;

    discover_from_bus_dir(dir, machine_id, wayland_display, x_display)
}

/// Parses `IBUS_ADDRESS=...` from the contents of an `~/.config/ibus/bus/*` file.
pub fn parse_bus_file_contents(contents: &str) -> Option<String> {
    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let stripped = line.strip_prefix("export ").map(str::trim).unwrap_or(line);
        if let Some(value) = stripped.strip_prefix("IBUS_ADDRESS=") {
            let trimmed = value.trim();
            let unquoted = strip_matching_quotes(trimmed).trim();
            if !unquoted.is_empty() {
                return Some(unquoted.to_string());
            }
        }
    }
    None
}

fn strip_matching_quotes(s: &str) -> &str {
    if s.len() >= 2 {
        let bytes = s.as_bytes();
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        if (first == b'\'' && last == b'\'') || (first == b'"' && last == b'"') {
            return &s[1..s.len() - 1];
        }
    }
    s
}

fn non_empty_trimmed(val: Option<&str>) -> Option<&str> {
    val.map(str::trim).filter(|s| !s.is_empty())
}

/// Converts an X11 `DISPLAY` (e.g. `:0.0`, `localhost:10.0`) into libibus's `(host, display_num)`.
fn parse_x_display(display: &str) -> Option<(String, String)> {
    let trimmed = display.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (raw_host, rest) = trimmed.rsplit_once(':')?;
    let host = if raw_host.is_empty() {
        "unix".to_string()
    } else {
        raw_host.to_string()
    };
    let num = rest.split('.').next()?.trim();
    if num.is_empty() {
        return None;
    }
    Some((host, num.to_string()))
}

fn build_candidate_filenames(
    machine_id: Option<&str>,
    wayland_display: Option<&str>,
    x_display: Option<&str>,
) -> Vec<String> {
    let Some(mid) = non_empty_trimmed(machine_id) else {
        return Vec::new();
    };
    let mut candidates = Vec::new();

    // libibus writes `<machine-id>-unix-<WAYLAND_DISPLAY>` on Wayland sessions.
    if let Some(wl) = non_empty_trimmed(wayland_display) {
        candidates.push(format!("{mid}-unix-{wl}"));
        candidates.push(format!("{mid}-{wl}"));
    }

    // libibus writes `<machine-id>-<host>-<display_num>` (host defaults to "unix") on X11.
    if let Some(disp) = non_empty_trimmed(x_display) {
        if let Some((host, num)) = parse_x_display(disp) {
            let name = format!("{mid}-{host}-{num}");
            if !candidates.contains(&name) {
                candidates.push(name);
            }
        }
    }

    candidates
}

fn read_bus_file_address(path: &Path) -> Option<String> {
    let contents = fs::read_to_string(path).ok()?;
    parse_bus_file_contents(&contents)
}

fn discover_from_bus_dir(
    dir: &Path,
    machine_id: Option<&str>,
    wayland_display: Option<&str>,
    x_display: Option<&str>,
) -> Result<String, BusError> {
    // 1. Exact machine-id + display match.
    for filename in build_candidate_filenames(machine_id, wayland_display, x_display) {
        let candidate = dir.join(&filename);
        if candidate.is_file() {
            if let Some(addr) = read_bus_file_address(&candidate) {
                return Ok(addr);
            }
        }
    }

    // 2. Fallback: scan directory entries and pick the most recently modified valid bus file
    //    (preferring entries matching machine_id if present).
    let entries = fs::read_dir(dir).map_err(|err| {
        BusError::AddressNotFound(format!("cannot read {}: {err}", dir.display()))
    })?;

    let mid_prefix = non_empty_trimmed(machine_id).map(|m| format!("{m}-"));
    let mut files: Vec<(bool, SystemTime, PathBuf)> = Vec::new();

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let matches_machine = mid_prefix.as_ref().is_some_and(|prefix| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name.starts_with(prefix))
        });
        files.push((matches_machine, mtime, path));
    }

    // Prefer machine-id match first, then newest mtime, then deterministic path order.
    files.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| b.2.cmp(&a.2))
    });

    for (_, _, path) in files {
        if let Some(addr) = read_bus_file_address(&path) {
            return Ok(addr);
        }
    }

    Err(BusError::AddressNotFound(format!(
        "no valid IBUS_ADDRESS found under {}",
        dir.display()
    )))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn make_temp_dir(label: &str) -> PathBuf {
        let unique = format!(
            "my-ime-ibus-engine-test-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let dir = env::temp_dir().join(unique);
        fs::create_dir_all(&dir).expect("create temp bus dir");
        dir
    }

    #[test]
    fn parse_bus_file_extracts_address_and_ignores_comments() {
        let sample = "\
# This file is created by ibus-daemon, please do not modify it.
IBUS_ADDRESS=unix:path=/home/user/.cache/ibus/dbus-abc123,guid=deadbeef
IBUS_DAEMON_PID=4242
";
        assert_eq!(
            parse_bus_file_contents(sample).as_deref(),
            Some("unix:path=/home/user/.cache/ibus/dbus-abc123,guid=deadbeef")
        );

        let quoted = "export IBUS_ADDRESS='unix:abstract=/tmp/dbus-quoted,guid=1234'\n";
        assert_eq!(
            parse_bus_file_contents(quoted).as_deref(),
            Some("unix:abstract=/tmp/dbus-quoted,guid=1234")
        );

        let empty = "# comment only\nIBUS_DAEMON_PID=100\n";
        assert_eq!(parse_bus_file_contents(empty), None);
    }

    #[test]
    fn env_priority_prefers_my_ime_then_ibus_then_bus_dir() {
        let dir = make_temp_dir("priority");
        fs::write(
            dir.join("machine123-unix-wayland-0"),
            "IBUS_ADDRESS=unix:path=/from/file\n",
        )
        .expect("write file");

        assert_eq!(
            resolve_ibus_address(
                Some("unix:path=/from/my-ime"),
                Some("unix:path=/from/ibus"),
                Some(&dir),
                Some("machine123"),
                Some("wayland-0"),
                Some(":0"),
            )
            .expect("priority 1"),
            "unix:path=/from/my-ime"
        );

        assert_eq!(
            resolve_ibus_address(
                Some("   "),
                Some("unix:path=/from/ibus"),
                Some(&dir),
                Some("machine123"),
                Some("wayland-0"),
                Some(":0"),
            )
            .expect("priority 2"),
            "unix:path=/from/ibus"
        );

        assert_eq!(
            resolve_ibus_address(
                None,
                None,
                Some(&dir),
                Some("machine123"),
                Some("wayland-0"),
                Some(":0"),
            )
            .expect("priority 3"),
            "unix:path=/from/file"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bus_dir_matches_wayland_and_x11_and_falls_back_to_latest() {
        let dir = make_temp_dir("match");
        let x11_file = dir.join("mid001-unix-0");
        let wl_file = dir.join("mid001-unix-wayland-1");
        let other_file = dir.join("other-unix-9");

        fs::write(&x11_file, "IBUS_ADDRESS=unix:path=/x11\n").expect("write x11");
        fs::write(&wl_file, "IBUS_ADDRESS=unix:path=/wayland\n").expect("write wl");
        fs::write(&other_file, "IBUS_ADDRESS=unix:path=/other\n").expect("write other");

        // Exact Wayland match wins over X11 when WAYLAND_DISPLAY is present.
        assert_eq!(
            resolve_ibus_address(
                None,
                None,
                Some(&dir),
                Some("mid001"),
                Some("wayland-1"),
                Some(":0.0"),
            )
            .expect("wayland match"),
            "unix:path=/wayland"
        );

        // Exact X11 match parses `:0.0` -> `unix-0`.
        assert_eq!(
            resolve_ibus_address(None, None, Some(&dir), Some("mid001"), None, Some(":0.0"))
                .expect("x11 match"),
            "unix:path=/x11"
        );

        // Fallback when display does not match: pick most recently modified file.
        let older_time = SystemTime::now() - Duration::from_secs(60);
        let newest_time = SystemTime::now();
        let older_file = dir.join("zzz-old");
        let newer_file = dir.join("aaa-new");
        fs::write(&older_file, "IBUS_ADDRESS=unix:path=/older\n").expect("write older");
        fs::write(&newer_file, "IBUS_ADDRESS=unix:path=/newer\n").expect("write newer");
        let _ = fs::File::open(&older_file).and_then(|f| f.set_modified(older_time));
        let _ = fs::File::open(&x11_file).and_then(|f| f.set_modified(older_time));
        let _ = fs::File::open(&wl_file).and_then(|f| f.set_modified(older_time));
        let _ = fs::File::open(&other_file).and_then(|f| f.set_modified(older_time));
        let _ = fs::File::open(&newer_file).and_then(|f| f.set_modified(newest_time));

        assert_eq!(
            resolve_ibus_address(
                None,
                None,
                Some(&dir),
                Some("unknown-mid"),
                Some("wayland-99"),
                Some(":99"),
            )
            .expect("latest fallback"),
            "unix:path=/newer"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
