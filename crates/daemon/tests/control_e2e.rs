//! Automated E2E tests for daemon control-plane IPC (`Status`, `ReloadConfig`, `Shutdown`)
//! and live hot-reload across active input contexts without restarting clients.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use client_sdk::{query_status, reload_config, request_shutdown, InputClient, OutputSubscriber};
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
        let path =
            std::env::temp_dir().join(format!("xuche-ctrl-e2e-{name}-{}-{id}", std::process::id()));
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

#[tokio::test(flavor = "current_thread")]
async fn current_thread_runtime_handles_concurrent_input_events_reload_and_shutdown() {
    let dir = TempCtrlDir::new("current-thread");
    dir.write_config(
        r#"
layout = "dubeolsik"
initial_mode = "hangul"
flexible_compose_order = false
"#,
    );
    let initial_cfg = Config::load_from_path(dir.config_path()).expect("load initial config");
    let running = start_server_with_config_path(dir.path(), initial_cfg, Some(dir.config_path()))
        .expect("start daemon on current_thread");

    let sub_dir = dir.path().to_path_buf();
    let (sub_connected_tx, sub_connected_rx) = mpsc::channel();
    let (got_event_tx, got_event_rx) = mpsc::channel();
    let sub_thread = thread::spawn(move || {
        let mut sub = OutputSubscriber::connect_in_dir(&sub_dir).expect("connect events.sock");
        sub.set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set read timeout");
        sub_connected_tx.send(()).expect("signal connected");

        let mut saw_event = false;
        while let Some(_event) = sub.next_event().expect("read output event") {
            if !saw_event {
                saw_event = true;
                let _ = got_event_tx.send(());
            }
        }
        saw_event
    });

    let client_dir = dir.path().to_path_buf();
    let config_path = dir.config_path();
    let client_thread = thread::spawn(move || {
        sub_connected_rx.recv().expect("wait subscriber connect");

        let mut client = InputClient::with_socket_dir(&client_dir, ProtocolKind::Ibus);
        assert!(client.connect().is_ok());
        assert!(client.focus_in());

        // Exercise typing on the single-threaded runtime until the subscriber observes
        // at least one broadcast, then verify hot-reload and clean IPC shutdown.
        let r1 = client.key_event(KEY_R, b'r' as u32, Modifiers::empty(), true);
        assert_eq!(r1.preedit.as_deref(), Some("ㄱ"));
        let r2 = client.key_event(KEY_K, b'k' as u32, Modifiers::empty(), true);
        assert_eq!(r2.preedit.as_deref(), Some("가"));
        assert_eq!(client.reset(), KeyResponse::flush_and_bypass("가".into()));

        fs::write(
            &config_path,
            "layout = \"sebeolsik_390\"\ninitial_mode = \"hangul\"\nflexible_compose_order = true\n",
        )
        .expect("update config.toml");
        let reloaded = reload_config(&client_dir).expect("reload config");
        assert_eq!(reloaded.layout, "sebeolsik_390");

        let r3 = client.key_event(KEY_F, 0, Modifiers::empty(), true);
        assert_eq!(r3.preedit.as_deref(), Some("ㅏ"));
        let r4 = client.key_event(KEY_K, 0, Modifiers::empty(), true);
        assert_eq!(r4.preedit.as_deref(), Some("가"));
        assert_eq!(client.reset(), KeyResponse::flush_and_bypass("가".into()));

        assert!(
            got_event_rx.recv_timeout(Duration::from_secs(2)).is_ok(),
            "events.sock subscriber should receive broadcasts while typing"
        );
        request_shutdown(&client_dir).expect("request shutdown");
    });

    running.wait_shutdown().await;
    running.shutdown().await;

    client_thread
        .join()
        .expect("client thread finished cleanly");
    assert!(
        sub_thread
            .join()
            .expect("subscriber thread finished cleanly"),
        "subscriber must have received at least one event before EOF"
    );
}
