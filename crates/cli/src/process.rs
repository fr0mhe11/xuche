//! Process lifecycle and optional frontend supervisor helpers for `xuche`.

use std::env;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use client_sdk::{query_status, query_status_with_timeout, request_shutdown};
use protocol::paths::{
    frontend_pid_file_path, input_socket_path, pid_file_path, tray_pid_file_path, ENV_SOCKET_DIR,
};
use protocol::DaemonStatus;

const START_TIMEOUT: Duration = Duration::from_secs(2);
const STOP_TIMEOUT: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(20);
const PROBE_TIMEOUT: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FrontendKind {
    Wayland,
    Ibus,
    Xim,
}

impl FrontendKind {
    pub const ALL: [Self; 3] = [Self::Wayland, Self::Ibus, Self::Xim];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Wayland => "wayland",
            Self::Ibus => "ibus",
            Self::Xim => "xim",
        }
    }

    pub const fn binary_name(self) -> &'static str {
        match self {
            Self::Wayland => "xuche-wayland",
            Self::Ibus => "xuche-ibus",
            Self::Xim => "xuche-xim",
        }
    }

    pub fn parse(token: &str) -> Result<Self, String> {
        match token.trim().to_ascii_lowercase().as_str() {
            "wayland" => Ok(Self::Wayland),
            "ibus" => Ok(Self::Ibus),
            "xim" => Ok(Self::Xim),
            other => Err(format!(
                "unknown frontend '{other}' (expected one of: wayland, ibus, xim)"
            )),
        }
    }
}

/// Resolves a companion `xuche-*` binary next to the current `xuche` executable
/// first (works out-of-the-box from `target/release/` or `target/debug/`),
/// falling back to `$PATH`.
pub fn find_binary(name: &str) -> PathBuf {
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    PathBuf::from(name)
}

/// Resolves the `xuche-settings` GUI executable:
/// 1. Sibling of the running `xuche` binary (installed bin dir)
/// 2. Repo dev path (`<repo>/apps/settings/xuche-settings` when running from `target/{debug,release}/`)
/// 3. `$PATH` fallback (`xuche-settings`)
pub fn find_settings_binary() -> PathBuf {
    const NAME: &str = "xuche-settings";
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join(NAME);
            if sibling.is_file() {
                return sibling;
            }
            for ancestor in dir.ancestors().skip(1) {
                let repo_candidate = ancestor.join("apps").join("settings").join(NAME);
                if repo_candidate.is_file() {
                    return repo_candidate;
                }
            }
        }
    }
    PathBuf::from(NAME)
}

/// Checks whether a Linux PID exists and is not a zombie using `/proc/<pid>/stat`.
pub fn is_pid_alive(pid: u32) -> bool {
    let stat_path = format!("/proc/{pid}/stat");
    let Ok(content) = fs::read_to_string(stat_path) else {
        return false;
    };
    // Format: `<pid> (<comm>) <state> ...`; parse state after the last `)`.
    let Some(idx) = content.rfind(')') else {
        return false;
    };
    let state = content[idx + 1..].trim_start().chars().next();
    !matches!(state, None | Some('Z') | Some('X'))
}

fn read_pid_file(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse::<u32>().ok()
}

fn terminate_pid(pid: u32) -> bool {
    if !is_pid_alive(pid) {
        return false;
    }
    let _ = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline {
        if !is_pid_alive(pid) {
            return true;
        }
        thread::sleep(POLL_INTERVAL);
    }
    !is_pid_alive(pid)
}

fn open_log_stdio(log_path: Option<&Path>) -> Result<(Stdio, Stdio), String> {
    let Some(path) = log_path else {
        return Ok((Stdio::null(), Stdio::null()));
    };
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|err| format!("failed to open log file {}: {err}", path.display()))?;
    let err_file = file
        .try_clone()
        .map_err(|err| format!("failed to clone log handle: {err}"))?;
    Ok((Stdio::from(file), Stdio::from(err_file)))
}

pub enum StartOutcome {
    AlreadyRunning(DaemonStatus),
    Started(DaemonStatus),
    ForegroundExited(i32),
}

pub fn start_daemon(
    socket_dir: &Path,
    config_path: Option<&Path>,
    foreground: bool,
    log_path: Option<&Path>,
) -> Result<StartOutcome, String> {
    if let Ok(status) = query_status_with_timeout(socket_dir, PROBE_TIMEOUT) {
        return Ok(StartOutcome::AlreadyRunning(status));
    }

    let bin = find_binary("xuche-daemon");
    let mut cmd = Command::new(&bin);
    cmd.arg("--socket-dir").arg(socket_dir);
    if let Some(cfg) = config_path {
        cmd.arg("--config").arg(cfg);
    }

    if foreground {
        let status = cmd
            .status()
            .map_err(|err| format!("failed to execute {}: {err}", bin.display()))?;
        return Ok(StartOutcome::ForegroundExited(status.code().unwrap_or(1)));
    }

    let (stdout, stderr) = open_log_stdio(log_path)?;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
        .spawn()
        .map_err(|err| format!("failed to spawn {}: {err}", bin.display()))?;

    let deadline = Instant::now() + START_TIMEOUT;
    while Instant::now() < deadline {
        if let Ok(Some(exit)) = child.try_wait() {
            return Err(format!(
                "xuche-daemon exited early with status {exit} (run with --foreground or --log to inspect)"
            ));
        }
        if let Ok(status) = query_status_with_timeout(socket_dir, PROBE_TIMEOUT) {
            return Ok(StartOutcome::Started(status));
        }
        thread::sleep(POLL_INTERVAL);
    }

    Err(format!(
        "timed out waiting for xuche-daemon on {}",
        input_socket_path(socket_dir).display()
    ))
}

pub enum FrontendStartOutcome {
    AlreadyRunning(u32),
    Started(u32),
}

pub fn start_frontend(
    kind: FrontendKind,
    socket_dir: &Path,
    log_path: Option<&Path>,
) -> Result<FrontendStartOutcome, String> {
    let pid_path = frontend_pid_file_path(socket_dir, kind.as_str());
    if let Some(pid) = read_pid_file(&pid_path) {
        if is_pid_alive(pid) {
            return Ok(FrontendStartOutcome::AlreadyRunning(pid));
        }
        let _ = fs::remove_file(&pid_path);
    }

    let bin = find_binary(kind.binary_name());
    let (stdout, stderr) = open_log_stdio(log_path)?;
    let mut cmd = Command::new(&bin);
    cmd.env(ENV_SOCKET_DIR, socket_dir)
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr);
    if let Some(log) = log_path {
        cmd.env("XUCHE_LOG", log);
    }

    let mut child = cmd
        .spawn()
        .map_err(|err| format!("failed to spawn {}: {err}", bin.display()))?;
    let pid = child.id();

    thread::sleep(Duration::from_millis(50));
    if let Ok(Some(exit)) = child.try_wait() {
        return Err(format!(
            "{} exited immediately with status {exit}",
            kind.binary_name()
        ));
    }

    let _ = fs::create_dir_all(socket_dir);
    let _ = fs::write(&pid_path, format!("{pid}\n"));
    Ok(FrontendStartOutcome::Started(pid))
}

/// Returns all currently alive frontends launched by `xuche start --frontend`.
pub fn running_frontends(socket_dir: &Path) -> Vec<(FrontendKind, u32)> {
    let mut active = Vec::new();
    for kind in FrontendKind::ALL {
        let pid_path = frontend_pid_file_path(socket_dir, kind.as_str());
        if let Some(pid) = read_pid_file(&pid_path) {
            if is_pid_alive(pid) {
                active.push((kind, pid));
            }
        }
    }
    active
}

pub fn stop_frontends(socket_dir: &Path) -> Vec<(FrontendKind, u32)> {
    let mut stopped = Vec::new();
    for kind in FrontendKind::ALL {
        let pid_path = frontend_pid_file_path(socket_dir, kind.as_str());
        if let Some(pid) = read_pid_file(&pid_path) {
            if is_pid_alive(pid) {
                terminate_pid(pid);
                stopped.push((kind, pid));
            }
            let _ = fs::remove_file(&pid_path);
        }
    }
    stopped
}

pub enum TrayStartOutcome {
    AlreadyRunning(u32),
    Started(u32),
    Skipped(String),
}

/// Launches `xuche-tray` fail-soft: missing binary, spawn error, or early exit
/// (for example in headless/TTY/CI sessions without D-Bus) returns `Skipped`
/// rather than failing `xuche start`.
pub fn start_tray(socket_dir: &Path, log_path: Option<&Path>) -> TrayStartOutcome {
    let pid_path = tray_pid_file_path(socket_dir);
    if let Some(pid) = read_pid_file(&pid_path) {
        if is_pid_alive(pid) {
            return TrayStartOutcome::AlreadyRunning(pid);
        }
        let _ = fs::remove_file(&pid_path);
    }

    let bin = find_binary("xuche-tray");
    let (stdout, stderr) = match open_log_stdio(log_path) {
        Ok(handles) => handles,
        Err(err) => return TrayStartOutcome::Skipped(err),
    };

    let mut child = match Command::new(&bin)
        .arg("--socket-dir")
        .arg(socket_dir)
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            return TrayStartOutcome::Skipped(format!("failed to spawn {}: {err}", bin.display()));
        }
    };
    let pid = child.id();

    thread::sleep(Duration::from_millis(50));
    if let Ok(Some(exit)) = child.try_wait() {
        return TrayStartOutcome::Skipped(format!(
            "xuche-tray exited immediately with status {exit} (no D-Bus session or tray host?)"
        ));
    }

    let _ = fs::create_dir_all(socket_dir);
    let _ = fs::write(&pid_path, format!("{pid}\n"));
    TrayStartOutcome::Started(pid)
}

/// Returns the PID of the currently alive `xuche-tray` launched by `xuche start`.
pub fn running_tray(socket_dir: &Path) -> Option<u32> {
    let pid_path = tray_pid_file_path(socket_dir);
    let pid = read_pid_file(&pid_path)?;
    if is_pid_alive(pid) {
        Some(pid)
    } else {
        None
    }
}

pub fn stop_tray(socket_dir: &Path) -> Option<u32> {
    let pid_path = tray_pid_file_path(socket_dir);
    let pid = read_pid_file(&pid_path)?;
    let stopped = if is_pid_alive(pid) {
        terminate_pid(pid);
        Some(pid)
    } else {
        None
    };
    let _ = fs::remove_file(&pid_path);
    stopped
}

pub struct StopReport {
    pub daemon_stopped: bool,
    pub stopped_frontends: Vec<(FrontendKind, u32)>,
    pub stopped_tray: Option<u32>,
}

pub fn stop_all(socket_dir: &Path) -> Result<StopReport, String> {
    let stopped_tray = stop_tray(socket_dir);
    let stopped_frontends = stop_frontends(socket_dir);
    let sock_path = input_socket_path(socket_dir);
    let pid_path = pid_file_path(socket_dir);

    let daemon_stopped = match request_shutdown(socket_dir) {
        Ok(()) => {
            let deadline = Instant::now() + STOP_TIMEOUT;
            while Instant::now() < deadline {
                if !sock_path.exists()
                    && query_status_with_timeout(socket_dir, PROBE_TIMEOUT).is_err()
                {
                    break;
                }
                thread::sleep(POLL_INTERVAL);
            }
            true
        }
        Err(_) => {
            if let Some(pid) = read_pid_file(&pid_path) {
                let killed = terminate_pid(pid);
                let _ = fs::remove_file(&pid_path);
                killed
            } else {
                false
            }
        }
    };

    if daemon_stopped && query_status(socket_dir).is_ok() {
        return Err("xuche-daemon is still responding after shutdown request".to_string());
    }

    Ok(StopReport {
        daemon_stopped,
        stopped_frontends,
        stopped_tray,
    })
}

/// Switches the active GNOME/IBus engine to `xuche` and verifies via `ibus engine`.
pub fn activate_ibus_engine() -> Result<String, String> {
    // Ignore harmless XWayland setxkbmap exit/stderr warnings on GNOME Wayland
    // and verify the active engine directly with `ibus engine`.
    let _ = Command::new("ibus")
        .args(["engine", "xuche"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    let output = Command::new("ibus")
        .arg("engine")
        .output()
        .map_err(|err| format!("failed to run `ibus engine`: {err}"))?;
    let active = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if active == "xuche" {
        Ok(active)
    } else {
        Err(format!(
            "active IBus engine is '{active}', expected 'xuche' (is xuche.xml registered?)"
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    #[test]
    fn stale_tray_pid_is_not_reported_and_is_cleaned_up_on_stop() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "xuche-cli-stale-pid-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("mkdir");
        let pid_path = tray_pid_file_path(&dir);
        // PID 999_999_999 cannot exist on Linux.
        fs::write(&pid_path, "999999999\n").expect("write stale pid");

        assert_eq!(running_tray(&dir), None);
        assert_eq!(stop_tray(&dir), None);
        assert!(!pid_path.exists(), "stop_tray must remove stale pid file");

        let _ = fs::remove_dir_all(&dir);
    }
}
