//! Background `client-sdk` subscriber thread keeping the tray mode synced with `xuche-daemon`.
//!
//! Connects to `events.sock` *before* querying `Status` over `input.sock` so no
//! mode toggle occurring between initial snapshot and event subscription can be
//! missed, and reconnects with capped backoff across daemon restarts.

use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use client_sdk::{query_status, ClientError, OutputSubscriber};
use protocol::{InputMode, OutputEvent};
use tokio::sync::watch;

const READ_TIMEOUT: Duration = Duration::from_millis(500);
const INITIAL_BACKOFF: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(2);
const SLEEP_STEP: Duration = Duration::from_millis(50);

pub struct DaemonSubscriber {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl DaemonSubscriber {
    pub fn spawn(socket_dir: PathBuf, mode_tx: watch::Sender<InputMode>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);

        let handle = thread::Builder::new()
            .name("xuche-tray-sub".to_string())
            .spawn(move || run_subscriber_loop(socket_dir, mode_tx, stop_flag))
            .ok();

        Self { stop, handle }
    }

    pub fn stop_and_join(mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for DaemonSubscriber {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn sleep_interruptible(duration: Duration, stop: &AtomicBool) {
    let mut remaining = duration;
    while !remaining.is_zero() && !stop.load(Ordering::Acquire) {
        let chunk = remaining.min(SLEEP_STEP);
        thread::sleep(chunk);
        remaining = remaining.saturating_sub(chunk);
    }
}

fn run_subscriber_loop(
    socket_dir: PathBuf,
    mode_tx: watch::Sender<InputMode>,
    stop: Arc<AtomicBool>,
) {
    let mut backoff = INITIAL_BACKOFF;

    while !stop.load(Ordering::Acquire) {
        // Connect to `events.sock` FIRST so any toggle happening during
        // `query_status` is buffered on the event stream and never missed.
        let mut subscriber = match OutputSubscriber::connect_in_dir(&socket_dir) {
            Ok(sub) => sub,
            Err(_) => {
                sleep_interruptible(backoff, &stop);
                backoff = (backoff * 2).min(MAX_BACKOFF);
                continue;
            }
        };

        backoff = INITIAL_BACKOFF;
        let _ = subscriber.set_read_timeout(Some(READ_TIMEOUT));

        if let Ok(status) = query_status(&socket_dir) {
            mode_tx.send_if_modified(|current| {
                if *current != status.mode {
                    *current = status.mode;
                    true
                } else {
                    false
                }
            });
        }

        while !stop.load(Ordering::Acquire) {
            match subscriber.next_event() {
                Ok(Some(OutputEvent::ModeChanged { mode })) => {
                    mode_tx.send_if_modified(|current| {
                        if *current != mode {
                            *current = mode;
                            true
                        } else {
                            false
                        }
                    });
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(ClientError::Io(ref err))
                    if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    continue;
                }
                Err(_) => break,
            }
        }

        if !stop.load(Ordering::Acquire) {
            sleep_interruptible(backoff, &stop);
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    use client_sdk::InputClient;
    use config::Config;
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
        let subscriber = DaemonSubscriber::spawn(dir.clone(), mode_tx);

        // Initial `query_status` snapshot should bring the subscriber to Hangul.
        tokio::time::timeout(Duration::from_secs(2), async {
            while *mode_rx.borrow() != InputMode::Hangul {
                mode_rx.changed().await.expect("watch open");
            }
        })
        .await
        .expect("initial Hangul mode sync");

        // Live toggle back to Latin arrives via `events.sock`.
        let client = tokio::task::spawn_blocking(move || {
            let _ = client.key_event(0, keysym::HANGUL, Modifiers::empty(), false);
            let _ = client.key_event(0, keysym::HANGUL, Modifiers::empty(), true);
            client
        })
        .await
        .expect("spawn_blocking toggle");
        tokio::time::timeout(Duration::from_secs(2), async {
            while *mode_rx.borrow() != InputMode::Latin {
                mode_rx.changed().await.expect("watch open");
            }
        })
        .await
        .expect("live toggle to Latin");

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

        tokio::time::timeout(Duration::from_secs(3), async {
            while *mode_rx.borrow() != InputMode::Hangul {
                mode_rx.changed().await.expect("watch open");
            }
        })
        .await
        .expect("toggle after daemon reconnect");

        drop(client2);
        tokio::task::spawn_blocking(move || subscriber.stop_and_join())
            .await
            .expect("join subscriber");
        running2.shutdown().await;
        let _ = fs::remove_dir_all(&dir);
    }
}
