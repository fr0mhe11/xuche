//! Lightweight logger controlled by `MY_IME_LOG` (default `/tmp/my-ime-ibus-engine.log` or `stderr`).

use std::env;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::sync::{Mutex, OnceLock};

const DEFAULT_LOG_PATH: &str = "/tmp/my-ime-ibus-engine.log";

enum LogSink {
    File(File),
    Stderr,
}

static SINK: OnceLock<Mutex<LogSink>> = OnceLock::new();

fn sink() -> &'static Mutex<LogSink> {
    SINK.get_or_init(|| {
        let target = env::var("MY_IME_LOG").unwrap_or_else(|_| DEFAULT_LOG_PATH.to_string());
        if target.is_empty() || target.eq_ignore_ascii_case("stderr") {
            return Mutex::new(LogSink::Stderr);
        }
        match OpenOptions::new().create(true).append(true).open(&target) {
            Ok(file) => Mutex::new(LogSink::File(file)),
            Err(err) => {
                let _ = writeln!(
                    io::stderr(),
                    "my-ime-ibus-engine: cannot open log file {target} ({err}), falling back to stderr"
                );
                Mutex::new(LogSink::Stderr)
            }
        }
    })
}

pub fn write_log(level: &str, args: std::fmt::Arguments<'_>) {
    if let Ok(mut guard) = sink().lock() {
        match *guard {
            LogSink::File(ref mut file) => {
                let _ = writeln!(file, "[{level}] {args}");
                let _ = file.flush();
            }
            LogSink::Stderr => {
                let _ = writeln!(io::stderr(), "[{level}] {args}");
            }
        }
    }
}

macro_rules! log_info {
    ($($arg:tt)*) => {
        $crate::log::write_log("INFO", format_args!($($arg)*))
    };
}

macro_rules! log_warn {
    ($($arg:tt)*) => {
        $crate::log::write_log("WARN", format_args!($($arg)*))
    };
}

macro_rules! log_error {
    ($($arg:tt)*) => {
        $crate::log::write_log("ERROR", format_args!($($arg)*))
    };
}

pub(crate) use {log_error, log_info, log_warn};
