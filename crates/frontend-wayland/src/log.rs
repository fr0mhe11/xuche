//! Lightweight logger controlled by `MY_IME_LOG` (default `/tmp/my-ime-wayland.log` or `stderr`).

use std::env;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

const DEFAULT_LOG_PATH: &str = "/tmp/my-ime-wayland.log";

enum LogSink {
    File(File),
    Stderr,
}

static SINK: OnceLock<Mutex<LogSink>> = OnceLock::new();
static DEBUG_ENABLED: OnceLock<bool> = OnceLock::new();
static START: OnceLock<Instant> = OnceLock::new();

/// Returns `true` when `MY_IME_DEBUG` is enabled (`1`, `true`, `yes`, or `debug`).
pub fn debug_enabled() -> bool {
    *DEBUG_ENABLED.get_or_init(|| {
        env::var("MY_IME_DEBUG")
            .ok()
            .as_deref()
            .map(str::trim)
            .is_some_and(|v| {
                v == "1"
                    || v.eq_ignore_ascii_case("true")
                    || v.eq_ignore_ascii_case("yes")
                    || v.eq_ignore_ascii_case("debug")
            })
    })
}

pub fn elapsed_ms() -> u128 {
    START.get_or_init(Instant::now).elapsed().as_millis()
}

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
                    "my-ime-wayland: cannot open log file {target} ({err}), falling back to stderr"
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

macro_rules! log_debug {
    ($($arg:tt)*) => {
        if $crate::log::debug_enabled() {
            $crate::log::write_log(
                "DEBUG",
                format_args!("+{}ms {}", $crate::log::elapsed_ms(), format_args!($($arg)*)),
            )
        }
    };
}

pub(crate) use {log_debug, log_error, log_info, log_warn};
