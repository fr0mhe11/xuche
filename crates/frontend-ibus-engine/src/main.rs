//! `my-ime-ibus-engine`: Official IBus Engine plugin for GNOME's native `ibus-daemon`.
//!
//! Modes:
//! - `--ibus`: launched by `ibus-daemon`; registers `/org/freedesktop/IBus/Factory` and
//!   requests `org.freedesktop.IBus.MyIme` on the private IBus bus.
//! - standalone (no `--ibus`): local dev testing; registers Factory and calls
//!   `org.freedesktop.IBus.RegisterComponent(IBusComponent)` on `/org/freedesktop/IBus`.

mod bus;
mod engine;
mod factory;
mod ibus_types;
mod log;

use std::env;
use std::process::ExitCode;
use std::sync::Arc;

use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::Notify;

use crate::bus::connect_ibus_daemon;
use crate::factory::{IBusFactory, IBusFactoryService, FACTORY_OBJECT_PATH};
use crate::ibus_types::{build_ibus_component, ENGINE_BUS_NAME};
use crate::log::{log_error, log_info};

const IBUS_BUS_NAME: &str = "org.freedesktop.IBus";
const IBUS_OBJECT_PATH: &str = "/org/freedesktop/IBus";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunMode {
    IbusDaemon,
    Standalone,
}

fn parse_run_mode<I, S>(args: I) -> RunMode
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    if args.into_iter().skip(1).any(|arg| arg.as_ref() == "--ibus") {
        RunMode::IbusDaemon
    } else {
        RunMode::Standalone
    }
}

fn standalone_exec_command() -> String {
    env::current_exe()
        .ok()
        .and_then(|p| p.into_os_string().into_string().ok())
        .map(|exe| format!("{exe} --ibus"))
        .unwrap_or_else(|| "my-ime-ibus-engine --ibus".to_string())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let mode = parse_run_mode(env::args());
    log_info!("my-ime-ibus-engine starting (mode={mode:?})");

    let (conn, batcher, addr) = match connect_ibus_daemon().await {
        Ok(res) => res,
        Err(err) => {
            log_error!("{err}");
            return ExitCode::FAILURE;
        }
    };
    log_info!(
        "connected to ibus-daemon private D-Bus: {addr} (batching={})",
        batcher.is_enabled()
    );

    let shutdown = Arc::new(Notify::new());

    // Register BOTH `org.freedesktop.IBus.Factory` and `org.freedesktop.IBus.Service`
    // at `/org/freedesktop/IBus/Factory` before requesting bus name or registering component.
    if let Err(err) = conn
        .object_server()
        .at(FACTORY_OBJECT_PATH, IBusFactory::new(batcher))
        .await
    {
        log_error!("failed to register org.freedesktop.IBus.Factory: {err}");
        return ExitCode::FAILURE;
    }
    if let Err(err) = conn
        .object_server()
        .at(
            FACTORY_OBJECT_PATH,
            IBusFactoryService::new(Arc::clone(&shutdown)),
        )
        .await
    {
        log_error!("failed to register org.freedesktop.IBus.Service on Factory: {err}");
        return ExitCode::FAILURE;
    }

    match mode {
        RunMode::IbusDaemon => {
            if let Err(err) = conn.request_name(ENGINE_BUS_NAME).await {
                log_error!("failed to acquire bus name '{ENGINE_BUS_NAME}': {err}");
                return ExitCode::FAILURE;
            }
            log_info!("acquired bus name '{ENGINE_BUS_NAME}' on private IBus bus");
        }
        RunMode::Standalone => {
            let exec_cmd = standalone_exec_command();
            let component = match build_ibus_component(&exec_cmd) {
                Ok(val) => val,
                Err(err) => {
                    log_error!("failed to build IBusComponent: {err}");
                    return ExitCode::FAILURE;
                }
            };
            if let Err(err) = conn
                .call_method(
                    Some(IBUS_BUS_NAME),
                    IBUS_OBJECT_PATH,
                    Some(IBUS_BUS_NAME),
                    "RegisterComponent",
                    &(component,),
                )
                .await
            {
                log_error!("failed to call {IBUS_BUS_NAME}.RegisterComponent: {err}");
                return ExitCode::FAILURE;
            }
            log_info!("registered IBusComponent '{ENGINE_BUS_NAME}' in standalone mode");
        }
    }

    log_info!("my-ime-ibus-engine ready on {FACTORY_OBJECT_PATH}");
    wait_for_shutdown(&shutdown).await;
    log_info!("my-ime-ibus-engine shutting down");
    ExitCode::SUCCESS
}

async fn wait_for_shutdown(factory_destroy: &Notify) {
    let mut sigterm = signal(SignalKind::terminate()).ok();
    match sigterm.as_mut() {
        Some(term) => {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
                _ = factory_destroy.notified() => {}
            }
        }
        None => {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = factory_destroy.notified() => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_run_mode_detects_ibus_flag() {
        assert_eq!(parse_run_mode(["my-ime-ibus-engine"]), RunMode::Standalone);
        assert_eq!(
            parse_run_mode(["my-ime-ibus-engine", "--ibus"]),
            RunMode::IbusDaemon
        );
    }
}
