//! Unified management CLI (`xuche`) for daemon lifecycle, hot-reload, diagnostics, and watching.

mod check;
mod process;

use std::env;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use client_sdk::{query_status, reload_config, OutputSubscriber};
use protocol::paths::{default_config_path, default_socket_dir};
use protocol::{DaemonStatus, InputMode, OutputEvent};

use crate::check::run_check;
use crate::process::{
    activate_ibus_engine, find_settings_binary, running_frontends, running_tray, start_daemon,
    start_frontend, start_tray, stop_all, FrontendKind, FrontendStartOutcome, StartOutcome,
    TrayStartOutcome,
};

#[derive(Debug, PartialEq, Eq)]
struct GlobalOpts {
    socket_dir: PathBuf,
    config_path: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
enum CommandKind {
    Start {
        foreground: bool,
        log_path: Option<PathBuf>,
        activate_ibus: bool,
        frontends: Vec<FrontendKind>,
        tray: Option<bool>,
    },
    Stop,
    Restart {
        log_path: Option<PathBuf>,
        activate_ibus: bool,
        frontends: Vec<FrontendKind>,
        tray: Option<bool>,
    },
    Status {
        json: bool,
    },
    Reload,
    Check,
    Watch,
    Settings,
    Help,
    Version,
}

#[derive(Debug, PartialEq, Eq)]
struct ParsedArgs {
    global: GlobalOpts,
    command: CommandKind,
}

fn parse_args<I>(iter: I) -> Result<ParsedArgs, String>
where
    I: IntoIterator<Item = String>,
{
    let mut socket_dir = default_socket_dir();
    let mut config_path = default_config_path();
    let mut subcmd: Option<String> = None;
    let mut foreground = false;
    let mut log_path: Option<PathBuf> = None;
    let mut activate_ibus = false;
    let mut frontends: Vec<FrontendKind> = Vec::new();
    let mut tray: Option<bool> = None;
    let mut json = false;

    let mut args = iter.into_iter();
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
            "--foreground" | "-f" => foreground = true,
            "--log" => {
                let val = args
                    .next()
                    .ok_or_else(|| "--log requires a path argument".to_string())?;
                log_path = Some(PathBuf::from(val));
            }
            "--activate-ibus" => activate_ibus = true,
            "--tray" => tray = Some(true),
            "--no-tray" => tray = Some(false),
            "--frontend" => {
                let val = args
                    .next()
                    .ok_or_else(|| "--frontend requires a value (wayland|ibus|xim)".to_string())?;
                for token in val.split(',') {
                    let kind = FrontendKind::parse(token)?;
                    if !frontends.contains(&kind) {
                        frontends.push(kind);
                    }
                }
            }
            "--json" => json = true,
            "-h" | "--help" => {
                return Ok(ParsedArgs {
                    global: GlobalOpts {
                        socket_dir,
                        config_path,
                    },
                    command: CommandKind::Help,
                });
            }
            "-V" | "--version" => {
                return Ok(ParsedArgs {
                    global: GlobalOpts {
                        socket_dir,
                        config_path,
                    },
                    command: CommandKind::Version,
                });
            }
            token if !token.starts_with('-') && subcmd.is_none() => {
                subcmd = Some(token.to_string());
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    let command = match subcmd.as_deref() {
        None | Some("help") => CommandKind::Help,
        Some("version") => CommandKind::Version,
        Some("start") => CommandKind::Start {
            foreground,
            log_path,
            activate_ibus,
            frontends,
            tray,
        },
        Some("stop") => CommandKind::Stop,
        Some("restart") => CommandKind::Restart {
            log_path,
            activate_ibus,
            frontends,
            tray,
        },
        Some("status") => CommandKind::Status { json },
        Some("reload") => CommandKind::Reload,
        Some("check") => CommandKind::Check,
        Some("watch") => CommandKind::Watch,
        Some("settings") => CommandKind::Settings,
        Some(other) => return Err(format!("unknown subcommand: {other} (try `xuche --help`)")),
    };

    Ok(ParsedArgs {
        global: GlobalOpts {
            socket_dir,
            config_path,
        },
        command,
    })
}

fn print_help() {
    println!(
        "\
Usage: xuche [GLOBAL OPTIONS] <COMMAND> [OPTIONS]

Commands:
  start      Start xuche-daemon (and optional frontends / IBus activation)
  stop       Stop managed frontends and xuche-daemon gracefully
  restart    Restart xuche-daemon (preserving running managed frontends)
  status     Show live daemon PID, layout, mode, and managed frontends
  reload     Hot-reload config.toml across all active input contexts
  check      Run config, daemon, engine smoke, and desktop environment checks
  watch      Stream live OutputEvent updates from events.sock
  settings   Launch the GTK4 / Libadwaita settings GUI (xuche-settings)
  help       Print this help message

Global options:
  --socket-dir <DIR>       Override IPC socket directory
  --config <FILE>          Override config.toml path

Start/Restart options:
  --foreground, -f         Run xuche-daemon in the foreground (start only)
  --log <FILE>             Append daemon/frontend stdout+stderr to <FILE>
  --activate-ibus          Switch GNOME/IBus engine to `xuche` after start
  --frontend <NAME[,...]>  Launch & track non-GNOME frontend(s): wayland, ibus, xim
  --tray                   Force launching xuche-tray (default on `start`)
  --no-tray                Do not launch xuche-tray

Status options:
  --json                   Print daemon status as JSON"
    );
}

fn print_status(status: &DaemonStatus, socket_dir: &Path, json: bool) {
    if json {
        if let Ok(text) = serde_json::to_string_pretty(status) {
            println!("{text}");
        }
        return;
    }

    let mode = match status.mode {
        InputMode::Latin => "latin",
        InputMode::Hangul => "hangul",
    };
    println!("status: running");
    println!("pid: {}", status.pid);
    println!("layout: {}", status.layout);
    println!("flexible_compose_order: {}", status.flexible_compose_order);
    println!("compose_choseong_ssang: {}", status.compose_choseong_ssang);
    println!("mode: {mode} (scope={})", status.mode_scope);
    println!("active_contexts: {}", status.active_contexts);
    println!(
        "config: {}",
        status.config_path.as_deref().unwrap_or("<defaults>")
    );
    println!("socket_dir: {}", socket_dir.display());

    let frontends = running_frontends(socket_dir);
    if !frontends.is_empty() {
        let formatted: Vec<String> = frontends
            .iter()
            .map(|(k, pid)| format!("{} (pid={pid})", k.as_str()))
            .collect();
        println!("frontends: {}", formatted.join(", "));
    }
    if let Some(pid) = running_tray(socket_dir) {
        println!("tray: running (pid={pid})");
    }
}

fn run_start(
    socket_dir: &Path,
    config_path: Option<&Path>,
    foreground: bool,
    log_path: Option<&Path>,
    activate_ibus: bool,
    frontends: &[FrontendKind],
    tray: Option<bool>,
) -> ExitCode {
    if foreground && (!frontends.is_empty() || activate_ibus || tray == Some(true)) {
        eprintln!(
            "xuche: --foreground cannot be combined with --frontend, --activate-ibus, or --tray"
        );
        return ExitCode::FAILURE;
    }

    match start_daemon(socket_dir, config_path, foreground, log_path) {
        Ok(StartOutcome::ForegroundExited(code)) => {
            return ExitCode::from(u8::try_from(code).unwrap_or(1));
        }
        Ok(StartOutcome::AlreadyRunning(status)) => {
            println!(
                "xuche-daemon is already running (pid={}, layout={})",
                status.pid, status.layout
            );
        }
        Ok(StartOutcome::Started(status)) => {
            println!(
                "started xuche-daemon (pid={}, layout={})",
                status.pid, status.layout
            );
        }
        Err(err) => {
            eprintln!("xuche: {err}");
            return ExitCode::FAILURE;
        }
    }

    if frontends.contains(&FrontendKind::Ibus) && is_gnome_desktop() {
        eprintln!(
            "xuche: warning: GNOME session detected; standalone `xuche-ibus` may conflict with GNOME's `ibus-daemon` (prefer `xuche start --activate-ibus` with `xuche-ibus-engine`)"
        );
    }

    for &kind in frontends {
        match start_frontend(kind, socket_dir, log_path) {
            Ok(FrontendStartOutcome::AlreadyRunning(pid)) => {
                println!(
                    "frontend '{}' is already running (pid={pid})",
                    kind.as_str()
                );
            }
            Ok(FrontendStartOutcome::Started(pid)) => {
                println!("started frontend '{}' (pid={pid})", kind.as_str());
            }
            Err(err) => {
                eprintln!("xuche: {err}");
                return ExitCode::FAILURE;
            }
        }
    }

    if activate_ibus {
        match activate_ibus_engine() {
            Ok(active) => println!("activated IBus engine '{active}'"),
            Err(err) => {
                eprintln!("xuche: {err}");
                return ExitCode::FAILURE;
            }
        }
    }

    if !foreground && tray.unwrap_or(true) {
        match start_tray(socket_dir, log_path) {
            TrayStartOutcome::AlreadyRunning(pid) => {
                println!("xuche-tray is already running (pid={pid})");
            }
            TrayStartOutcome::Started(pid) => {
                println!("started xuche-tray (pid={pid})");
            }
            TrayStartOutcome::Skipped(reason) => {
                eprintln!("xuche: warning: skipping xuche-tray ({reason})");
            }
        }
    }

    ExitCode::SUCCESS
}

fn is_gnome_desktop() -> bool {
    env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .to_ascii_lowercase()
        .contains("gnome")
}

fn run_stop(socket_dir: &Path) -> ExitCode {
    match stop_all(socket_dir) {
        Ok(report) => {
            if let Some(pid) = report.stopped_tray {
                println!("stopped xuche-tray (pid={pid})");
            }
            for (kind, pid) in &report.stopped_frontends {
                println!("stopped frontend '{}' (pid={pid})", kind.as_str());
            }
            if report.daemon_stopped {
                println!("stopped xuche-daemon");
            } else if report.stopped_frontends.is_empty() && report.stopped_tray.is_none() {
                println!("xuche-daemon is not running");
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("xuche: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_watch(socket_dir: &Path) -> ExitCode {
    let subscriber = match OutputSubscriber::connect_in_dir(socket_dir) {
        Ok(sub) => sub,
        Err(err) => {
            eprintln!(
                "xuche watch: failed to connect to {}: {err}",
                socket_dir.display()
            );
            return ExitCode::FAILURE;
        }
    };

    let mut stdout = io::stdout().lock();
    for item in subscriber {
        match item {
            Ok(event) => {
                if writeln!(stdout, "{}", format_event(&event)).is_err() || stdout.flush().is_err()
                {
                    break;
                }
            }
            Err(err) => {
                eprintln!("xuche watch: read error: {err}");
                return ExitCode::FAILURE;
            }
        }
    }
    ExitCode::SUCCESS
}

fn format_event(event: &OutputEvent) -> String {
    match event {
        OutputEvent::ModeChanged { mode } => {
            let label = match mode {
                InputMode::Latin => "latin",
                InputMode::Hangul => "hangul",
            };
            format!("[mode] {label}")
        }
        OutputEvent::PreeditChanged { text } => format!("[preedit] {text:?}"),
        OutputEvent::CandidatesChanged {
            items,
            selected,
            visible,
        } => format!("[candidates] visible={visible} selected={selected} items={items:?}"),
        OutputEvent::CursorRectChanged { x, y, w, h } => {
            format!("[cursor] x={x} y={y} w={w} h={h}")
        }
        OutputEvent::FocusChanged { active } => format!("[focus] active={active}"),
    }
}

fn main() -> ExitCode {
    let parsed = match parse_args(env::args().skip(1)) {
        Ok(p) => p,
        Err(msg) => {
            eprintln!("xuche: {msg}");
            return ExitCode::FAILURE;
        }
    };

    let socket_dir = &parsed.global.socket_dir;
    let config_path = parsed.global.config_path.as_deref();

    match parsed.command {
        CommandKind::Help => {
            print_help();
            ExitCode::SUCCESS
        }
        CommandKind::Version => {
            println!("xuche {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        CommandKind::Start {
            foreground,
            log_path,
            activate_ibus,
            frontends,
            tray,
        } => run_start(
            socket_dir,
            config_path,
            foreground,
            log_path.as_deref(),
            activate_ibus,
            &frontends,
            tray,
        ),
        CommandKind::Stop => run_stop(socket_dir),
        CommandKind::Restart {
            log_path,
            activate_ibus,
            frontends,
            tray,
        } => {
            let target_frontends = if frontends.is_empty() {
                running_frontends(socket_dir)
                    .into_iter()
                    .map(|(k, _)| k)
                    .collect()
            } else {
                frontends
            };
            let target_tray = tray.unwrap_or_else(|| running_tray(socket_dir).is_some());
            if run_stop(socket_dir) != ExitCode::SUCCESS {
                return ExitCode::FAILURE;
            }
            run_start(
                socket_dir,
                config_path,
                false,
                log_path.as_deref(),
                activate_ibus,
                &target_frontends,
                Some(target_tray),
            )
        }
        CommandKind::Status { json } => match query_status(socket_dir) {
            Ok(status) => {
                print_status(&status, socket_dir, json);
                ExitCode::SUCCESS
            }
            Err(_) => {
                if json {
                    println!(r#"{{"status":"stopped"}}"#);
                } else {
                    println!("status: stopped");
                }
                // LSB/systemd convention: exit 3 when service is stopped.
                ExitCode::from(3)
            }
        },
        CommandKind::Reload => match reload_config(socket_dir) {
            Ok(status) => {
                println!(
                    "reloaded config (layout={}, flexible_compose_order={}, compose_choseong_ssang={}, config={})",
                    status.layout,
                    status.flexible_compose_order,
                    status.compose_choseong_ssang,
                    status.config_path.as_deref().unwrap_or("<defaults>")
                );
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("xuche reload: {err}");
                ExitCode::FAILURE
            }
        },
        CommandKind::Check => run_check(socket_dir, config_path),
        CommandKind::Watch => run_watch(socket_dir),
        CommandKind::Settings => run_settings(socket_dir, config_path),
    }
}

fn run_settings(socket_dir: &Path, config_path: Option<&Path>) -> ExitCode {
    let bin = find_settings_binary();
    let mut cmd = Command::new(&bin);
    cmd.arg("--socket-dir").arg(socket_dir);
    if let Some(path) = config_path {
        cmd.arg("--config").arg(path);
    }
    match cmd.status() {
        Ok(status) => ExitCode::from(u8::try_from(status.code().unwrap_or(1)).unwrap_or(1)),
        Err(err) => {
            eprintln!("xuche settings: failed to launch {}: {err}", bin.display());
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<ParsedArgs, String> {
        parse_args(args.iter().map(|s| s.to_string()))
    }

    #[test]
    fn parses_global_and_start_options_in_any_order() {
        let parsed = parse(&[
            "start",
            "--socket-dir",
            "/tmp/s",
            "--config",
            "/tmp/c.toml",
            "--activate-ibus",
            "--frontend",
            "wayland,xim",
            "--frontend",
            "wayland",
        ])
        .expect("parse start");

        assert_eq!(parsed.global.socket_dir, PathBuf::from("/tmp/s"));
        assert_eq!(
            parsed.global.config_path,
            Some(PathBuf::from("/tmp/c.toml"))
        );
        assert_eq!(
            parsed.command,
            CommandKind::Start {
                foreground: false,
                log_path: None,
                activate_ibus: true,
                frontends: vec![FrontendKind::Wayland, FrontendKind::Xim],
                tray: None,
            }
        );
    }

    #[test]
    fn parses_tray_flags_on_start_and_restart() {
        assert_eq!(
            parse(&["start", "--no-tray"])
                .expect("start --no-tray")
                .command,
            CommandKind::Start {
                foreground: false,
                log_path: None,
                activate_ibus: false,
                frontends: Vec::new(),
                tray: Some(false),
            }
        );
        assert_eq!(
            parse(&["start", "--tray"]).expect("start --tray").command,
            CommandKind::Start {
                foreground: false,
                log_path: None,
                activate_ibus: false,
                frontends: Vec::new(),
                tray: Some(true),
            }
        );
        assert_eq!(
            parse(&["restart", "--no-tray"])
                .expect("restart --no-tray")
                .command,
            CommandKind::Restart {
                log_path: None,
                activate_ibus: false,
                frontends: Vec::new(),
                tray: Some(false),
            }
        );
        assert_eq!(
            parse(&["restart", "--tray"])
                .expect("restart --tray")
                .command,
            CommandKind::Restart {
                log_path: None,
                activate_ibus: false,
                frontends: Vec::new(),
                tray: Some(true),
            }
        );
        assert_eq!(
            run_start(
                Path::new("/tmp/xuche-unused"),
                None,
                true,
                None,
                false,
                &[],
                Some(true),
            ),
            ExitCode::FAILURE
        );
    }

    #[test]
    fn parses_all_subcommands_and_rejects_unknown_frontend() {
        assert!(matches!(
            parse(&["reload"]).expect("reload").command,
            CommandKind::Reload
        ));
        assert!(matches!(
            parse(&["check"]).expect("check").command,
            CommandKind::Check
        ));
        assert!(matches!(
            parse(&["stop"]).expect("stop").command,
            CommandKind::Stop
        ));
        assert!(matches!(
            parse(&["watch"]).expect("watch").command,
            CommandKind::Watch
        ));
        assert!(matches!(
            parse(&["settings"]).expect("settings").command,
            CommandKind::Settings
        ));
        assert_eq!(
            parse(&["status", "--json"]).expect("status").command,
            CommandKind::Status { json: true }
        );
        assert!(parse(&["start", "--frontend", "bogus"]).is_err());
        assert!(parse(&["unknown"]).is_err());
    }
}
