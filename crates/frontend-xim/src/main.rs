//! `my-ime-xim`: Pure synchronous Thin-Client XIM 1.0 server using `x11rb` + `client-sdk`.

mod handler;
mod keymap;
mod log;
mod session;
mod transport;

use std::env;
use std::io;
use std::os::fd::AsRawFd;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};

use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::handler::XimHandler;
use crate::keymap::X11Keymap;
use crate::log::{log_error, log_info, log_warn};
use crate::transport::{EventOutcome, XimTransport};

const DEFAULT_XIM_NAME: &str = "my-ime";
const ENV_XIM_NAME: &str = "MY_IME_XIM_NAME";
const ENV_XIM_SYNC: &str = "MY_IME_XIM_SYNC";
const ENV_XIM_RECONNECT: &str = "MY_IME_XIM_RECONNECT";

const RECONNECT_INITIAL_MS: libc::c_int = 250;
const RECONNECT_MAX_MS: libc::c_int = 2000;

static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_termination_signal(_sig: libc::c_int) {
    SHUTDOWN_REQUESTED.store(true, Ordering::Relaxed);
}

fn shutdown_requested() -> bool {
    SHUTDOWN_REQUESTED.load(Ordering::Relaxed)
}

/// Registers `SIGINT` and `SIGTERM` handlers WITHOUT `SA_RESTART` so blocking
/// `poll()` calls wake immediately with `EINTR` on signal delivery.
fn install_signal_handlers() -> Result<(), io::Error> {
    // SAFETY: `sigaction` is zero-initialized and populated with a valid
    // async-signal-safe `extern "C"` handler that only writes to an `AtomicBool`.
    // Leaving `sa_flags = 0` (no `SA_RESTART`) ensures `poll()` returns `EINTR`.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = handle_termination_signal as *const () as usize;
        libc::sigemptyset(&mut action.sa_mask);
        action.sa_flags = 0;

        for sig in [libc::SIGINT, libc::SIGTERM] {
            if libc::sigaction(sig, &action, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

fn resolve_xim_name() -> String {
    env::var(ENV_XIM_NAME)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_XIM_NAME.to_string())
}

fn resolve_env_bool(var: &str, default: bool) -> bool {
    match env::var(var) {
        Ok(val) => match val.trim().to_ascii_lowercase().as_str() {
            "0" | "false" | "no" | "off" => false,
            "1" | "true" | "yes" | "on" => true,
            _ => default,
        },
        Err(_) => default,
    }
}

/// Signal-interruptible wait used only during optional `MY_IME_XIM_RECONNECT=1` backoff.
fn wait_interruptible(ms: libc::c_int) {
    // SAFETY: `poll(NULL, 0, ms)` is POSIX-defined to sleep for `ms` milliseconds
    // while waking immediately with `EINTR` on `SIGINT`/`SIGTERM`.
    unsafe {
        let _ = libc::poll(std::ptr::null_mut(), 0, ms);
    }
}

enum SessionExit {
    Clean,
    Disconnected,
    Failed,
}

fn run_session(im_name: &str, sync_enabled: bool) -> SessionExit {
    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(pair) => pair,
        Err(err) => {
            log_error!("failed to connect to X11 display: {err}");
            return SessionExit::Disconnected;
        }
    };

    let keymap = match X11Keymap::load_from_connection(&conn) {
        Ok(km) => km,
        Err(err) => {
            log_warn!("failed to load initial X11 keyboard mapping ({err}); using empty map");
            X11Keymap::default()
        }
    };

    let mut transport = match XimTransport::init(conn, screen_num, im_name, xim::ALL_LOCALES) {
        Ok(t) => t,
        Err(err) => {
            log_error!("failed to initialize XIM server '@im={im_name}': {err}");
            return SessionExit::Failed;
        }
    };

    let mut handler = XimHandler::new(keymap, sync_enabled);
    log_info!("my-ime-xim ready (XMODIFIERS=@im={im_name}, sync={sync_enabled})");

    let mut exit = SessionExit::Clean;

    while !shutdown_requested() {
        // Drain all buffered/readable X11 events before waiting in poll().
        loop {
            if shutdown_requested() {
                break;
            }
            match transport.conn().poll_for_event() {
                Ok(Some(event)) => match transport.filter_event(&event, &mut handler) {
                    Ok(EventOutcome::Handled) => {}
                    Ok(EventOutcome::SelectionLost) => {
                        transport.shutdown(&mut handler);
                        return SessionExit::Clean;
                    }
                    Ok(EventOutcome::Ignored) => {
                        if matches!(event, Event::MappingNotify(_)) {
                            handler.reload_keymap(transport.conn());
                        }
                    }
                    Err(err) => {
                        log_warn!("XIM event processing error: {err}");
                    }
                },
                Ok(None) => break,
                Err(err) => {
                    log_info!("X11 display connection closed: {err}");
                    exit = SessionExit::Disconnected;
                    break;
                }
            }
        }

        if shutdown_requested() || !matches!(exit, SessionExit::Clean) {
            break;
        }

        if let Err(err) = handler.drive_pending_sessions(&mut transport) {
            log_warn!("XIM pending event processing error: {err}");
        }

        if let Err(err) = handler.flush_expired_sync_sessions(&mut transport) {
            log_warn!("failed to fail-open resume expired XIM sync session: {err}");
        }

        if let Err(err) = transport.conn().flush() {
            log_info!("X11 connection flush failed (exiting): {err}");
            exit = SessionExit::Disconnected;
            break;
        }

        let timeout_ms = handler.next_poll_timeout_ms();
        let mut pfd = libc::pollfd {
            fd: transport.conn().stream().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` points to a valid `pollfd` for the live X11 connection socket.
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                if shutdown_requested() {
                    break;
                }
                continue;
            }
            log_error!("poll() on X11 socket failed: {err}");
            exit = SessionExit::Failed;
            break;
        }

        if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
            log_info!("X11 socket hangup/error; disconnecting cleanly");
            exit = SessionExit::Disconnected;
            break;
        }
    }

    transport.shutdown(&mut handler);
    exit
}

fn main() -> ExitCode {
    log_info!("my-ime-xim starting");

    if let Err(err) = install_signal_handlers() {
        log_error!("failed to install SIGINT/SIGTERM handlers: {err}");
        return ExitCode::FAILURE;
    }

    let im_name = resolve_xim_name();
    let sync_enabled = resolve_env_bool(ENV_XIM_SYNC, true);
    let reconnect = resolve_env_bool(ENV_XIM_RECONNECT, false);
    let mut backoff_ms = RECONNECT_INITIAL_MS;

    loop {
        match run_session(&im_name, sync_enabled) {
            SessionExit::Clean => {
                log_info!("my-ime-xim shutting down cleanly");
                return ExitCode::SUCCESS;
            }
            SessionExit::Failed => {
                return ExitCode::FAILURE;
            }
            SessionExit::Disconnected => {
                if !reconnect || shutdown_requested() {
                    log_info!("my-ime-xim exiting after X11 disconnect");
                    return ExitCode::SUCCESS;
                }
                log_info!("reconnecting to X11 display in {backoff_ms}ms...");
                wait_interruptible(backoff_ms);
                backoff_ms = (backoff_ms * 2).min(RECONNECT_MAX_MS);
            }
        }
    }
}
