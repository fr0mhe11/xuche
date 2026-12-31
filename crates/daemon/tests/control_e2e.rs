//! Automated E2E tests for daemon control-plane IPC (`Status`, `ReloadConfig`, `Shutdown`)
//! and live hot-reload across active input contexts without restarting clients.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use client_sdk::{query_status, reload_config, request_shutdown, InputClient};
use config::Config;
use daemon::start_server_with_config_path;
use protocol::keycode::*;
use protocol::{InputMode, KeyResponse, Modifiers, ProtocolKind};

static CTRL_TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempCtrlDir {
    path: PathBuf,
}

impl TempCtrlDir {
    fn new(name: &str) -> Self {
        let id = CTRL_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "my-ime-ctrl-e2e-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn config_path(&self) -> PathBuf {
        self.path.join("config.toml")
    }

    fn write_config(&self, content: &str) {
        fs::write(self.config_path(), content).expect("write config.toml");
    }
}

impl Drop for TempCtrlDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_reload_updates_active_context_and_rejects_broken_toml_safely() {
    let dir = TempCtrlDir::new("hot-reload");
    dir.write_config(
        r#"
layout = "dubeolsik"
initial_mode = "hangul"
flexible_compose_order = false
"#,
    );
    let initial_cfg = Config::load_from_path(dir.config_path()).expect("load initial config");
    let running = start_server_with_config_path(dir.path(), initial_cfg, Some(dir.config_path()))
        .expect("start daemon");

    // 1. Daemon PID file and initial Status check.
    assert!(running.pid_file_path().is_file());
    let status1 = query_status(dir.path()).expect("query initial status");
    assert_eq!(status1.pid, std::process::id());
    assert_eq!(status1.layout, "dubeolsik");
    assert!(!status1.flexible_compose_order);
    assert_eq!(status1.mode, InputMode::Hangul);
    assert_eq!(status1.active_contexts, 0);

    // 2. Connect an active client and type partial 2-bulsik preedit `가`.
    let mut client = InputClient::with_socket_dir(dir.path(), ProtocolKind::Ibus);
    assert!(client.connect().is_ok());
    assert!(client.focus_in());
    client.key_event(KEY_R, b'r' as u32, Modifiers::empty(), true);
    assert_eq!(
        client
            .key_event(KEY_K, b'k' as u32, Modifiers::empty(), true)
            .preedit
            .as_deref(),
        Some("가")
    );
    assert_eq!(query_status(dir.path()).expect("status").active_contexts, 1);

    // 3. Edit config.toml to sebeolsik_390 + flexible_compose_order=true and hot-reload.
    dir.write_config(
        r#"
layout = "sebeolsik_390"
initial_mode = "hangul"
flexible_compose_order = true
"#,
    );
    let status2 = reload_config(dir.path()).expect("hot-reload sebeolsik_390");
    assert_eq!(status2.layout, "sebeolsik_390");
    assert!(status2.flexible_compose_order);
    assert_eq!(status2.active_contexts, 1);

    // 4. Same existing context (no reconnect!) immediately composes Sebeolsik 390 + 모아치기:
    //    `ㅏ(KEY_F)` + `ㄱ(KEY_K)` -> `가`!
    assert_eq!(
        client
            .key_event(KEY_F, 0, Modifiers::empty(), true)
            .preedit
            .as_deref(),
        Some("ㅏ")
    );
    assert_eq!(
        client
            .key_event(KEY_K, 0, Modifiers::empty(), true)
            .preedit
            .as_deref(),
        Some("가")
    );
    assert_eq!(client.reset(), KeyResponse::flush_and_bypass("가".into()));

    // 5. Write invalid TOML -> reload_config MUST fail while preserving active sebeolsik_390 config.
    dir.write_config("layout = \"not_a_real_layout\"\n");
    assert!(reload_config(dir.path()).is_err());

    let status3 = query_status(dir.path()).expect("status after failed reload");
    assert_eq!(status3.layout, "sebeolsik_390");
    assert!(status3.flexible_compose_order);

    // 6. IPC Shutdown triggers wait_shutdown() cleanly and shutdown() removes sockets + PID file.
    request_shutdown(dir.path()).expect("request shutdown");
    running.wait_shutdown().await;
    let pid_file = running.pid_file_path().to_path_buf();
    let input_sock = running.input_socket_path().to_path_buf();
    running.shutdown().await;
    assert!(!pid_file.exists());
    assert!(!input_sock.exists());
}
