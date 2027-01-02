//! `xuche-tray`: Pure `zbus` 5 `org.kde.StatusNotifierItem` (SNI) system tray
//! indicator for `xuche`, showing live Hangul/English status via `events.sock`.

mod icons;
mod menu;
mod sni;
mod subscriber;

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use protocol::paths::default_socket_dir;
use protocol::InputMode;
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::{watch, Notify};
use zbus::Connection;

use crate::menu::{DBusMenu, MENU_OBJECT_PATH};
use crate::sni::{
    register_with_watcher, watch_watcher_owner, ModeState, StatusNotifierItem, SNI_OBJECT_PATH,
};
use crate::subscriber::DaemonSubscriber;

#[derive(Debug, PartialEq, Eq)]
enum CliAction {
    Run { socket_dir: PathBuf },
    Help,
}

fn parse_args<I, S>(args: I) -> Result<CliAction, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut socket_dir = default_socket_dir();
    let mut iter = args.into_iter().skip(1);

    while let Some(arg) = iter.next() {
        match arg.as_ref() {
            "--socket-dir" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--socket-dir requires a path argument".to_string())?;
                socket_dir = PathBuf::from(val.as_ref());
            }
            "--help" | "-h" => return Ok(CliAction::Help),
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    Ok(CliAction::Run { socket_dir })
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let socket_dir = match parse_args(env::args()) {
        Ok(CliAction::Run { socket_dir }) => socket_dir,
        Ok(CliAction::Help) => {
            println!("Usage: xuche-tray [--socket-dir <DIR>]");
            return ExitCode::SUCCESS;
        }
        Err(msg) => {
            eprintln!("xuche-tray: {msg}");
            return ExitCode::FAILURE;
        }
    };

    let shutdown = Arc::new(Notify::new());
    let mode_state = ModeState::new(InputMode::Latin);
    let (mode_tx, mut mode_rx) = watch::channel(InputMode::Latin);

    let conn = match Connection::session().await {
        Ok(c) => c,
        Err(err) => {
            eprintln!("xuche-tray: failed to connect to D-Bus session bus: {err}");
            return ExitCode::FAILURE;
        }
    };

    let sni_item = match StatusNotifierItem::new(mode_state.clone()) {
        Ok(item) => item,
        Err(err) => {
            eprintln!("xuche-tray: failed to initialize StatusNotifierItem: {err}");
            return ExitCode::FAILURE;
        }
    };

    if let Err(err) = conn.object_server().at(SNI_OBJECT_PATH, sni_item).await {
        eprintln!("xuche-tray: failed to register {SNI_OBJECT_PATH}: {err}");
        return ExitCode::FAILURE;
    }

    let dbus_menu = DBusMenu::new(Arc::clone(&shutdown));
    if let Err(err) = conn.object_server().at(MENU_OBJECT_PATH, dbus_menu).await {
        eprintln!("xuche-tray: failed to register {MENU_OBJECT_PATH}: {err}");
        return ExitCode::FAILURE;
    }

    let bus_name = format!("org.kde.StatusNotifierItem-{}-1", std::process::id());
    if let Err(err) = conn.request_name(bus_name.as_str()).await {
        eprintln!("xuche-tray: failed to acquire bus name '{bus_name}': {err}");
        return ExitCode::FAILURE;
    }

    register_with_watcher(&conn, &bus_name).await;

    let watcher_task = tokio::spawn(watch_watcher_owner(
        conn.clone(),
        bus_name.clone(),
        Arc::clone(&shutdown),
    ));

    let daemon_sub = DaemonSubscriber::spawn(socket_dir, mode_tx);

    let iface_ref = match conn
        .object_server()
        .interface::<_, StatusNotifierItem>(SNI_OBJECT_PATH)
        .await
    {
        Ok(r) => r,
        Err(err) => {
            eprintln!("xuche-tray: failed to resolve SNI interface handle: {err}");
            shutdown.notify_waiters();
            daemon_sub.stop_and_join();
            let _ = watcher_task.await;
            return ExitCode::FAILURE;
        }
    };

    let mut sigterm = signal(SignalKind::terminate()).ok();

    loop {
        let should_exit = match sigterm.as_mut() {
            Some(term) => tokio::select! {
                changed = mode_rx.changed() => {
                    if changed.is_err() {
                        true
                    } else {
                        let new_mode = *mode_rx.borrow_and_update();
                        mode_state.set(new_mode);
                        let emitter = iface_ref.signal_emitter();
                        let _ = StatusNotifierItem::new_icon(emitter).await;
                        let _ = StatusNotifierItem::new_tool_tip(emitter).await;
                        false
                    }
                }
                _ = shutdown.notified() => true,
                _ = tokio::signal::ctrl_c() => true,
                _ = term.recv() => true,
            },
            None => tokio::select! {
                changed = mode_rx.changed() => {
                    if changed.is_err() {
                        true
                    } else {
                        let new_mode = *mode_rx.borrow_and_update();
                        mode_state.set(new_mode);
                        let emitter = iface_ref.signal_emitter();
                        let _ = StatusNotifierItem::new_icon(emitter).await;
                        let _ = StatusNotifierItem::new_tool_tip(emitter).await;
                        false
                    }
                }
                _ = shutdown.notified() => true,
                _ = tokio::signal::ctrl_c() => true,
            },
        };

        if should_exit {
            break;
        }
    }

    shutdown.notify_waiters();
    daemon_sub.stop_and_join();
    let _ = watcher_task.await;
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_args_supports_socket_dir_and_help() {
        assert_eq!(
            parse_args(["xuche-tray"]).expect("default"),
            CliAction::Run {
                socket_dir: default_socket_dir(),
            }
        );
        assert_eq!(
            parse_args(["xuche-tray", "--socket-dir", "/tmp/custom"]).expect("socket-dir"),
            CliAction::Run {
                socket_dir: PathBuf::from("/tmp/custom"),
            }
        );
        assert_eq!(
            parse_args(["xuche-tray", "-h"]).expect("help"),
            CliAction::Help
        );
        assert!(parse_args(["xuche-tray", "--socket-dir"]).is_err());
        assert!(parse_args(["xuche-tray", "--bogus"]).is_err());
    }
}
