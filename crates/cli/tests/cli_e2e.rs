//! End-to-end CLI subprocess tests exercising `my-ime` (`start`, `status`,
//! `check`, `reload`, `restart`, `stop`) against a real `my-ime-daemon` process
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
            std::env::temp_dir().join(format!("my-ime-cli-e2e-{name}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp cli dir");
        let cli_bin = PathBuf::from(env!("CARGO_BIN_EXE_my-ime"));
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
            .expect("execute my-ime cli")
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
        .join("my-ime-daemon");
    assert!(
        daemon_bin.is_file(),
        "expected sibling my-ime-daemon at {} (build workspace or `-p daemon` first)",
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

    // 2. Start daemon + verify idempotent second start.
    let start1 = env.run(&["start"]);
    assert!(
        start1.status.success(),
        "start failed: {}",
        String::from_utf8_lossy(&start1.stderr)
    );
    assert!(String::from_utf8_lossy(&start1.stdout).contains("started my-ime-daemon"));

    let start2 = env.run(&["start"]);
    assert!(start2.status.success());
    assert!(String::from_utf8_lossy(&start2.stdout).contains("already running"));

    // 3. Status (text & JSON).
    let st1 = env.run(&["status", "--json"]);
    assert!(st1.status.success());
    let st1_json: serde_json::Value =
        serde_json::from_slice(&st1.stdout).expect("parse status --json");
    let pid1 = st1_json["pid"].as_u64().expect("pid in status json");
    assert_eq!(st1_json["layout"].as_str(), Some("dubeolsik"));

    // 4. `my-ime check` succeeds (exit 0) against live daemon.
    let chk = env.run(&["check"]);
    assert!(
        chk.status.success(),
        "check failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&chk.stdout),
        String::from_utf8_lossy(&chk.stderr)
    );
    assert!(String::from_utf8_lossy(&chk.stdout).contains("Engine IPC smoke"));

    // 5. Connect an active client, edit config.toml to sebeolsik_390, and run `my-ime reload`.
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

    // 6. Broken TOML -> `my-ime reload` returns non-zero while daemon keeps sebeolsik_390.
    env.write_config("layout = [invalid toml\n");
    let bad_rel = env.run(&["reload"]);
    assert!(!bad_rel.status.success());
    let st_after_bad = env.run(&["status", "--json"]);
    assert!(st_after_bad.status.success());
    let st_after_bad_json: serde_json::Value =
        serde_json::from_slice(&st_after_bad.stdout).expect("parse status");
    assert_eq!(st_after_bad_json["layout"].as_str(), Some("sebeolsik_390"));

    // 7. Restore valid config -> `my-ime restart` spawns a fresh PID with sebeolsik_final.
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

    // 8. `my-ime stop` cleanly terminates daemon and `status` returns stopped (exit 3).
    let stop = env.run(&["stop"]);
    assert!(stop.status.success());
    assert!(String::from_utf8_lossy(&stop.stdout).contains("stopped my-ime-daemon"));

    let st3 = env.run(&["status"]);
    assert_eq!(st3.status.code(), Some(3));
}
