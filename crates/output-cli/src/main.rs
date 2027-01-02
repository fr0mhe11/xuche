//! Terminal subscriber debugging binary consuming `events.sock` via `client-sdk`.

use std::env;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use client_sdk::OutputSubscriber;
use protocol::paths::default_socket_dir;
use protocol::{InputMode, OutputEvent};

fn parse_socket_dir() -> Result<PathBuf, String> {
    let mut socket_dir = default_socket_dir();
    let mut args = env::args().skip(1);

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--socket-dir" => {
                let val = args
                    .next()
                    .ok_or_else(|| "--socket-dir requires a path argument".to_string())?;
                socket_dir = PathBuf::from(val);
            }
            "--help" | "-h" => {
                println!("Usage: xuche-output-cli [--socket-dir <DIR>]");
                std::process::exit(0);
            }
            other => {
                return Err(format!("unknown argument: {other}"));
            }
        }
    }

    Ok(socket_dir)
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
    let socket_dir = match parse_socket_dir() {
        Ok(dir) => dir,
        Err(msg) => {
            eprintln!("xuche-output-cli: {msg}");
            return ExitCode::FAILURE;
        }
    };

    let subscriber = match OutputSubscriber::connect_in_dir(&socket_dir) {
        Ok(sub) => sub,
        Err(err) => {
            eprintln!(
                "xuche-output-cli: failed to connect to {}: {err}",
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
                eprintln!("xuche-output-cli: read error: {err}");
                return ExitCode::FAILURE;
            }
        }
    }

    ExitCode::SUCCESS
}
