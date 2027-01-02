//! `xuche-tray`: Pure `zbus` 5 `org.kde.StatusNotifierItem` (SNI) system tray
//! indicator for `xuche`, showing live Hangul/English status via `events.sock`.

mod icons;
mod menu;
mod sni;
mod subscriber;

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use protocol::paths::default_socket_dir;
use protocol::InputMode;
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::watch;
use zbus::Connection;

use crate::menu::{DBusMenu, MENU_OBJECT_PATH};
use crate::sni::{spawn_watcher_registration, ModeState, StatusNotifierItem, SNI_OBJECT_PATH};
use crate::subscriber::spawn_daemon_subscriber;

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

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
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

    let dbus_menu = DBusMenu::new(shutdown_tx.clone(), socket_dir.clone());
    if let Err(err) = conn.object_server().at(MENU_OBJECT_PATH, dbus_menu).await {
        eprintln!("xuche-tray: failed to register {MENU_OBJECT_PATH}: {err}");
        return ExitCode::FAILURE;
    }

    let bus_name = format!("org.kde.StatusNotifierItem-{}-1", std::process::id());
    if let Err(err) = conn.request_name(bus_name.as_str()).await {
        eprintln!("xuche-tray: failed to acquire bus name '{bus_name}': {err}");
        return ExitCode::FAILURE;
    }

    let watcher_task =
        spawn_watcher_registration(conn.clone(), bus_name, shutdown_tx.subscribe()).await;

    let daemon_sub = spawn_daemon_subscriber(socket_dir, mode_tx, shutdown_tx.subscribe());

    let iface_ref = match conn
        .object_server()
        .interface::<_, StatusNotifierItem>(SNI_OBJECT_PATH)
        .await
    {
        Ok(r) => r,
        Err(err) => {
            eprintln!("xuche-tray: failed to resolve SNI interface handle: {err}");
            let _ = shutdown_tx.send(true);
            let _ = daemon_sub.await;
            let _ = watcher_task.await;
            return ExitCode::FAILURE;
        }
    };

    let mut sigterm = signal(SignalKind::terminate()).ok();

    while !*shutdown_rx.borrow() {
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
                changed = shutdown_rx.changed() => changed.is_err() || *shutdown_rx.borrow(),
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
                changed = shutdown_rx.changed() => changed.is_err() || *shutdown_rx.borrow(),
                _ = tokio::signal::ctrl_c() => true,
            },
        };

        if should_exit {
            break;
        }
    }

    let _ = shutdown_tx.send(true);
    let _ = daemon_sub.await;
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

    #[tokio::test]
    async fn dbus_p2p_wire_roundtrip_for_sni_and_dbusmenu() {
        use std::collections::HashMap;
        use std::future::poll_fn;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use std::time::Duration;

        use tokio::net::UnixStream;
        use zbus::connection::Builder;
        use zbus::export::futures_core::Stream;
        use zbus::zvariant::OwnedValue;
        use zbus::{Guid, MessageStream};

        use crate::menu::{MenuLayout, MENU_EXIT_ID, MENU_ROOT_ID, MENU_SETTINGS_ID};

        let (server_stream, client_stream) = UnixStream::pair().expect("unix stream pair");
        let mode_state = ModeState::new(InputMode::Latin);
        let sni = StatusNotifierItem::new(mode_state.clone()).expect("sni");

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let settings_clicks = Arc::new(AtomicUsize::new(0));
        let clicks_clone = Arc::clone(&settings_clicks);
        let menu = DBusMenu::with_settings_launcher(
            shutdown_tx,
            Arc::new(move || {
                clicks_clone.fetch_add(1, Ordering::SeqCst);
            }),
        );

        let guid = Guid::from_static_str("abcdef0123456789abcdef0123456789").expect("static guid");
        let server_fut = Builder::unix_stream(server_stream)
            .server(guid)
            .expect("server guid")
            .p2p()
            .serve_at(SNI_OBJECT_PATH, sni)
            .expect("serve sni")
            .serve_at(MENU_OBJECT_PATH, menu)
            .expect("serve menu")
            .build();
        let client_fut = Builder::unix_stream(client_stream).p2p().build();

        let (server_conn, client_conn) =
            tokio::try_join!(server_fut, client_fut).expect("p2p handshake");

        // 1. Fetch all SNI properties over live D-Bus wire (`Properties.GetAll`).
        let reply = client_conn
            .call_method(
                None::<&str>,
                SNI_OBJECT_PATH,
                Some("org.freedesktop.DBus.Properties"),
                "GetAll",
                &("org.kde.StatusNotifierItem",),
            )
            .await
            .expect("GetAll SNI properties");
        let props: HashMap<String, OwnedValue> = reply.body().deserialize().expect("decode GetAll");
        for expected in [
            "Category",
            "Id",
            "Title",
            "Status",
            "WindowId",
            "IconName",
            "IconThemePath",
            "IconPixmap",
            "OverlayIconName",
            "OverlayIconPixmap",
            "AttentionIconName",
            "AttentionIconPixmap",
            "AttentionMovieName",
            "ToolTip",
            "ItemIsMenu",
            "Menu",
        ] {
            assert!(
                props.contains_key(expected),
                "missing SNI property '{expected}' in wire GetAll"
            );
        }

        // 2. Call `com.canonical.dbusmenu.GetLayout` over live D-Bus wire and verify `(u(ia{sv}av))`.
        let layout_reply = client_conn
            .call_method(
                None::<&str>,
                MENU_OBJECT_PATH,
                Some("com.canonical.dbusmenu"),
                "GetLayout",
                &(MENU_ROOT_ID, -1i32, Vec::<String>::new()),
            )
            .await
            .expect("GetLayout wire call");
        let (rev, (root_id, _, children)): (u32, MenuLayout) = layout_reply
            .body()
            .deserialize()
            .expect("decode (u(ia{sv}av))");
        assert_eq!(rev, 1);
        assert_eq!(root_id, MENU_ROOT_ID);
        assert_eq!(children.len(), 2);

        // 3. Emit `NewIcon` + `NewToolTip` on mode change and verify client receives signals + updated ToolTip.
        let mut msg_stream = MessageStream::from(&client_conn);
        let iface_ref = server_conn
            .object_server()
            .interface::<_, StatusNotifierItem>(SNI_OBJECT_PATH)
            .await
            .expect("sni iface ref");
        mode_state.set(InputMode::Hangul);
        StatusNotifierItem::new_icon(iface_ref.signal_emitter())
            .await
            .expect("emit NewIcon");
        StatusNotifierItem::new_tool_tip(iface_ref.signal_emitter())
            .await
            .expect("emit NewToolTip");

        let mut seen_signals = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), async {
            while seen_signals.len() < 2 {
                let msg = poll_fn(|cx| std::pin::Pin::new(&mut msg_stream).poll_next(cx))
                    .await
                    .expect("stream open")
                    .expect("valid dbus msg");
                if let Some(member) = msg.header().member() {
                    seen_signals.push(member.as_str().to_string());
                }
            }
        })
        .await
        .expect("receive SNI signals");
        assert_eq!(seen_signals, vec!["NewIcon", "NewToolTip"]);

        let tooltip_reply = client_conn
            .call_method(
                None::<&str>,
                SNI_OBJECT_PATH,
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &("org.kde.StatusNotifierItem", "ToolTip"),
            )
            .await
            .expect("Get ToolTip");
        let tooltip_val: OwnedValue = tooltip_reply.body().deserialize().expect("decode ToolTip");
        let (_, _, title, desc): crate::sni::ToolTip =
            tooltip_val.try_into().expect("decode ToolTip tuple");
        assert_eq!(title, "xuche");
        assert_eq!(desc, "한글 (Hangul)");

        // 4. Invoke Settings and Exit menu clicks over live D-Bus wire.
        client_conn
            .call_method(
                None::<&str>,
                MENU_OBJECT_PATH,
                Some("com.canonical.dbusmenu"),
                "Event",
                &(MENU_SETTINGS_ID, "clicked", OwnedValue::from(0i32), 0u32),
            )
            .await
            .expect("Event Settings");
        assert_eq!(settings_clicks.load(Ordering::SeqCst), 1);

        client_conn
            .call_method(
                None::<&str>,
                MENU_OBJECT_PATH,
                Some("com.canonical.dbusmenu"),
                "Event",
                &(MENU_EXIT_ID, "clicked", OwnedValue::from(0i32), 0u32),
            )
            .await
            .expect("Event Exit");
        assert!(*shutdown_rx.borrow_and_update());
    }
}
