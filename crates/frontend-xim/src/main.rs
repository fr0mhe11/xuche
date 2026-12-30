//! `my-ime-xim`: Pure synchronous Thin-Client XIM server using `x11rb` + `client-sdk`.

mod handler;
mod keymap;
mod log;
mod sync_queue;

use std::env;
use std::io;
use std::os::fd::AsRawFd;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::ConnectionExt as _;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use xim::x11rb::{HasConnection, X11rbServer};
use xim::XimConnections;

use crate::handler::XimHandler;
use crate::keymap::X11Keymap;
use crate::log::{log_error, log_info, log_warn};
use crate::sync_queue::parse_sync_reply;

const DEFAULT_XIM_NAME: &str = "my-ime";
const ENV_XIM_NAME: &str = "MY_IME_XIM_NAME";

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

fn main() -> ExitCode {
    log_info!("my-ime-xim starting");

    if let Err(err) = install_signal_handlers() {
        log_error!("failed to install SIGINT/SIGTERM handlers: {err}");
        return ExitCode::FAILURE;
    }

    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(pair) => pair,
        Err(err) => {
            log_error!("failed to connect to X11 display: {err}");
            return ExitCode::FAILURE;
        }
    };

    let keymap = match X11Keymap::load_from_connection(&conn) {
        Ok(km) => km,
        Err(err) => {
            log_warn!("failed to load initial X11 keyboard mapping ({err}); using empty map");
            X11Keymap::default()
        }
    };

    let xim_protocol_atom = match conn
        .intern_atom(false, b"_XIM_PROTOCOL")
        .map(|cookie| cookie.reply())
    {
        Ok(Ok(reply)) => reply.atom,
        Ok(Err(err)) => {
            log_error!("failed to intern _XIM_PROTOCOL atom: {err}");
            return ExitCode::FAILURE;
        }
        Err(err) => {
            log_error!("failed to request _XIM_PROTOCOL atom: {err}");
            return ExitCode::FAILURE;
        }
    };

    let im_name = resolve_xim_name();
    let mut server = match X11rbServer::init(conn, screen_num, &im_name, xim::ALL_LOCALES) {
        Ok(srv) => srv,
        Err(err) => {
            log_error!("failed to initialize XIM server '@im={im_name}': {err}");
            return ExitCode::FAILURE;
        }
    };

    let mut connections = XimConnections::new();
    let mut handler = XimHandler::new(keymap);

    log_info!("my-ime-xim ready (XMODIFIERS=@im={im_name})");

    while !shutdown_requested() {
        // Drain all buffered/readable X11 events before waiting in poll().
        loop {
            if shutdown_requested() {
                break;
            }
            match server.conn().poll_for_event() {
                Ok(Some(event)) => {
                    let mut sync_reply = None;
                    if let Event::ClientMessage(msg) = &event {
                        if msg.type_ == xim_protocol_atom {
                            handler.set_current_com_win(msg.window);
                            if msg.format == 8 {
                                if let Some((im_id, ic_id)) = parse_sync_reply(&msg.data.as_data8())
                                {
                                    sync_reply = Some((msg.window, im_id, ic_id));
                                }
                            }
                        }
                    }

                    match server.filter_event(&event, &mut connections, &mut handler) {
                        Ok(true) => {}
                        Ok(false) => {
                            if matches!(event, Event::MappingNotify(_)) {
                                handler.reload_keymap(server.conn());
                            }
                        }
                        Err(err) => {
                            log_warn!("XIM event processing error: {err}");
                        }
                    }

                    if let Some((com_win, im_id, ic_id)) = sync_reply {
                        if let Err(err) =
                            handler.handle_sync_reply(&mut server, com_win, im_id, ic_id)
                        {
                            log_warn!("failed to flush queued ForwardEvent on SyncReply: {err}");
                        }
                    }

                    if let Err(err) = handler.flush_pending_sync_requests(&mut server) {
                        log_warn!("failed to send XIM_SYNC barrier: {err}");
                    }
                }
                Ok(None) => break,
                Err(err) => {
                    log_info!("X11 display connection closed: {err}");
                    return ExitCode::SUCCESS;
                }
            }
        }

        if shutdown_requested() {
            break;
        }

        if let Err(err) = handler.flush_expired_sync_queues(&mut server) {
            log_warn!("failed to fail-open flush expired XIM_SYNC queue: {err}");
        }

        if let Err(err) = server.conn().flush() {
            log_info!("X11 connection flush failed (exiting): {err}");
            break;
        }

        let timeout_ms = handler.next_poll_timeout_ms();
        let mut pfd = libc::pollfd {
            fd: server.conn().stream().as_raw_fd(),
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
            return ExitCode::FAILURE;
        }

        if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
            log_info!("X11 socket hangup/error; exiting cleanly");
            break;
        }
    }

    log_info!("my-ime-xim shutting down cleanly");
    ExitCode::SUCCESS
}
