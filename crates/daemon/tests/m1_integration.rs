//! Milestone 1 integration tests:
//! - Multi-context isolation, FocusOut flush, Global vs PerContext mode
//! - Non-blocking OutputEvent broadcast with stalled subscriber
//! - Fail-Open (daemon down & 50ms timeout) + lazy auto-reconnect
//! - Stale socket cleanup
//! - Round-trip latency (< 1ms average)

use std::fs;
use std::os::unix::net::{UnixListener as StdUnixListener, UnixStream as StdUnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use client_sdk::{InputClient, OutputSubscriber};
use config::{Config, ModeScope};
use daemon::{start_server, start_server_with_clock, Clock};
use protocol::paths::{events_socket_path, input_socket_path};
use protocol::{keysym, InputMode, KeyResponse, Modifiers, OutputEvent, ProtocolKind};

static TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug)]
struct ManualClock {
    base: Instant,
    offset_ms: AtomicU64,
}

impl ManualClock {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            base: Instant::now(),
            offset_ms: AtomicU64::new(0),
        })
    }

    fn advance_ms(&self, delta_ms: u64) {
        self.offset_ms.fetch_add(delta_ms, Ordering::Relaxed);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Instant {
        self.base + Duration::from_millis(self.offset_ms.load(Ordering::Relaxed))
    }
}

struct TempSocketDir {
    path: PathBuf,
}

impl TempSocketDir {
    fn new(name: &str) -> Self {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("xuche-m1-{name}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp socket dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempSocketDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn press_key(client: &mut InputClient, sym: u32, mods: Modifiers) -> KeyResponse {
    client.key_event(0, sym, mods, true)
}

fn type_hangul(client: &mut InputClient, keys: &str) -> (String, String) {
    let mut committed = String::new();
    let mut last_preedit = String::new();
    for ch in keys.chars() {
        let mods = if ch.is_ascii_uppercase() {
            Modifiers::SHIFT
        } else {
            Modifiers::empty()
        };
        let resp = press_key(client, ch as u32, mods);
        assert!(resp.handled, "expected Hangul key '{ch}' to be handled");
        if let Some(c) = resp.commit {
            committed.push_str(&c);
        }
        if let Some(p) = resp.preedit {
            last_preedit = p;
        }
    }
    (committed, last_preedit)
}

/// Synchronizes until `events.sock` accept loop has subscribed `sub` without arbitrary sleeps.
fn wait_subscriber_ready(client: &mut InputClient, sub: &mut OutputSubscriber) {
    sub.set_read_timeout(Some(Duration::from_millis(20)))
        .expect("set subscriber timeout");
    for attempt in 0..50 {
        assert!(client.set_cursor_rect(-1, attempt, 0, 0));
        while let Ok(Some(ev)) = sub.next_event() {
            if ev
                == (OutputEvent::CursorRectChanged {
                    x: -1,
                    y: attempt,
                    w: 0,
                    h: 0,
                })
            {
                sub.set_read_timeout(Some(Duration::from_millis(500)))
                    .expect("restore subscriber timeout");
                return;
            }
        }
    }
    panic!("output subscriber did not become ready in time");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_context_isolation_focus_out_and_global_mode() {
    let dir = TempSocketDir::new("multi-global");
    let cfg = Config {
        mode_scope: ModeScope::Global,
        ..Config::default()
    };
    let clock = ManualClock::new();
    let running =
        start_server_with_clock(dir.path(), cfg, None, clock.clone()).expect("start daemon");
    let socket_dir = dir.path().to_path_buf();

    tokio::task::spawn_blocking(move || {
        let mut c1 = InputClient::with_socket_dir(&socket_dir, ProtocolKind::Test);
        let mut c2 = InputClient::with_socket_dir(&socket_dir, ProtocolKind::Test);

        let id1 = c1.connect().expect("connect c1");
        let id2 = c2.connect().expect("connect c2");
        assert_ne!(id1, id2);

        // Client 1 focuses in, toggles to Hangul, and starts composing "한".
        assert!(c1.focus_in());
        let toggle = press_key(&mut c1, keysym::HANGUL, Modifiers::empty());
        assert_eq!(toggle, KeyResponse::handled());
        let (c1_commit, c1_preedit) = type_hangul(&mut c1, "gks");
        assert_eq!(c1_commit, "");
        assert_eq!(c1_preedit, "한");

        // Client 2 is in Global Hangul mode too, with its own completely isolated preedit buffer.
        assert!(c2.focus_in());
        let (c2_commit, c2_preedit) = type_hangul(&mut c2, "rk");
        assert_eq!(c2_commit, "");
        assert_eq!(c2_preedit, "가");

        // Client 1 FocusOut flushes "한" without disturbing Client 2's preedit.
        let flush1 = c1.focus_out();
        assert_eq!(flush1, KeyResponse::flush_and_bypass("한".into()));

        // Client 2 continues composing "간" and then flushes via FocusOut.
        let r = press_key(&mut c2, b's' as u32, Modifiers::empty());
        assert_eq!(r.preedit.as_deref(), Some("간"));
        assert_eq!(c2.focus_out(), KeyResponse::flush_and_bypass("간".into()));

        // Advance past cross-context duplicate guard before Client 2 intentionally toggles.
        clock.advance_ms(50);

        // Client 2 toggles Global mode back to Latin -> Client 1 also becomes Latin.
        assert_eq!(
            press_key(&mut c2, keysym::HANGUL, Modifiers::empty()),
            KeyResponse::handled()
        );
        assert_eq!(
            press_key(&mut c1, b'r' as u32, Modifiers::empty()),
            KeyResponse::bypass()
        );
    })
    .await
    .expect("blocking task");

    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_context_per_context_mode_isolation() {
    let dir = TempSocketDir::new("multi-perctx");
    let cfg = Config {
        mode_scope: ModeScope::PerContext,
        ..Config::default()
    };
    let running = start_server(dir.path(), cfg).expect("start daemon");
    let socket_dir = dir.path().to_path_buf();

    tokio::task::spawn_blocking(move || {
        let mut c1 = InputClient::with_socket_dir(&socket_dir, ProtocolKind::Test);
        let mut c2 = InputClient::with_socket_dir(&socket_dir, ProtocolKind::Test);
        c1.connect().expect("c1");
        c2.connect().expect("c2");

        // Toggle ONLY Client 1 to Hangul.
        assert_eq!(
            press_key(&mut c1, keysym::HANGUL, Modifiers::empty()),
            KeyResponse::handled()
        );
        let (_, p1) = type_hangul(&mut c1, "rk");
        assert_eq!(p1, "가");

        // Client 2 stays in Latin independently and bypasses keystrokes.
        assert_eq!(
            press_key(&mut c2, b'r' as u32, Modifiers::empty()),
            KeyResponse::bypass()
        );

        // Client 1 is still composing Hangul.
        let r = press_key(&mut c1, b's' as u32, Modifiers::empty());
        assert_eq!(r.preedit.as_deref(), Some("간"));
        assert_eq!(c1.reset(), KeyResponse::flush_and_bypass("간".into()));
    })
    .await
    .expect("blocking task");

    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn event_broadcast_and_stalled_subscriber_does_not_block() {
    let dir = TempSocketDir::new("events-stalled");
    let running = start_server(dir.path(), Config::default()).expect("start daemon");
    let socket_dir = dir.path().to_path_buf();

    tokio::task::spawn_blocking(move || {
        // Connect a stalled subscriber that NEVER reads from events.sock.
        let _stalled =
            StdUnixStream::connect(events_socket_path(&socket_dir)).expect("connect stalled");

        let mut sub = OutputSubscriber::connect_in_dir(&socket_dir).expect("connect subscriber");
        let mut client = InputClient::with_socket_dir(&socket_dir, ProtocolKind::Test);
        client.connect().expect("connect client");
        wait_subscriber_ready(&mut client, &mut sub);

        assert!(client.focus_in());
        assert_eq!(
            press_key(&mut client, keysym::HANGUL, Modifiers::empty()),
            KeyResponse::handled()
        );
        let (committed, preedit) = type_hangul(&mut client, "gks");
        assert_eq!(committed, "");
        assert_eq!(preedit, "한");
        assert_eq!(
            client.focus_out(),
            KeyResponse::flush_and_bypass("한".into())
        );

        // Collect events from the healthy subscriber.
        let mut received = Vec::new();
        while received.len() < 8 {
            match sub.next_event().expect("read event") {
                Some(ev) => received.push(ev),
                None => break,
            }
        }

        assert!(received.contains(&OutputEvent::FocusChanged { active: true }));
        assert!(received.contains(&OutputEvent::ModeChanged {
            mode: InputMode::Hangul,
        }));
        assert!(received.contains(&OutputEvent::PreeditChanged { text: "ㅎ".into() }));
        assert!(received.contains(&OutputEvent::PreeditChanged { text: "하".into() }));
        assert!(received.contains(&OutputEvent::PreeditChanged { text: "한".into() }));
        assert!(received.contains(&OutputEvent::PreeditChanged {
            text: String::new(),
        }));
        assert!(received.contains(&OutputEvent::FocusChanged { active: false }));

        // Pump 1,500 rapid key events while `_stalled` never reads a single byte:
        // typing must stay completely non-blocking.
        let start = Instant::now();
        for _ in 0..750 {
            let r1 = press_key(&mut client, b'r' as u32, Modifiers::empty());
            assert!(r1.handled);
            let r2 = press_key(&mut client, b'k' as u32, Modifiers::empty());
            assert!(r2.handled);
        }
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "typing stalled because of slow subscriber: {elapsed:?}"
        );
    })
    .await
    .expect("blocking task");

    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fail_open_and_lazy_auto_reconnect() {
    let dir = TempSocketDir::new("failopen-reconnect");
    let socket_dir = dir.path().to_path_buf();

    // 1. Daemon not running yet -> Fail-Open immediately with bypass().
    let mut client = tokio::task::spawn_blocking({
        let socket_dir = socket_dir.clone();
        move || {
            let mut client = InputClient::with_socket_dir(&socket_dir, ProtocolKind::Test);
            let resp = press_key(&mut client, b'r' as u32, Modifiers::empty());
            assert_eq!(resp, KeyResponse::bypass());
            assert!(!client.is_connected());
            client
        }
    })
    .await
    .expect("step 1");

    // 2. Start daemon #1 -> client lazily connects and composes Hangul.
    let daemon1 = start_server(&socket_dir, Config::default()).expect("start daemon 1");
    client = tokio::task::spawn_blocking(move || {
        assert!(client.focus_in());
        assert_eq!(
            press_key(&mut client, keysym::HANGUL, Modifiers::empty()),
            KeyResponse::handled()
        );
        let (_, preedit) = type_hangul(&mut client, "rk");
        assert_eq!(preedit, "가");
        assert!(client.is_connected());
        client
    })
    .await
    .expect("step 2");

    // 3. Stop daemon #1 -> client immediately Fails Open (handled: false) without panicking.
    daemon1.shutdown().await;
    client = tokio::task::spawn_blocking(move || {
        let start = Instant::now();
        let resp = press_key(&mut client, b's' as u32, Modifiers::empty());
        assert_eq!(resp, KeyResponse::bypass());
        assert!(!client.is_connected());
        assert!(
            start.elapsed() < Duration::from_millis(50),
            "fail-open took too long: {:?}",
            start.elapsed()
        );
        client
    })
    .await
    .expect("step 3");

    // 4. Restart daemon #2 at the exact same socket dir -> client auto-reconnects & composes.
    let daemon2 = start_server(&socket_dir, Config::default()).expect("start daemon 2");
    tokio::task::spawn_blocking(move || {
        assert_eq!(
            press_key(&mut client, keysym::HANGUL, Modifiers::empty()),
            KeyResponse::handled()
        );
        assert!(client.is_connected());
        let (mut committed, _) = type_hangul(&mut client, "gksrmf");
        if let Some(c) = client.reset().commit {
            committed.push_str(&c);
        }
        assert_eq!(committed, "한글");
    })
    .await
    .expect("step 4");

    daemon2.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fail_open_on_unresponsive_daemon_timeout() {
    let dir = TempSocketDir::new("timeout");
    let socket_dir = dir.path().to_path_buf();
    let input_path = input_socket_path(&socket_dir);

    // Bind a dummy listener that accepts connections and never sends any response.
    let listener = StdUnixListener::bind(&input_path).expect("bind dummy listener");
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let accept_thread = std::thread::spawn(move || {
        let _conn = listener.accept().ok();
        let _ = done_rx.recv();
    });

    tokio::task::spawn_blocking(move || {
        let mut client = InputClient::with_socket_dir(&socket_dir, ProtocolKind::Test);
        let start = Instant::now();
        let resp = press_key(&mut client, b'r' as u32, Modifiers::empty());
        let elapsed = start.elapsed();
        assert_eq!(resp, KeyResponse::bypass());
        assert!(!client.is_connected());
        assert!(
            elapsed < Duration::from_millis(150),
            "50ms Fail-Open timeout exceeded: {elapsed:?}"
        );
    })
    .await
    .expect("timeout test");

    let _ = done_tx.send(());
    let _ = accept_thread.join();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_socket_cleanup_on_startup() {
    let dir = TempSocketDir::new("stale");
    let input_path = input_socket_path(dir.path());
    let events_path = events_socket_path(dir.path());

    // Leave orphaned socket files behind without an active listener.
    {
        let _l1 = StdUnixListener::bind(&input_path).expect("bind stale input");
        let _l2 = StdUnixListener::bind(&events_path).expect("bind stale events");
    }
    assert!(input_path.exists());
    assert!(events_path.exists());

    let running = start_server(dir.path(), Config::default()).expect("cleanup stale and start");
    let socket_dir = dir.path().to_path_buf();
    tokio::task::spawn_blocking(move || {
        let mut client = InputClient::with_socket_dir(&socket_dir, ProtocolKind::Test);
        assert!(client.connect().is_ok());
    })
    .await
    .expect("connect after stale cleanup");

    running.shutdown().await;
    assert!(!input_path.exists());
    assert!(!events_path.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn key_event_roundtrip_latency_under_1ms() {
    let dir = TempSocketDir::new("latency");
    let running = start_server(dir.path(), Config::default()).expect("start daemon");
    let socket_dir = dir.path().to_path_buf();

    tokio::task::spawn_blocking(move || {
        let mut client = InputClient::with_socket_dir(&socket_dir, ProtocolKind::Test);
        client.connect().expect("connect");
        assert_eq!(
            press_key(&mut client, keysym::HANGUL, Modifiers::empty()),
            KeyResponse::handled()
        );

        // Warm-up
        for _ in 0..20 {
            let _ = press_key(&mut client, b'r' as u32, Modifiers::empty());
            let _ = press_key(&mut client, b'k' as u32, Modifiers::empty());
        }

        const ITERATIONS: u32 = 500;
        let start = Instant::now();
        for i in 0..ITERATIONS {
            let sym = if i % 2 == 0 { b'r' } else { b'k' } as u32;
            let resp = press_key(&mut client, sym, Modifiers::empty());
            assert!(resp.handled);
        }
        let total = start.elapsed();
        let avg = total / ITERATIONS;
        assert!(
            avg < Duration::from_millis(1),
            "average round-trip latency too high: {avg:?} (total {total:?} for {ITERATIONS} events)"
        );
    })
    .await
    .expect("latency test");

    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_restart_transparent_reconnect_clears_preedit() {
    let dir = TempSocketDir::new("h3-restart");
    let socket_dir = dir.path().to_path_buf();

    let daemon1 = start_server(&socket_dir, Config::default()).expect("start daemon 1");
    let client = tokio::task::spawn_blocking({
        let socket_dir = socket_dir.clone();
        move || {
            let mut client = InputClient::with_socket_dir(&socket_dir, ProtocolKind::Test);
            assert!(client.focus_in());
            assert_eq!(
                press_key(&mut client, keysym::HANGUL, Modifiers::empty()),
                KeyResponse::handled()
            );
            let (_, preedit) = type_hangul(&mut client, "gks");
            assert_eq!(preedit, "한");
            assert!(client.is_connected());
            client
        }
    })
    .await
    .expect("compose on daemon 1");

    // Restart daemon between keystrokes while client still holds the old socket.
    daemon1.shutdown().await;
    let daemon2 = start_server(&socket_dir, Config::default()).expect("start daemon 2");

    tokio::task::spawn_blocking(move || {
        let mut client = client;
        let resp = press_key(&mut client, b'a' as u32, Modifiers::empty());
        assert!(client.is_connected());
        assert_eq!(
            resp,
            KeyResponse {
                handled: false,
                commit: None,
                preedit: Some(String::new()),
            }
        );
    })
    .await
    .expect("reconnect on daemon 2");

    daemon2.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn global_mode_sync_broadcasts_preedit_clear_and_preserves_commit() {
    let dir = TempSocketDir::new("m1-global-sync");
    let cfg = Config {
        mode_scope: ModeScope::Global,
        ..Config::default()
    };
    let clock = ManualClock::new();
    let running =
        start_server_with_clock(dir.path(), cfg, None, clock.clone()).expect("start daemon");
    let socket_dir = dir.path().to_path_buf();

    tokio::task::spawn_blocking(move || {
        let mut sub = OutputSubscriber::connect_in_dir(&socket_dir).expect("connect subscriber");
        let mut c1 = InputClient::with_socket_dir(&socket_dir, ProtocolKind::Test);
        let mut c2 = InputClient::with_socket_dir(&socket_dir, ProtocolKind::Test);
        c1.connect().expect("connect c1");
        c2.connect().expect("connect c2");
        wait_subscriber_ready(&mut c1, &mut sub);

        assert!(c1.focus_in());
        assert_eq!(
            press_key(&mut c1, keysym::HANGUL, Modifiers::empty()),
            KeyResponse::handled()
        );
        let (_, p1) = type_hangul(&mut c1, "gks");
        assert_eq!(p1, "한");

        // Advance past cross-context duplicate guard before c2 intentionally toggles.
        clock.advance_ms(50);

        // c2 toggles Global mode back to Latin without c1 losing focus first.
        assert_eq!(
            press_key(&mut c2, keysym::HANGUL, Modifiers::empty()),
            KeyResponse::handled()
        );

        // Next key on c1 must commit "한", clear preedit, and broadcast PreeditChanged("").
        let resp = press_key(&mut c1, b'a' as u32, Modifiers::empty());
        assert_eq!(
            resp,
            KeyResponse {
                handled: false,
                commit: Some("한".into()),
                preedit: Some(String::new()),
            }
        );

        // Drain events until PreeditChanged("") appears after PreeditChanged("한").
        let mut saw_han = false;
        let mut saw_clear = false;
        for _ in 0..16 {
            match sub.next_event().expect("read event") {
                Some(OutputEvent::PreeditChanged { text }) if text == "한" => saw_han = true,
                Some(OutputEvent::PreeditChanged { text }) if saw_han && text.is_empty() => {
                    saw_clear = true;
                    break;
                }
                Some(_) => {}
                None => break,
            }
        }
        assert!(saw_han, "expected PreeditChanged(\"한\")");
        assert!(
            saw_clear,
            "expected PreeditChanged(\"\") after global mode sync"
        );
    })
    .await
    .expect("global sync test");

    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cross_context_duplicate_toggle_suppressed_e2e_global() {
    let dir = TempSocketDir::new("m1-dup-global");
    let cfg = Config {
        mode_scope: ModeScope::Global,
        initial_mode: InputMode::Latin,
        toggle_modifier_on_release: false,
        ..Config::default()
    };
    let clock = ManualClock::new();
    let running =
        start_server_with_clock(dir.path(), cfg, None, clock.clone()).expect("start daemon");
    let socket_dir = dir.path().to_path_buf();

    tokio::task::spawn_blocking(move || {
        let mut sub = OutputSubscriber::connect_in_dir(&socket_dir).expect("connect subscriber");
        let mut wl = InputClient::with_socket_dir(&socket_dir, ProtocolKind::Wayland);
        let mut ibus = InputClient::with_socket_dir(&socket_dir, ProtocolKind::Ibus);
        wl.connect().expect("connect wl");
        ibus.connect().expect("connect ibus");
        wait_subscriber_ready(&mut wl, &mut sub);

        // Wayland context sends Alt_R Press (evdev keycode 100) -> Latin -> Hangul.
        assert_eq!(
            wl.key_event(100, keysym::ALT_R, Modifiers::ALT, true),
            KeyResponse::handled()
        );

        // +5ms: IBus context forwards duplicate Alt_R Press with X11 keycode 108 -> suppressed!
        clock.advance_ms(5);
        assert_eq!(
            ibus.key_event(108, keysym::ALT_R, Modifiers::ALT, true),
            KeyResponse::handled()
        );

        // Typing 'r' on ibus context must compose "ㄱ" (still Hangul, NOT bounced back to Latin).
        let r_resp = ibus.key_event(19, b'r' as u32, Modifiers::empty(), true);
        assert_eq!(r_resp.preedit.as_deref(), Some("ㄱ"));

        // Verify events.sock saw exactly one ModeChanged(Hangul) and no Latin bounce before "ㄱ".
        let mut mode_events = Vec::new();
        for _ in 0..8 {
            match sub.next_event().expect("read event") {
                Some(OutputEvent::ModeChanged { mode }) => mode_events.push(mode),
                Some(OutputEvent::PreeditChanged { text }) if text == "ㄱ" => break,
                Some(_) => {}
                None => break,
            }
        }
        assert_eq!(mode_events, vec![InputMode::Hangul]);

        // After physical Release + >30ms, ibus context can intentionally toggle back to Latin.
        assert_eq!(
            ibus.key_event(108, keysym::ALT_R, Modifiers::empty(), false),
            KeyResponse::bypass()
        );
        clock.advance_ms(31);
        assert_eq!(
            ibus.key_event(108, keysym::ALT_R, Modifiers::ALT, true),
            KeyResponse::flush_and_handle("ㄱ".into())
        );
        assert_eq!(
            wl.key_event(19, b'r' as u32, Modifiers::empty(), true),
            KeyResponse::bypass()
        );
    })
    .await
    .expect("e2e global dup test");

    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cross_context_duplicate_release_toggle_suppressed_e2e_per_context() {
    let dir = TempSocketDir::new("m1-dup-perctx");
    let cfg = Config {
        mode_scope: ModeScope::PerContext,
        initial_mode: InputMode::Latin,
        toggle_modifier_on_release: true,
        ..Config::default()
    };
    let clock = ManualClock::new();
    let running =
        start_server_with_clock(dir.path(), cfg, None, clock.clone()).expect("start daemon");
    let socket_dir = dir.path().to_path_buf();

    tokio::task::spawn_blocking(move || {
        let mut sub = OutputSubscriber::connect_in_dir(&socket_dir).expect("connect subscriber");
        let mut wl = InputClient::with_socket_dir(&socket_dir, ProtocolKind::Wayland);
        let mut xim = InputClient::with_socket_dir(&socket_dir, ProtocolKind::Xim);
        wl.connect().expect("connect wl");
        xim.connect().expect("connect xim");
        wait_subscriber_ready(&mut wl, &mut sub);

        // Put xim in Hangul while wl stays Latin (out-of-phase PerContext).
        assert_eq!(
            xim.key_event(100, keysym::ALT_R, Modifiers::ALT, true),
            KeyResponse::bypass()
        );
        assert_eq!(
            xim.key_event(100, keysym::ALT_R, Modifiers::empty(), false),
            KeyResponse::bypass()
        );
        // Drain ModeChanged(Hangul) from xim setup.
        assert_eq!(
            sub.next_event().expect("read xim toggle"),
            Some(OutputEvent::ModeChanged {
                mode: InputMode::Hangul
            })
        );
        clock.advance_ms(100);

        // Forwarded Alt_R Press hits wl (Latin) then xim (Hangul) 1ms later.
        assert_eq!(
            wl.key_event(100, keysym::ALT_R, Modifiers::ALT, true),
            KeyResponse::bypass()
        );
        clock.advance_ms(1);
        assert_eq!(
            xim.key_event(100, keysym::ALT_R, Modifiers::ALT, true),
            KeyResponse::bypass()
        );

        // Forwarded Alt_R Release: wl toggles Latin -> Hangul, then xim arrives +2ms later.
        clock.advance_ms(80);
        assert_eq!(
            wl.key_event(100, keysym::ALT_R, Modifiers::empty(), false),
            KeyResponse::bypass()
        );
        clock.advance_ms(2);
        assert_eq!(
            xim.key_event(100, keysym::ALT_R, Modifiers::empty(), false),
            KeyResponse::bypass()
        );

        // Emit a sentinel PreeditChanged("ㄱ") from wl (now Hangul) and confirm no Latin bounce
        // occurred after wl's Release toggle.
        let r_wl = wl.key_event(19, b'r' as u32, Modifiers::empty(), true);
        assert_eq!(r_wl.preedit.as_deref(), Some("ㄱ"));

        let mut events = Vec::new();
        for _ in 0..12 {
            match sub.next_event().expect("read event") {
                Some(OutputEvent::PreeditChanged { text }) if text == "ㄱ" => break,
                Some(ev) => events.push(ev),
                None => break,
            }
        }
        // Expect final ModeChanged before PreeditChanged("ㄱ") to be Hangul (no trailing Latin flip).
        let last_mode = events.iter().rev().find_map(|ev| match ev {
            OutputEvent::ModeChanged { mode } => Some(*mode),
            _ => None,
        });
        assert_eq!(last_mode, Some(InputMode::Hangul));

        // Verify xim was NOT flipped to Latin: typing 'r' on xim still composes "ㄱ".
        let r_xim = xim.key_event(19, b'r' as u32, Modifiers::empty(), true);
        assert_eq!(r_xim.preedit.as_deref(), Some("ㄱ"));
    })
    .await
    .expect("e2e per-context dup test");

    running.shutdown().await;
}
