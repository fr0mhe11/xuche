//! Async daemon subscriber keeping the tray mode synced with `xuche-daemon`.
//!
//! Runs on the single-threaded Tokio event loop with zero extra OS threads and
//! zero idle polling wakeups. Connects to `events.sock` *before* querying
//! `Status` over `input.sock` so no mode toggle occurring between initial
//! snapshot and event subscription can be missed, and reconnects with capped
//! exponential backoff across daemon restarts.

use std::path::{Path, PathBuf};
use std::time::Duration;

use protocol::paths::{events_socket_path, input_socket_path};
use protocol::{decode_ndjson, encode_ndjson, InputMode, InputRequest, InputResponse, OutputEvent};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::watch;
use tokio::task::JoinHandle;

const STATUS_TIMEOUT: Duration = Duration::from_millis(500);
const INITIAL_BACKOFF: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(2);

pub fn spawn_daemon_subscriber(
    socket_dir: PathBuf,
    mode_tx: watch::Sender<InputMode>,
    shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(run_subscriber_loop(socket_dir, mode_tx, shutdown_rx))
}

async fn query_initial_mode(socket_dir: &Path) -> Option<InputMode> {
    let path = input_socket_path(socket_dir);
    let fut = async move {
        let mut stream = UnixStream::connect(&path).await.ok()?;
        let frame = encode_ndjson(&InputRequest::Status).ok()?;
        stream.write_all(frame.as_bytes()).await.ok()?;
        stream.flush().await.ok()?;

        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        let n = reader.read_line(&mut line).await.ok()?;
        if n == 0 {
            return None;
        }
        match decode_ndjson::<InputResponse>(&line).ok()? {
            InputResponse::Status(status) => Some(status.mode),
            _ => None,
        }
    };

    tokio::time::timeout(STATUS_TIMEOUT, fut)
        .await
        .ok()
        .flatten()
}

fn update_mode(mode_tx: &watch::Sender<InputMode>, mode: InputMode) {
    mode_tx.send_if_modified(|current| {
        if *current != mode {
            *current = mode;
            true
        } else {
            false
        }
    });
}

async fn sleep_or_shutdown(duration: Duration, shutdown_rx: &mut watch::Receiver<bool>) -> bool {
    if *shutdown_rx.borrow() {
        return true;
    }
    tokio::select! {
        changed = shutdown_rx.changed() => changed.is_err() || *shutdown_rx.borrow(),
        _ = tokio::time::sleep(duration) => false,
    }
}

async fn run_subscriber_loop(
    socket_dir: PathBuf,
    mode_tx: watch::Sender<InputMode>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut backoff = INITIAL_BACKOFF;
    let events_path = events_socket_path(&socket_dir);

    while !*shutdown_rx.borrow() {
        // Connect to `events.sock` FIRST so any toggle happening during
        // `query_initial_mode` is buffered on the event stream and never missed.
        let stream = match UnixStream::connect(&events_path).await {
            Ok(s) => s,
            Err(_) => {
                if sleep_or_shutdown(backoff, &mut shutdown_rx).await {
                    break;
                }
                backoff = (backoff * 2).min(MAX_BACKOFF);
                continue;
            }
        };

        backoff = INITIAL_BACKOFF;

        if let Some(mode) = query_initial_mode(&socket_dir).await {
            update_mode(&mode_tx, mode);
        }

        let mut reader = BufReader::new(stream);
        let mut line = String::new();

        while !*shutdown_rx.borrow() {
            line.clear();
            let read_res = tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        return;
                    }
                    continue;
                }
                res = reader.read_line(&mut line) => res,
            };

            match read_res {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if let Ok(OutputEvent::ModeChanged { mode }) =
                        decode_ndjson::<OutputEvent>(&line)
                    {
                        update_mode(&mode_tx, mode);
                    }
                }
            }
        }

        if sleep_or_shutdown(backoff, &mut shutdown_rx).await {
            break;
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    use client_sdk::InputClient;
    use config::{Config, ModeScope};
    use protocol::{keysym, Modifiers, ProtocolKind};

    use super::*;

    fn temp_socket_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "xuche-tray-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    async fn wait_for_mode(mode_rx: &mut watch::Receiver<InputMode>, expected: InputMode) {
        tokio::time::timeout(Duration::from_secs(3), async {
            while *mode_rx.borrow() != expected {
                mode_rx.changed().await.expect("watch open");
            }
        })
        .await
        .expect("timed out waiting for expected mode");
    }

    #[tokio::test]
    async fn subscriber_syncs_initial_mode_tracks_toggles_and_reconnects() {
        let dir = temp_socket_dir("sync");

        // Start daemon and toggle it to Hangul BEFORE the tray subscriber connects.
        let running = daemon::start_server(&dir, Config::default()).expect("start daemon 1");
        let dir_for_client = dir.clone();
        let mut client = tokio::task::spawn_blocking(move || {
            let mut client = InputClient::with_socket_dir(&dir_for_client, ProtocolKind::Test);
            client.connect().expect("client 1");
            let resp = client.key_event(0, keysym::HANGUL, Modifiers::empty(), true);
            assert!(resp.handled);
            client
        })
        .await
        .expect("spawn_blocking client 1");

        let (mode_tx, mut mode_rx) = watch::channel(InputMode::Latin);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let sub_task = spawn_daemon_subscriber(dir.clone(), mode_tx, shutdown_rx);

        // Initial `query_initial_mode` snapshot should bring the subscriber to Hangul.
        wait_for_mode(&mut mode_rx, InputMode::Hangul).await;

        // Live toggle back to Latin arrives via `events.sock`.
        let client = tokio::task::spawn_blocking(move || {
            let _ = client.key_event(0, keysym::HANGUL, Modifiers::empty(), false);
            let _ = client.key_event(0, keysym::HANGUL, Modifiers::empty(), true);
            client
        })
        .await
        .expect("spawn_blocking toggle");
        wait_for_mode(&mut mode_rx, InputMode::Latin).await;

        // Restart daemon; subscriber must reconnect automatically and receive new toggles.
        drop(client);
        running.shutdown().await;

        let running2 = daemon::start_server(&dir, Config::default()).expect("start daemon 2");
        tokio::time::sleep(Duration::from_millis(350)).await;
        let dir_for_client2 = dir.clone();
        let client2 = tokio::task::spawn_blocking(move || {
            let mut client2 = InputClient::with_socket_dir(&dir_for_client2, ProtocolKind::Test);
            client2.connect().expect("client 2");
            let _ = client2.key_event(0, keysym::HANGUL, Modifiers::empty(), true);
            client2
        })
        .await
        .expect("spawn_blocking client 2");

        wait_for_mode(&mut mode_rx, InputMode::Hangul).await;

        drop(client2);
        let _ = shutdown_tx.send(true);
        tokio::time::timeout(Duration::from_millis(200), sub_task)
            .await
            .expect("instant shutdown")
            .expect("sub task join");
        running2.shutdown().await;
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn subscriber_started_before_daemon_connects_and_tracks_per_context_windows() {
        let dir = temp_socket_dir("before-daemon");

        let (mode_tx, mut mode_rx) = watch::channel(InputMode::Latin);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        // Spawn subscriber BEFORE daemon exists.
        let sub_task = spawn_daemon_subscriber(dir.clone(), mode_tx, shutdown_rx);
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Start daemon in PerContext mode with initial_mode = Hangul.
        let running = daemon::start_server(
            &dir,
            Config {
                mode_scope: ModeScope::PerContext,
                initial_mode: InputMode::Hangul,
                ..Config::default()
            },
        )
        .expect("start daemon");

        wait_for_mode(&mut mode_rx, InputMode::Hangul).await;

        // Two PerContext windows: win1 stays Hangul, win2 switches to Latin.
        let dir_for_clients = dir.clone();
        let (mut win1, mut win2) = tokio::task::spawn_blocking(move || {
            let mut w1 = InputClient::with_socket_dir(&dir_for_clients, ProtocolKind::Test);
            let mut w2 = InputClient::with_socket_dir(&dir_for_clients, ProtocolKind::Test);
            w1.connect().expect("w1");
            w2.connect().expect("w2");
            assert!(w1.focus_in());
            assert!(w2.focus_in());
            let _ = w2.key_event(0, keysym::HANGUL, Modifiers::empty(), true);
            (w1, w2)
        })
        .await
        .expect("setup windows");

        wait_for_mode(&mut mode_rx, InputMode::Latin).await;

        // Typing in win1 even without FocusIn reconciles tray back to Hangul,
        // and rapid toggles settle on exact final mode.
        let (win1, win2) = tokio::task::spawn_blocking(move || {
            let _ = win1.key_event(0, b'r' as u32, Modifiers::empty(), true);
            let _ = win2.focus_in();
            let _ = win1.focus_in();
            (win1, win2)
        })
        .await
        .expect("switch windows");
        wait_for_mode(&mut mode_rx, InputMode::Hangul).await;

        drop(win1);
        drop(win2);
        let _ = shutdown_tx.send(true);
        tokio::time::timeout(Duration::from_millis(200), sub_task)
            .await
            .expect("instant shutdown")
            .expect("sub task join");
        running.shutdown().await;
        let _ = fs::remove_dir_all(&dir);
    }
}
