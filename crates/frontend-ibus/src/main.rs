//! `my-ime-ibus`: Pure Thin-Client IBus D-Bus frontend communicating with `my-ime-daemon`
//! exclusively through `client-sdk::InputClient`.

mod context;
mod ibus_types;
mod log;
mod portal;

use std::env;
use std::process::ExitCode;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

use tokio::signal::unix::{signal, SignalKind};
use zbus::Connection;

use crate::log::{log_error, log_info};
use crate::portal::{IBusPortal, IBusService};

const IBUS_OBJECT_PATH: &str = "/org/freedesktop/IBus";
const DEFAULT_BUS_NAMES: [&str; 2] = ["org.freedesktop.portal.IBus", "org.freedesktop.IBus"];
const ENV_BUS_NAME: &str = "MY_IME_IBUS_BUS_NAME";

fn resolve_bus_names() -> Vec<String> {
    if let Ok(custom) = env::var(ENV_BUS_NAME) {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return vec![trimmed.to_string()];
        }
    }
    DEFAULT_BUS_NAMES.iter().map(|s| (*s).to_string()).collect()
}

#[tokio::main]
async fn main() -> ExitCode {
    log_info!("my-ime-ibus starting");

    let conn = match Connection::session().await {
        Ok(c) => c,
        Err(err) => {
            log_error!("failed to connect to D-Bus session bus: {err}");
            return ExitCode::FAILURE;
        }
    };

    let next_id = Arc::new(AtomicU64::new(1));
    if let Err(err) = conn
        .object_server()
        .at(IBUS_OBJECT_PATH, IBusPortal::new(Arc::clone(&next_id)))
        .await
    {
        log_error!("failed to register org.freedesktop.IBus.Portal at {IBUS_OBJECT_PATH}: {err}");
        return ExitCode::FAILURE;
    }
    if let Err(err) = conn
        .object_server()
        .at(IBUS_OBJECT_PATH, IBusService::new(Arc::clone(&next_id)))
        .await
    {
        log_error!("failed to register org.freedesktop.IBus at {IBUS_OBJECT_PATH}: {err}");
        return ExitCode::FAILURE;
    }

    let bus_names = resolve_bus_names();
    for name in &bus_names {
        match conn.request_name(name.as_str()).await {
            Ok(()) => {
                log_info!("acquired D-Bus service name: {name}");
            }
            Err(err) => {
                log_error!(
                    "failed to acquire D-Bus service name '{name}' (is ibus-daemon or fcitx5 already running?): {err}"
                );
                return ExitCode::FAILURE;
            }
        }
    }

    log_info!(
        "my-ime-ibus ready on {IBUS_OBJECT_PATH} (names: {})",
        bus_names.join(", ")
    );

    wait_for_shutdown_signal().await;
    log_info!("my-ime-ibus shutting down");
    ExitCode::SUCCESS
}

async fn wait_for_shutdown_signal() {
    let mut sigterm = signal(SignalKind::terminate()).ok();
    match sigterm.as_mut() {
        Some(term) => {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
        }
        None => {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}
