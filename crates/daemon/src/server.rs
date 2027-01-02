//! Async two-socket IPC server (`input.sock` + `events.sock`).

use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use config::Config;
use protocol::paths::{events_socket_path, input_socket_path, pid_file_path};
use protocol::{
    decode_ndjson, encode_ndjson, ContextId, DaemonStatus, InputRequest, InputResponse, OutputEvent,
};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, watch};
use tokio::task::{JoinHandle, JoinSet};

use crate::context::{Clock, ContextManager, SystemClock};

const EVENT_BROADCAST_CAPACITY: usize = 256;
const SUBSCRIBER_WRITE_TIMEOUT: Duration = Duration::from_millis(200);

#[derive(Debug, Error)]
pub enum DaemonError {
    #[error("daemon I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("another daemon is already listening on {0}")]
    AlreadyRunning(PathBuf),
}

/// Handle to a running daemon server with deterministic graceful shutdown.
pub struct RunningDaemon {
    socket_dir: PathBuf,
    input_path: PathBuf,
    events_path: PathBuf,
    pid_path: PathBuf,
    config_path: Option<PathBuf>,
    manager: Arc<Mutex<ContextManager>>,
    event_tx: broadcast::Sender<OutputEvent>,
    shutdown_tx: watch::Sender<bool>,
    accept_task: JoinHandle<()>,
}

impl RunningDaemon {
    pub fn socket_dir(&self) -> &Path {
        &self.socket_dir
    }

    pub fn input_socket_path(&self) -> &Path {
        &self.input_path
    }

    pub fn events_socket_path(&self) -> &Path {
        &self.events_path
    }

    pub fn pid_file_path(&self) -> &Path {
        &self.pid_path
    }

    /// Hot-reloads configuration from `config_path` (used by `SIGHUP` and tests).
    pub fn reload_config(&self) -> Result<DaemonStatus, String> {
        reload_manager_config(&self.manager, &self.event_tx, self.config_path.as_deref())
    }

    /// Waits until shutdown is requested (for example via IPC `InputRequest::Shutdown`).
    pub async fn wait_shutdown(&self) {
        let mut rx = self.shutdown_tx.subscribe();
        while !*rx.borrow() {
            if rx.changed().await.is_err() {
                break;
            }
        }
    }

    /// Signals all listeners and connection tasks to stop, waits for cleanup,
    /// and removes the socket and PID files.
    pub async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        let _ = self.accept_task.await;
        remove_if_exists(&self.input_path);
        remove_if_exists(&self.events_path);
        remove_if_exists(&self.pid_path);
    }
}

/// Binds `input.sock` and `events.sock` in `socket_dir` and spawns the server loops.
///
/// Sockets are bound before this function returns, so callers and tests can
/// connect immediately without timing delays.
pub fn start_server(
    socket_dir: impl Into<PathBuf>,
    config: Config,
) -> Result<RunningDaemon, DaemonError> {
    start_server_with_config_path(socket_dir, config, None)
}

/// Same as [`start_server`], recording `config_path` so `ReloadConfig` / `SIGHUP`
/// can hot-reload the TOML file at runtime.
pub fn start_server_with_config_path(
    socket_dir: impl Into<PathBuf>,
    config: Config,
    config_path: Option<PathBuf>,
) -> Result<RunningDaemon, DaemonError> {
    start_server_with_clock(socket_dir, config, config_path, Arc::new(SystemClock))
}

/// Same as [`start_server_with_config_path`], injecting a custom monotonic [`Clock`]
/// for deterministic tests without `std::thread::sleep`.
pub fn start_server_with_clock(
    socket_dir: impl Into<PathBuf>,
    config: Config,
    config_path: Option<PathBuf>,
    clock: Arc<dyn Clock>,
) -> Result<RunningDaemon, DaemonError> {
    let socket_dir = socket_dir.into();
    ensure_socket_dir(&socket_dir)?;

    let input_path = input_socket_path(&socket_dir);
    let events_path = events_socket_path(&socket_dir);
    let pid_path = pid_file_path(&socket_dir);

    cleanup_stale_socket(&input_path)?;
    cleanup_stale_socket(&events_path)?;

    let input_listener = UnixListener::bind(&input_path)?;
    let events_listener = match UnixListener::bind(&events_path) {
        Ok(listener) => listener,
        Err(err) => {
            remove_if_exists(&input_path);
            return Err(DaemonError::Io(err));
        }
    };
    let _ = fs::write(&pid_path, format!("{}\n", std::process::id()));

    let manager = Arc::new(Mutex::new(ContextManager::with_clock(config, clock)));
    let (event_tx, _) = broadcast::channel::<OutputEvent>(EVENT_BROADCAST_CAPACITY);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let accept_task = tokio::spawn(accept_loop(
        input_listener,
        events_listener,
        Arc::clone(&manager),
        event_tx.clone(),
        config_path.clone(),
        shutdown_tx.clone(),
        shutdown_rx,
    ));

    Ok(RunningDaemon {
        socket_dir,
        input_path,
        events_path,
        pid_path,
        config_path,
        manager,
        event_tx,
        shutdown_tx,
        accept_task,
    })
}

fn config_path_string(config_path: Option<&Path>) -> Option<String> {
    config_path.map(|p| p.display().to_string())
}

fn reload_manager_config(
    manager: &Arc<Mutex<ContextManager>>,
    event_tx: &broadcast::Sender<OutputEvent>,
    config_path: Option<&Path>,
) -> Result<DaemonStatus, String> {
    let new_config = match config_path {
        Some(path) => Config::load_or_default(path)
            .map_err(|err| format!("failed to reload {}: {err}", path.display()))?,
        None => Config::default(),
    };
    let mut mgr = manager
        .lock()
        .map_err(|_| "daemon state lock poisoned".to_string())?;
    let events = mgr.reload_config(new_config);
    let status = mgr.status(std::process::id(), config_path_string(config_path));
    drop(mgr);

    for event in events {
        let _ = event_tx.send(event);
    }
    Ok(status)
}

fn ensure_socket_dir(dir: &Path) -> Result<(), DaemonError> {
    if !dir.exists() {
        fs::create_dir_all(dir)?;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// Removes an orphaned socket file only if no live daemon is accepting on it.
fn cleanup_stale_socket(path: &Path) -> Result<(), DaemonError> {
    if path.symlink_metadata().is_err() {
        return Ok(());
    }
    if StdUnixStream::connect(path).is_ok() {
        return Err(DaemonError::AlreadyRunning(path.to_path_buf()));
    }
    remove_if_exists(path);
    Ok(())
}

fn remove_if_exists(path: &Path) {
    if let Err(err) = fs::remove_file(path) {
        if err.kind() != ErrorKind::NotFound {
            eprintln!("xuche-daemon: failed to remove {}: {err}", path.display());
        }
    }
}

async fn accept_loop(
    input_listener: UnixListener,
    events_listener: UnixListener,
    manager: Arc<Mutex<ContextManager>>,
    event_tx: broadcast::Sender<OutputEvent>,
    config_path: Option<PathBuf>,
    shutdown_tx: watch::Sender<bool>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut tasks: JoinSet<()> = JoinSet::new();

    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
            res = input_listener.accept() => {
                match res {
                    Ok((stream, _)) => {
                        let mgr = Arc::clone(&manager);
                        let tx = event_tx.clone();
                        let cfg_path = config_path.clone();
                        let shut_tx = shutdown_tx.clone();
                        let rx = shutdown_rx.clone();
                        tasks.spawn(handle_input_connection(stream, mgr, tx, cfg_path, shut_tx, rx));
                    }
                    Err(err) => {
                        eprintln!("xuche-daemon: input.sock accept error: {err}");
                    }
                }
            }
            res = events_listener.accept() => {
                match res {
                    Ok((stream, _)) => {
                        let event_rx = event_tx.subscribe();
                        let rx = shutdown_rx.clone();
                        tasks.spawn(handle_event_subscriber(stream, event_rx, rx));
                    }
                    Err(err) => {
                        eprintln!("xuche-daemon: events.sock accept error: {err}");
                    }
                }
            }
        }
    }

    drop(input_listener);
    drop(events_listener);
    drop(event_tx);

    while tasks.join_next().await.is_some() {}
}

async fn handle_input_connection(
    stream: UnixStream,
    manager: Arc<Mutex<ContextManager>>,
    event_tx: broadcast::Sender<OutputEvent>,
    config_path: Option<PathBuf>,
    shutdown_tx: watch::Sender<bool>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    let mut owned_contexts: HashSet<ContextId> = HashSet::new();

    loop {
        line.clear();
        let read_result = tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
                continue;
            }
            res = reader.read_line(&mut line) => res,
        };

        let bytes_read = match read_result {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        if bytes_read == 0 {
            break;
        }

        let mut trigger_shutdown = false;
        let (response, events) = match decode_ndjson::<InputRequest>(&line) {
            Ok(InputRequest::Status) => match manager.lock() {
                Ok(mgr) => (
                    InputResponse::Status(mgr.status(
                        std::process::id(),
                        config_path_string(config_path.as_deref()),
                    )),
                    Vec::new(),
                ),
                Err(_) => (
                    InputResponse::Error {
                        message: "daemon state lock poisoned".to_string(),
                    },
                    Vec::new(),
                ),
            },
            Ok(InputRequest::ReloadConfig) => {
                match reload_manager_config(&manager, &event_tx, config_path.as_deref()) {
                    Ok(status) => (InputResponse::Status(status), Vec::new()),
                    Err(message) => (InputResponse::Error { message }, Vec::new()),
                }
            }
            Ok(InputRequest::Shutdown) => {
                trigger_shutdown = true;
                (InputResponse::Ok, Vec::new())
            }
            Ok(req) => {
                let destroyed_id = match req {
                    InputRequest::DestroyContext { id } => Some(id),
                    _ => None,
                };
                match manager.lock() {
                    Ok(mut mgr) => {
                        let res = mgr.handle(req);
                        if let InputResponse::ContextCreated { id } = res.response {
                            owned_contexts.insert(id);
                        }
                        if let Some(id) = destroyed_id {
                            owned_contexts.remove(&id);
                        }
                        (res.response, res.events)
                    }
                    Err(_) => (
                        InputResponse::Error {
                            message: "daemon state lock poisoned".to_string(),
                        },
                        Vec::new(),
                    ),
                }
            }
            Err(err) => (
                InputResponse::Error {
                    message: format!("invalid request: {err}"),
                },
                Vec::new(),
            ),
        };

        // Non-blocking fire-and-forget broadcast: never awaits or stalls typing.
        for event in events {
            let _ = event_tx.send(event);
        }

        let encoded = match encode_ndjson(&response) {
            Ok(frame) => frame,
            Err(_) => break,
        };
        if write_half.write_all(encoded.as_bytes()).await.is_err() {
            break;
        }
        if write_half.flush().await.is_err() {
            break;
        }
        if trigger_shutdown {
            let _ = shutdown_tx.send(true);
            break;
        }
    }

    // Reclaim any contexts left open by an abruptly disconnected client.
    if !owned_contexts.is_empty() {
        if let Ok(mut mgr) = manager.lock() {
            for id in owned_contexts {
                for event in mgr.cleanup_context(id) {
                    let _ = event_tx.send(event);
                }
            }
        }
    }
}

async fn handle_event_subscriber(
    mut stream: UnixStream,
    mut event_rx: broadcast::Receiver<OutputEvent>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    loop {
        let recv_result = tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
                continue;
            }
            res = event_rx.recv() => res,
        };

        let event = match recv_result {
            Ok(ev) => ev,
            // Slow subscriber lagged behind ring buffer: skip dropped frames without blocking daemon.
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => break,
        };

        let frame = match encode_ndjson(&event) {
            Ok(f) => f,
            Err(_) => continue,
        };

        // Disconnect stalled/dead subscribers once their socket buffer fills up.
        match tokio::time::timeout(SUBSCRIBER_WRITE_TIMEOUT, stream.write_all(frame.as_bytes()))
            .await
        {
            Ok(Ok(())) => {}
            Ok(Err(_)) | Err(_) => break,
        }
    }
}
