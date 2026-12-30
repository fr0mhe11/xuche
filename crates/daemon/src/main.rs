//! `my-ime-daemon` binary: binds `input.sock` and `events.sock` until SIGINT/SIGTERM.

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use config::Config;
use daemon::start_server;
use protocol::paths::default_socket_dir;
use tokio::signal::unix::{signal, SignalKind};

struct CliArgs {
    socket_dir: PathBuf,
    config_path: Option<PathBuf>,
}

fn parse_args() -> Result<CliArgs, String> {
    let mut socket_dir = default_socket_dir();
    let mut config_path = default_config_path();
    let mut args = env::args().skip(1);

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--socket-dir" => {
                let val = args
                    .next()
                    .ok_or_else(|| "--socket-dir requires a path argument".to_string())?;
                socket_dir = PathBuf::from(val);
            }
            "--config" => {
                let val = args
                    .next()
                    .ok_or_else(|| "--config requires a path argument".to_string())?;
                config_path = Some(PathBuf::from(val));
            }
            "--help" | "-h" => {
                println!("Usage: my-ime-daemon [--socket-dir <DIR>] [--config <FILE>]");
                std::process::exit(0);
            }
            other => {
                return Err(format!("unknown argument: {other}"));
            }
        }
    }

    Ok(CliArgs {
        socket_dir,
        config_path,
    })
}

fn default_config_path() -> Option<PathBuf> {
    if let Ok(xdg) = env::var("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return Some(PathBuf::from(xdg).join("my-ime").join("config.toml"));
        }
    }
    env::var("HOME")
        .ok()
        .filter(|h| !h.is_empty())
        .map(|h| PathBuf::from(h).join(".config/my-ime/config.toml"))
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = match parse_args() {
        Ok(args) => args,
        Err(msg) => {
            eprintln!("my-ime-daemon: {msg}");
            return ExitCode::FAILURE;
        }
    };

    let cfg = match cli.config_path {
        Some(ref path) => match Config::load_or_default(path) {
            Ok(c) => c,
            Err(err) => {
                eprintln!("my-ime-daemon: failed to load {}: {err}", path.display());
                return ExitCode::FAILURE;
            }
        },
        None => Config::default(),
    };

    let running = match start_server(&cli.socket_dir, cfg) {
        Ok(d) => d,
        Err(err) => {
            eprintln!("my-ime-daemon: failed to start: {err}");
            return ExitCode::FAILURE;
        }
    };

    wait_for_shutdown_signal().await;
    running.shutdown().await;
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
