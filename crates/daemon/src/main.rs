//! `my-ime-daemon` binary: binds `input.sock` and `events.sock` until SIGINT/SIGTERM.

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use config::Config;
use daemon::{start_server_with_config_path, RunningDaemon};
use protocol::paths::{default_config_path, default_socket_dir};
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

// Single-threaded event loop eliminates cross-thread wakeup jitter and idle
// worker stacks while all hot-path socket I/O stays fully async.
#[tokio::main(flavor = "current_thread")]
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

    let running = match start_server_with_config_path(&cli.socket_dir, cfg, cli.config_path) {
        Ok(d) => d,
        Err(err) => {
            eprintln!("my-ime-daemon: failed to start: {err}");
            return ExitCode::FAILURE;
        }
    };

    run_signal_loop(&running).await;
    running.shutdown().await;
    ExitCode::SUCCESS
}

async fn run_signal_loop(running: &RunningDaemon) {
    let mut sigterm = signal(SignalKind::terminate()).ok();
    let mut sighup = signal(SignalKind::hangup()).ok();

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            _ = async {
                if let Some(ref mut term) = sigterm {
                    term.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => break,
            _ = running.wait_shutdown() => break,
            _ = async {
                if let Some(ref mut hup) = sighup {
                    hup.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                match running.reload_config() {
                    Ok(status) => {
                        eprintln!(
                            "my-ime-daemon: reloaded config (layout={}, flexible_compose_order={})",
                            status.layout, status.flexible_compose_order
                        );
                    }
                    Err(err) => {
                        eprintln!("my-ime-daemon: SIGHUP reload failed: {err}");
                    }
                }
            }
        }
    }
}
