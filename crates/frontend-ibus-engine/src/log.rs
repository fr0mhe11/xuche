//! Lightweight logger controlled by `MY_IME_LOG` (default `/tmp/my-ime-ibus-engine.log` or `stderr`)
//! and `MY_IME_DEBUG` (`1`/`true`/`yes`/`debug` enables key/signal trace logging).

use std::env;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

const DEFAULT_LOG_PATH: &str = "/tmp/my-ime-ibus-engine.log";

enum LogSink {
    File(File),
    Stderr,
}

static SINK: OnceLock<Mutex<LogSink>> = OnceLock::new();
static DEBUG_ENABLED: OnceLock<bool> = OnceLock::new();
static START_TIME: OnceLock<Instant> = OnceLock::new();

fn parse_debug_flag(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "debug"
    )
}

pub fn is_debug_enabled() -> bool {
    *DEBUG_ENABLED.get_or_init(|| {
        env::var("MY_IME_DEBUG")
            .ok()
            .is_some_and(|val| parse_debug_flag(&val))
    })
}

fn elapsed_ms() -> u128 {
    START_TIME.get_or_init(Instant::now).elapsed().as_millis()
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
                    "my-ime-ibus-engine: cannot open log file {target} ({err}), falling back to stderr"
                );
                Mutex::new(LogSink::Stderr)
            }
        }
    })
}

pub fn write_log(level: &str, args: std::fmt::Arguments<'_>) {
    let show_ms = level == "DEBUG" || is_debug_enabled();
    if let Ok(mut guard) = sink().lock() {
        match *guard {
            LogSink::File(ref mut file) => {
                if show_ms {
                    let _ = writeln!(file, "[+{}ms][{level}] {args}", elapsed_ms());
                } else {
                    let _ = writeln!(file, "[{level}] {args}");
                }
                let _ = file.flush();
            }
            LogSink::Stderr => {
                if show_ms {
                    let _ = writeln!(io::stderr(), "[+{}ms][{level}] {args}", elapsed_ms());
                } else {
                    let _ = writeln!(io::stderr(), "[{level}] {args}");
                }
            }
        }
    }
}

macro_rules! log_debug {
    ($($arg:tt)*) => {
        if $crate::log::is_debug_enabled() {
            $crate::log::write_log("DEBUG", format_args!($($arg)*));
        }
    };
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

pub(crate) use {log_debug, log_error, log_info, log_warn};

#[cfg(test)]
mod tests {
    use super::parse_debug_flag;

    #[test]
    fn parse_debug_flag_accepts_truthy_values_only() {
        assert!(parse_debug_flag("1"));
        assert!(parse_debug_flag("true"));
        assert!(parse_debug_flag("YES"));
        assert!(parse_debug_flag(" debug "));
        assert!(!parse_debug_flag(""));
        assert!(!parse_debug_flag("0"));
        assert!(!parse_debug_flag("false"));
    }
}
