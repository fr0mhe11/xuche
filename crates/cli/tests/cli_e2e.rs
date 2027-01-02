//! End-to-end CLI subprocess tests exercising `xuche` (`start`, `status`,
//! `check`, `reload`, `restart`, `stop`) against a real `xuche-daemon` process
//! in an isolated temporary socket directory.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use client_sdk::InputClient;
use protocol::keycode::*;
use protocol::{Modifiers, ProtocolKind};

static CLI_TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempCliEnv {
    dir: PathBuf,
    cli_bin: PathBuf,
}

impl TempCliEnv {
    fn new(name: &str) -> Self {
        let id = CLI_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("xuche-cli-e2e-{name}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp cli dir");
        let cli_bin = PathBuf::from(env!("CARGO_BIN_EXE_xuche"));
        Self { dir, cli_bin }
    }

    fn socket_dir(&self) -> &Path {
        &self.dir
    }

    fn config_path(&self) -> PathBuf {
        self.dir.join("config.toml")
    }

    fn write_config(&self, content: &str) {
        fs::write(self.config_path(), content).expect("write config.toml");
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(&self.cli_bin)
            .arg("--socket-dir")
            .arg(self.socket_dir())
            .arg("--config")
            .arg(self.config_path())
            .args(args)
            .output()
            .expect("execute xuche cli")
    }
}

impl Drop for TempCliEnv {
    fn drop(&mut self) {
        let _ = self.run(&["stop"]);
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn cli_full_lifecycle_start_status_check_reload_restart_stop() {
    let env = TempCliEnv::new("lifecycle");
    let daemon_bin = env
        .cli_bin
        .parent()
        .expect("cli bin parent")
        .join("xuche-daemon");
    assert!(
        daemon_bin.is_file(),
        "expected sibling xuche-daemon at {} (build workspace or `-p daemon` first)",
        daemon_bin.display()
    );

    env.write_config(
        r#"
layout = "dubeolsik"
initial_mode = "hangul"
"#,
    );

    // 1. Initially stopped (exit code 3 per LSB/systemd convention).
    let st0 = env.run(&["status"]);
    assert_eq!(st0.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&st0.stdout).contains("status: stopped"));

    // 2. Start daemon (--no-tray keeps test isolated from host desktop tray) + idempotent second start.
    let start1 = env.run(&["start", "--no-tray"]);
    assert!(
        start1.status.success(),
        "start failed: {}",
        String::from_utf8_lossy(&start1.stderr)
    );
    assert!(String::from_utf8_lossy(&start1.stdout).contains("started xuche-daemon"));
    assert!(
        !env.socket_dir().join("output-tray.pid").exists(),
        "--no-tray must not spawn xuche-tray"
    );

    let start2 = env.run(&["start", "--no-tray"]);
    assert!(start2.status.success());
    assert!(String::from_utf8_lossy(&start2.stdout).contains("already running"));

    // 3. Status (text & JSON).
    let st1 = env.run(&["status", "--json"]);
    assert!(st1.status.success());
    let st1_json: serde_json::Value =
        serde_json::from_slice(&st1.stdout).expect("parse status --json");
    let pid1 = st1_json["pid"].as_u64().expect("pid in status json");
    assert_eq!(st1_json["layout"].as_str(), Some("dubeolsik"));

    // 4. `xuche check` succeeds (exit 0) against live daemon.
    let chk = env.run(&["check"]);
    assert!(
        chk.status.success(),
        "check failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&chk.stdout),
        String::from_utf8_lossy(&chk.stderr)
    );
    assert!(String::from_utf8_lossy(&chk.stdout).contains("Engine IPC smoke"));

    // 5. Connect an active client, edit config.toml to sebeolsik_390, and run `xuche reload`.
    let mut client = InputClient::with_socket_dir(env.socket_dir(), ProtocolKind::Ibus);
    assert!(client.connect().is_ok());
    assert!(client.focus_in());

    env.write_config(
        r#"
layout = "sebeolsik_390"
initial_mode = "hangul"
flexible_compose_order = true
"#,
    );
    let rel = env.run(&["reload"]);
    assert!(
        rel.status.success(),
        "reload failed: {}",
        String::from_utf8_lossy(&rel.stderr)
    );
    assert!(String::from_utf8_lossy(&rel.stdout).contains("layout=sebeolsik_390"));

    // Verify existing client immediately uses reloaded sebeolsik_390 + 모아치기.
    client.key_event(KEY_F, 0, Modifiers::empty(), true); // ㅏ
    client.key_event(KEY_K, 0, Modifiers::empty(), true); // ㄱ -> 가
    assert_eq!(client.reset().commit.as_deref(), Some("가"));

    // 6. Broken TOML -> `xuche reload` returns non-zero while daemon keeps sebeolsik_390.
    env.write_config("layout = [invalid toml\n");
    let bad_rel = env.run(&["reload"]);
    assert!(!bad_rel.status.success());
    let st_after_bad = env.run(&["status", "--json"]);
    assert!(st_after_bad.status.success());
    let st_after_bad_json: serde_json::Value =
        serde_json::from_slice(&st_after_bad.stdout).expect("parse status");
    assert_eq!(st_after_bad_json["layout"].as_str(), Some("sebeolsik_390"));

    // 7. Restore valid config -> `xuche restart` spawns a fresh PID with sebeolsik_final.
    env.write_config(
        r#"
layout = "sebeolsik_final"
initial_mode = "hangul"
"#,
    );
    let rst = env.run(&["restart"]);
    assert!(
        rst.status.success(),
        "restart failed: {}",
        String::from_utf8_lossy(&rst.stderr)
    );
    let st2 = env.run(&["status", "--json"]);
    assert!(st2.status.success());
    let st2_json: serde_json::Value =
        serde_json::from_slice(&st2.stdout).expect("parse restarted status");
    let pid2 = st2_json["pid"].as_u64().expect("restarted pid");
    assert_ne!(pid1, pid2);
    assert_eq!(st2_json["layout"].as_str(), Some("sebeolsik_final"));

    // 8. `xuche stop` cleanly terminates daemon and `status` returns stopped (exit 3).
    let stop = env.run(&["stop"]);
    assert!(stop.status.success());
    assert!(String::from_utf8_lossy(&stop.stdout).contains("stopped xuche-daemon"));

    let st3 = env.run(&["status"]);
    assert_eq!(st3.status.code(), Some(3));
}

#[test]
fn cli_start_is_fail_soft_when_tray_has_no_dbus() {
    let env = TempCliEnv::new("tray-fail-soft");
    env.write_config(
        r#"
layout = "dubeolsik"
initial_mode = "latin"
"#,
    );

    // Point D-Bus session address at an unreachable socket so xuche-tray cannot
    // connect to the host tray (simulating headless/TTY/CI) and verify `xuche start`
    // still succeeds fail-soft.
    let start = Command::new(&env.cli_bin)
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            "unix:path=/nonexistent/xuche-test-dbus",
        )
        .arg("--socket-dir")
        .arg(env.socket_dir())
        .arg("--config")
        .arg(env.config_path())
        .arg("start")
        .output()
        .expect("execute xuche start");

    assert!(
        start.status.success(),
        "start must stay fail-soft without D-Bus: stderr={}",
        String::from_utf8_lossy(&start.stderr)
    );
    assert!(String::from_utf8_lossy(&start.stdout).contains("started xuche-daemon"));
    assert!(String::from_utf8_lossy(&start.stderr).contains("skipping xuche-tray"));
    assert!(!env.socket_dir().join("output-tray.pid").exists());

    let st = env.run(&["status"]);
    assert!(st.status.success());
    assert!(!String::from_utf8_lossy(&st.stdout).contains("tray: running"));
}
