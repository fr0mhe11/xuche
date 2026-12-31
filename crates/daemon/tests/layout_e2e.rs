//! Automated E2E tests for physical evdev keycode layouts (`dubeolsik`,
//! `sebeolsik_390`, `sebeolsik_final`) and `flexible_compose_order` across the
//! full `config.toml -> my-ime-daemon (Unix sockets) -> InputClient / OutputSubscriber`
//! IPC pipeline.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use client_sdk::{InputClient, OutputSubscriber};
use config::Config;
use daemon::start_server;
use protocol::keycode::*;
use protocol::{keysym, InputMode, KeyResponse, Modifiers, OutputEvent, ProtocolKind};

static LAYOUT_TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempTestDir {
    path: PathBuf,
}

impl TempTestDir {
    fn new(name: &str) -> Self {
        let id = LAYOUT_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "my-ime-layout-e2e-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn write_config(&self, toml_content: &str) -> Config {
        let cfg_path = self.path.join("config.toml");
        fs::write(&cfg_path, toml_content).expect("write config.toml");
        Config::load_from_path(&cfg_path).expect("load config.toml")
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn wait_subscriber_ready(client: &mut InputClient, sub: &mut OutputSubscriber) {
    sub.set_read_timeout(Some(Duration::from_millis(20)))
        .expect("set subscriber timeout");
    for attempt in 0..50 {
        assert!(client.set_cursor_rect(-1, attempt, 0, 0));
        while let Ok(Some(ev)) = sub.next_event() {
            if matches!(ev, OutputEvent::CursorRectChanged { x: -1, y, .. } if y == attempt) {
                return;
            }
        }
    }
    panic!("output subscriber did not become ready in time");
}

fn drain_events(sub: &mut OutputSubscriber) -> Vec<OutputEvent> {
    sub.set_read_timeout(Some(Duration::from_millis(30)))
        .expect("set read timeout");
    let mut out = Vec::new();
    while let Ok(Some(ev)) = sub.next_event() {
        out.push(ev);
    }
    out
}

fn press_hw(client: &mut InputClient, keycode: u32, sym: u32, mods: Modifiers) -> KeyResponse {
    client.key_event(keycode, sym, mods, true)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_toml_sebeolsik_390_ipc_uk_dvorak_and_output_events() {
    let dir = TempTestDir::new("sebeolsik-390");
    let cfg = dir.write_config(
        r#"
layout = "sebeolsik_390"
initial_mode = "latin"
flexible_compose_order = false
"#,
    );
    let running = start_server(dir.path(), cfg).expect("start daemon");

    let mut client = InputClient::with_socket_dir(dir.path(), ProtocolKind::Ibus);
    assert!(client.connect().is_ok());
    let mut sub = OutputSubscriber::connect_in_dir(dir.path()).expect("connect subscriber");
    wait_subscriber_ready(&mut client, &mut sub);
    assert!(client.focus_in());
    let _ = drain_events(&mut sub);

    // 1. In Latin mode, UK QWERTY keys (Shift+2 = `"`, Shift+3 = `£`) bypass untouched.
    assert_eq!(
        press_hw(&mut client, KEY_2, b'"' as u32, Modifiers::SHIFT),
        KeyResponse::bypass()
    );
    assert_eq!(
        press_hw(&mut client, KEY_3, 0x00a3, Modifiers::SHIFT),
        KeyResponse::bypass()
    );

    // 2. Toggle to Hangul mode via Hangul key.
    assert_eq!(
        press_hw(&mut client, 0, keysym::HANGUL, Modifiers::empty()),
        KeyResponse::handled()
    );

    // 3. Type `간` using Dvorak keysyms (`t`, `u`, `o`) with real evdev keycodes (KEY_K, KEY_F, KEY_S).
    assert_eq!(
        press_hw(&mut client, KEY_K, b't' as u32, Modifiers::empty())
            .preedit
            .as_deref(),
        Some("ㄱ")
    );
    assert_eq!(
        press_hw(&mut client, KEY_F, b'u' as u32, Modifiers::empty())
            .preedit
            .as_deref(),
        Some("가")
    );
    assert_eq!(
        press_hw(&mut client, KEY_S, b'o' as u32, Modifiers::empty())
            .preedit
            .as_deref(),
        Some("간")
    );

    // 4. UK QWERTY Shift+2 (`"`) in Hangul 390 flushes `간` + commits `@` atomically.
    assert_eq!(
        press_hw(&mut client, KEY_2, b'"' as u32, Modifiers::SHIFT),
        KeyResponse::flush_and_handle("간@".into())
    );

    // 5. UK QWERTY Shift+' (`@`) with empty preedit commits `"` with preedit=None.
    assert_eq!(
        press_hw(&mut client, KEY_APOSTROPHE, b'@' as u32, Modifiers::SHIFT),
        KeyResponse::commit_only("\"".into())
    );

    // 6. Verify OutputEvent stream reflects mode change, preedit progression, and flush clear.
    let events = drain_events(&mut sub);
    assert!(events.contains(&OutputEvent::ModeChanged {
        mode: InputMode::Hangul
    }));
    assert!(events.contains(&OutputEvent::PreeditChanged { text: "간".into() }));
    assert!(events.contains(&OutputEvent::PreeditChanged {
        text: String::new()
    }));

    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_toml_sebeolsik_final_and_flexible_compose_order_e2e() {
    let dir = TempTestDir::new("sebeolsik-final-flex");
    let cfg = dir.write_config(
        r#"
layout = "sebeolsik_final"
initial_mode = "hangul"
flexible_compose_order = true
"#,
    );
    let running = start_server(dir.path(), cfg).expect("start daemon");

    let mut client = InputClient::with_socket_dir(dir.path(), ProtocolKind::Wayland);
    assert!(client.connect().is_ok());
    assert!(client.focus_in());

    // 1. Out-of-order 모아치기: ㅏ(KEY_F) + ㄱ(KEY_K) -> 가, then dedicated ㄵ(Shift+E) -> 갅.
    assert_eq!(
        press_hw(&mut client, KEY_F, 0, Modifiers::empty())
            .preedit
            .as_deref(),
        Some("ㅏ")
    );
    assert_eq!(
        press_hw(&mut client, KEY_K, 0, Modifiers::empty())
            .preedit
            .as_deref(),
        Some("가")
    );
    assert_eq!(
        press_hw(&mut client, KEY_E, 0, Modifiers::SHIFT)
            .preedit
            .as_deref(),
        Some("갅")
    );

    // 2. Final literal `※` (Shift+Grave) commits `갅※` atomically.
    assert_eq!(
        press_hw(&mut client, KEY_GRAVE, b'~' as u32, Modifiers::SHIFT),
        KeyResponse::flush_and_handle("갅※".into())
    );

    // 3. Out-of-order ㄱ(KEY_K) + $ㄱ(KEY_X) + ㅏ(KEY_F) -> 각, then numpad KP_5 flushes & bypasses.
    assert_eq!(
        press_hw(&mut client, KEY_K, 0, Modifiers::empty())
            .preedit
            .as_deref(),
        Some("ㄱ")
    );
    assert_eq!(
        press_hw(&mut client, KEY_X, 0, Modifiers::empty())
            .preedit
            .as_deref(),
        Some("ㄱㄱ")
    );
    assert_eq!(
        press_hw(&mut client, KEY_F, 0, Modifiers::empty())
            .preedit
            .as_deref(),
        Some("각")
    );
    assert_eq!(
        press_hw(&mut client, KEY_KP5, 0xffb5, Modifiers::empty()),
        KeyResponse::flush_and_bypass("각".into())
    );

    // 4. 3-bulsik doubled choseong 까 + BackSpace step-by-step decomposition over IPC.
    press_hw(&mut client, KEY_K, 0, Modifiers::empty());
    press_hw(&mut client, KEY_K, 0, Modifiers::empty());
    press_hw(&mut client, KEY_F, 0, Modifiers::empty());
    assert_eq!(
        press_hw(
            &mut client,
            KEY_BACKSPACE,
            keysym::BACKSPACE,
            Modifiers::empty()
        )
        .preedit
        .as_deref(),
        Some("ㄲ")
    );
    assert_eq!(
        press_hw(
            &mut client,
            KEY_BACKSPACE,
            keysym::BACKSPACE,
            Modifiers::empty()
        )
        .preedit
        .as_deref(),
        Some("ㄱ")
    );
    assert_eq!(
        press_hw(
            &mut client,
            KEY_BACKSPACE,
            keysym::BACKSPACE,
            Modifiers::empty()
        )
        .preedit
        .as_deref(),
        Some("")
    );
    assert_eq!(
        press_hw(
            &mut client,
            KEY_BACKSPACE,
            keysym::BACKSPACE,
            Modifiers::empty()
        ),
        KeyResponse::bypass()
    );

    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dubeolsik_dvorak_and_identical_repeat_regression_e2e() {
    let dir = TempTestDir::new("dubeolsik-dvorak");
    let cfg = dir.write_config(
        r#"
layout = "dubeolsik"
initial_mode = "hangul"
"#,
    );
    let running = start_server(dir.path(), cfg).expect("start daemon");

    let mut client = InputClient::with_socket_dir(dir.path(), ProtocolKind::Ibus);
    assert!(client.connect().is_ok());
    assert!(client.focus_in());

    // Dvorak keysyms (`p`, `t`, `o`) with hardware KEY_R, KEY_K, KEY_S compose `간`.
    press_hw(&mut client, KEY_R, b'p' as u32, Modifiers::empty());
    press_hw(&mut client, KEY_K, b't' as u32, Modifiers::empty());
    press_hw(&mut client, KEY_S, b'o' as u32, Modifiers::empty());
    assert_eq!(
        press_hw(&mut client, KEY_SPACE, keysym::SPACE, Modifiers::empty()),
        KeyResponse::flush_and_bypass("간".into())
    );

    // Identical preedit repeat (`ㄱ + ㄱ`) MUST commit `ㄱ` + preedit `ㄱ` (never `ㄲ`).
    let first = press_hw(&mut client, KEY_R, b'p' as u32, Modifiers::empty());
    assert_eq!(first.commit, None);
    assert_eq!(first.preedit.as_deref(), Some("ㄱ"));

    let second = press_hw(&mut client, KEY_R, b'p' as u32, Modifiers::empty());
    assert_eq!(second.commit.as_deref(), Some("ㄱ"));
    assert_eq!(second.preedit.as_deref(), Some("ㄱ"));

    running.shutdown().await;
}
