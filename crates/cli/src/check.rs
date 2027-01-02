//! Environment, config, daemon, and engine smoke diagnostics (`xuche check`).

use std::env;
use std::path::Path;
use std::process::{Command, ExitCode};

use client_sdk::{query_status, InputClient};
use config::{Config, HangulLayout};
use engine::HangulEngine;
use protocol::keycode::*;
use protocol::{InputMode, Modifiers, ProtocolKind};

use crate::process::running_frontends;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    Ok,
    OkWarn,
    Warn,
    Fail,
}

impl Level {
    const fn tag(self) -> &'static str {
        match self {
            Self::Ok => "[OK]  ",
            Self::OkWarn => "[OK - warn]",
            Self::Warn => "[WARN]",
            Self::Fail => "[FAIL]",
        }
    }
}

struct Report {
    failures: usize,
    warnings: usize,
}

impl Report {
    const fn new() -> Self {
        Self {
            failures: 0,
            warnings: 0,
        }
    }

    fn record(&mut self, level: Level, label: &str, detail: &str) {
        match level {
            Level::Ok | Level::OkWarn => {}
            Level::Warn => self.warnings += 1,
            Level::Fail => self.failures += 1,
        }
        println!("{} {:<24} {}", level.tag(), label, detail);
    }
}

pub fn run_check(socket_dir: &Path, config_path: Option<&Path>) -> ExitCode {
    let mut report = Report::new();

    // 1. Config file check
    let loaded_cfg = match config_path {
        Some(path) if path.exists() => match Config::load_from_path(path) {
            Ok(cfg) => {
                report.record(
                    Level::Ok,
                    "Config file",
                    &format!(
                        "{} (layout={}, flexible_compose_order={}, mode_scope={})",
                        path.display(),
                        cfg.layout.as_str(),
                        cfg.flexible_compose_order,
                        cfg.mode_scope.as_str()
                    ),
                );
                Some(cfg)
            }
            Err(err) => {
                report.record(
                    Level::Fail,
                    "Config file",
                    &format!("{} ({err})", path.display()),
                );
                None
            }
        },
        Some(path) => {
            let cfg = Config::default();
            report.record(
                Level::Ok,
                "Config file",
                &format!(
                    "not found at {}; using defaults (layout={})",
                    path.display(),
                    cfg.layout.as_str()
                ),
            );
            Some(cfg)
        }
        None => {
            let cfg = Config::default();
            report.record(
                Level::Ok,
                "Config file",
                &format!("using built-in defaults (layout={})", cfg.layout.as_str()),
            );
            Some(cfg)
        }
    };

    // 2. Daemon connectivity + config sync check
    let daemon_status = match query_status(socket_dir) {
        Ok(status) => {
            report.record(
                Level::Ok,
                "Daemon",
                &format!(
                    "running (pid={}, layout={}, mode={:?}, contexts={})",
                    status.pid, status.layout, status.mode, status.active_contexts
                ),
            );
            if let Some(ref cfg) = loaded_cfg {
                if status.layout != cfg.layout.as_str()
                    || status.flexible_compose_order != cfg.flexible_compose_order
                {
                    report.record(
                        Level::Warn,
                        "Config sync",
                        &format!(
                            "daemon uses layout={} (flexible={}), disk has layout={} (flexible={}) -> run `xuche reload`",
                            status.layout,
                            status.flexible_compose_order,
                            cfg.layout.as_str(),
                            cfg.flexible_compose_order
                        ),
                    );
                }
            }
            Some(status)
        }
        Err(_) => {
            report.record(
                Level::Warn,
                "Daemon",
                &format!("stopped ({}) -> run `xuche start`", socket_dir.display()),
            );
            None
        }
    };

    // 3. Engine smoke test (via live daemon if running, otherwise local engine)
    let active_layout = daemon_status
        .as_ref()
        .and_then(|s| parse_layout_str(&s.layout))
        .or_else(|| loaded_cfg.as_ref().map(|c| c.layout))
        .unwrap_or(HangulLayout::Dubeolsik);

    if daemon_status.is_some() {
        match smoke_test_live_daemon(socket_dir, active_layout) {
            Ok(detail) => report.record(Level::Ok, "Engine IPC smoke", &detail),
            Err(err) => report.record(Level::Fail, "Engine IPC smoke", &err),
        }
    } else if let Some(ref cfg) = loaded_cfg {
        match smoke_test_local_engine(cfg.clone()) {
            Ok(detail) => report.record(Level::Ok, "Engine local smoke", &detail),
            Err(err) => report.record(Level::Fail, "Engine local smoke", &err),
        }
    }

    // 4. Locale UTF-8 check
    let lang = env::var("LANG").unwrap_or_default();
    if lang.to_ascii_lowercase().contains("utf-8") || lang.to_ascii_lowercase().contains("utf8") {
        report.record(Level::Ok, "Locale (LANG)", &lang);
    } else {
        report.record(
            Level::Warn,
            "Locale (LANG)",
            &format!("'{lang}' does not look UTF-8"),
        );
    }

    // 5. Desktop / frontend environment check
    let desktop = env::var("XDG_CURRENT_DESKTOP").unwrap_or_else(|_| "unknown".to_string());
    let session = env::var("XDG_SESSION_TYPE").unwrap_or_else(|_| "unknown".to_string());
    report.record(Level::Ok, "Session", &format!("{desktop} ({session})"));

    let managed = running_frontends(socket_dir);
    if !managed.is_empty() {
        let list: Vec<String> = managed
            .iter()
            .map(|(k, pid)| format!("{}(pid={pid})", k.as_str()))
            .collect();
        report.record(Level::Ok, "Managed frontends", &list.join(", "));
    }

    if desktop.to_ascii_lowercase().contains("gnome") {
        check_gnome_ibus(&mut report, &session);
    } else if session.eq_ignore_ascii_case("wayland") {
        check_wayland_im_env(&mut report);
    } else {
        check_x11_im_env(&mut report);
    }

    println!(
        "\nSummary: {} failure(s), {} warning(s)",
        report.failures, report.warnings
    );

    if report.failures > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn parse_layout_str(s: &str) -> Option<HangulLayout> {
    match s {
        "dubeolsik" => Some(HangulLayout::Dubeolsik),
        "sebeolsik_390" => Some(HangulLayout::Sebeolsik390),
        "sebeolsik_final" => Some(HangulLayout::SebeolsikFinal),
        _ => None,
    }
}

fn smoke_keys_for_layout(layout: HangulLayout) -> (&'static [(u32, u32)], &'static str) {
    match layout {
        // `KEY_R + KEY_K + KEY_S` -> `간` (using Dvorak keysyms to also verify evdev invariance)
        HangulLayout::Dubeolsik => (
            &[
                (KEY_R, b'p' as u32),
                (KEY_K, b't' as u32),
                (KEY_S, b'o' as u32),
            ],
            "간",
        ),
        // `KEY_K + KEY_F + KEY_S` -> `간`
        HangulLayout::Sebeolsik390 | HangulLayout::SebeolsikFinal => (
            &[
                (KEY_K, b't' as u32),
                (KEY_F, b'u' as u32),
                (KEY_S, b'o' as u32),
            ],
            "간",
        ),
    }
}

fn smoke_test_live_daemon(socket_dir: &Path, layout: HangulLayout) -> Result<String, String> {
    let mut client = InputClient::with_socket_dir(socket_dir, ProtocolKind::Test);
    client
        .connect()
        .map_err(|err| format!("failed to connect test context: {err}"))?;

    // Probe without toggling global user mode: inspect local engine if daemon is in Latin mode,
    // or verify round-trip response on daemon directly.
    let status = query_status(socket_dir).map_err(|err| format!("status failed: {err}"))?;
    if status.mode == InputMode::Hangul {
        let (keys, expected) = smoke_keys_for_layout(layout);
        for &(kc, sym) in keys {
            let _ = client.key_event(kc, sym, Modifiers::empty(), true);
        }
        let flushed = client.reset();
        let got = flushed.commit.unwrap_or_default();
        if got != expected {
            return Err(format!(
                "layout={} produced '{got}', expected '{expected}'",
                layout.as_str()
            ));
        }
        return Ok(format!(
            "live round-trip ok (layout={}, composed '{expected}')",
            layout.as_str()
        ));
    }

    // Daemon is currently in Latin mode: verify IPC bypass without disturbing the user's mode,
    // and verify composition locally for the daemon's active layout.
    let resp = client.key_event(KEY_R, b'r' as u32, Modifiers::empty(), true);
    if resp.handled {
        return Err("expected Latin bypass in test context".to_string());
    }
    let local_cfg = Config {
        layout,
        ..Config::default()
    };
    smoke_test_local_engine(local_cfg)?;
    Ok(format!(
        "IPC round-trip ok (Latin mode preserved) + layout={} verified",
        layout.as_str()
    ))
}

fn smoke_test_local_engine(cfg: Config) -> Result<String, String> {
    let layout = cfg.layout;
    let mut eng = HangulEngine::with_mode(cfg, InputMode::Hangul);
    let (keys, expected) = smoke_keys_for_layout(layout);
    for &(kc, sym) in keys {
        let resp = eng.process_key(kc, sym, Modifiers::empty(), true);
        if !resp.handled {
            return Err(format!(
                "layout={} failed to handle keycode {kc}",
                layout.as_str()
            ));
        }
    }
    let got = eng.flush().commit.unwrap_or_default();
    if got != expected {
        return Err(format!(
            "layout={} produced '{got}', expected '{expected}'",
            layout.as_str()
        ));
    }
    Ok(format!(
        "local engine ok (layout={}, composed '{expected}')",
        layout.as_str()
    ))
}

fn check_gnome_ibus(report: &mut Report, session: &str) {
    let xml_candidates = [
        Path::new("/usr/share/ibus/component/xuche.xml").to_path_buf(),
        env::var("HOME")
            .map(|h| Path::new(&h).join(".local/share/ibus/component/xuche.xml"))
            .unwrap_or_default(),
    ];
    if let Some(found) = xml_candidates.iter().find(|p| p.is_file()) {
        report.record(
            Level::Ok,
            "IBus component XML",
            &found.display().to_string(),
        );
    } else {
        report.record(
            Level::Warn,
            "IBus component XML",
            "xuche.xml not found in /usr/share/ibus/component or ~/.local/share/ibus/component",
        );
    }

    match Command::new("ibus").arg("engine").output() {
        Ok(out) if out.status.success() => {
            let active = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if active == "xuche" {
                report.record(Level::Ok, "IBus active engine", "xuche");
            } else {
                report.record(
                    Level::Warn,
                    "IBus active engine",
                    &format!(
                        "'{active}' -> run `xuche start --activate-ibus` or `ibus engine xuche`"
                    ),
                );
            }
        }
        Ok(_) | Err(_) => {
            report.record(
                Level::Warn,
                "IBus active engine",
                "`ibus engine` unavailable",
            );
        }
    }

    if session.eq_ignore_ascii_case("wayland") {
        for var in ["GTK_IM_MODULE", "QT_IM_MODULE", "QT_IM_MODULES"] {
            let val = env::var(var).ok();
            if let Some((lvl, msg)) = eval_gnome_wayland_im_env(var, val.as_deref()) {
                report.record(lvl, var, &msg);
            }
        }
    }
}

fn eval_gnome_wayland_im_env(var: &str, val: Option<&str>) -> Option<(Level, String)> {
    let trimmed = val.map(str::trim).filter(|s| !s.is_empty())?;
    if var == "QT_IM_MODULES" {
        let tokens: Vec<&str> = trimmed
            .split(';')
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .collect();
        if tokens.is_empty() {
            return None;
        }
        let all_wayland_or_ibus = tokens
            .iter()
            .all(|t| t.eq_ignore_ascii_case("wayland") || t.eq_ignore_ascii_case("ibus"));
        let has_ibus = tokens.iter().any(|t| t.eq_ignore_ascii_case("ibus"));
        if all_wayland_or_ibus {
            if has_ibus {
                return Some((
                    Level::OkWarn,
                    format!(
                        "'{trimmed}' works via GNOME ibus-daemon, though unset (Wayland text-input) is the recommended default"
                    ),
                ));
            }
            return None;
        }
    } else if trimmed.eq_ignore_ascii_case("ibus") {
        return Some((
            Level::OkWarn,
            "'ibus' works via GNOME ibus-daemon, though unset (Wayland text-input) is the recommended default"
                .to_string(),
        ));
    }

    Some((
        Level::Warn,
        format!(
            "'{trimmed}' is set globally on GNOME Wayland (unset to avoid ibus-daemon split-brain)"
        ),
    ))
}

fn eval_xmodifiers(val: Option<&str>) -> (Level, String) {
    match val.map(str::trim).filter(|s| !s.is_empty()) {
        Some("@im=xuche") => (Level::Ok, "@im=xuche".to_string()),
        Some(other) => (
            Level::Warn,
            format!("'{other}' (expected '@im=xuche' for XIM / XWayland)"),
        ),
        None => (
            Level::Warn,
            "unset (set XMODIFIERS=@im=xuche for XIM / XWayland)".to_string(),
        ),
    }
}

fn eval_wayland_im_module(val: Option<&str>) -> (Level, String) {
    match val.map(str::trim).filter(|s| !s.is_empty()) {
        None => (
            Level::Ok,
            "unset (recommended Wayland text-input default)".to_string(),
        ),
        Some(v) if v.eq_ignore_ascii_case("xuche") => (
            Level::Ok,
            format!("{v} (opt-in direct .so mode)"),
        ),
        Some(other) => (
            Level::Warn,
            format!(
                "'{other}' (foreign IME; unset for Wayland text-input or set 'xuche' for direct .so)"
            ),
        ),
    }
}

fn eval_wayland_qt_im_modules(val: Option<&str>) -> Option<(Level, String)> {
    let trimmed = val.map(str::trim).filter(|s| !s.is_empty())?;
    let tokens: Vec<&str> = trimmed
        .split(';')
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .collect();
    let has_xuche_or_wayland = tokens
        .iter()
        .any(|t| t.eq_ignore_ascii_case("wayland") || t.eq_ignore_ascii_case("xuche"));
    if has_xuche_or_wayland {
        Some((Level::Ok, trimmed.to_string()))
    } else {
        Some((
            Level::Warn,
            format!("'{trimmed}' (foreign IME list; expected 'wayland;xuche;ibus' or 'xuche')"),
        ))
    }
}

fn eval_x11_im_module(var: &str, val: Option<&str>) -> (Level, String) {
    match val.map(str::trim).filter(|s| !s.is_empty()) {
        Some(v) if v.eq_ignore_ascii_case("xuche") => (Level::Ok, v.to_string()),
        Some(other) if var == "QT_IM_MODULES" => {
            let has_xuche = other
                .split(';')
                .any(|t| t.trim().eq_ignore_ascii_case("xuche"));
            if has_xuche {
                (Level::Ok, other.to_string())
            } else {
                (Level::Warn, format!("'{other}' (expected 'xuche' on X11)"))
            }
        }
        Some(other) => (Level::Warn, format!("'{other}' (expected 'xuche' on X11)")),
        None => (Level::Warn, format!("unset (set {var}=xuche on X11)")),
    }
}

fn check_wayland_im_env(report: &mut Report) {
    let xmod = env::var("XMODIFIERS").ok();
    let (lvl, msg) = eval_xmodifiers(xmod.as_deref());
    report.record(lvl, "XMODIFIERS", &msg);

    for var in ["GTK_IM_MODULE", "QT_IM_MODULE"] {
        let val = env::var(var).ok();
        let (lvl, msg) = eval_wayland_im_module(val.as_deref());
        report.record(lvl, var, &msg);
    }

    let qt_modules = env::var("QT_IM_MODULES").ok();
    if let Some((lvl, msg)) = eval_wayland_qt_im_modules(qt_modules.as_deref()) {
        report.record(lvl, "QT_IM_MODULES", &msg);
    }
}

fn check_x11_im_env(report: &mut Report) {
    let xmod = env::var("XMODIFIERS").ok();
    let (lvl, msg) = eval_xmodifiers(xmod.as_deref());
    report.record(lvl, "XMODIFIERS", &msg);

    for var in ["GTK_IM_MODULE", "QT_IM_MODULE", "QT_IM_MODULES"] {
        let val = env::var(var).ok();
        let (lvl, msg) = eval_x11_im_module(var, val.as_deref());
        report.record(lvl, var, &msg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wayland_im_module_accepts_unset_and_xuche_warns_on_foreign() {
        assert_eq!(eval_wayland_im_module(None).0, Level::Ok);
        assert_eq!(eval_wayland_im_module(Some("")).0, Level::Ok);
        assert_eq!(eval_wayland_im_module(Some("xuche")).0, Level::Ok);
        assert_eq!(eval_wayland_im_module(Some("fcitx")).0, Level::Warn);
        assert_eq!(eval_wayland_im_module(Some("ibus")).0, Level::Warn);
        assert_eq!(eval_wayland_im_module(Some("kime")).0, Level::Warn);
    }

    #[test]
    fn wayland_qt_im_modules_handles_fallback_chain() {
        assert!(eval_wayland_qt_im_modules(None).is_none());
        assert_eq!(
            eval_wayland_qt_im_modules(Some("wayland;xuche;ibus"))
                .unwrap()
                .0,
            Level::Ok
        );
        assert_eq!(
            eval_wayland_qt_im_modules(Some("fcitx")).unwrap().0,
            Level::Warn
        );
    }

    #[test]
    fn x11_env_checks_expect_xuche() {
        assert_eq!(eval_xmodifiers(Some("@im=xuche")).0, Level::Ok);
        assert_eq!(eval_xmodifiers(Some("@im=fcitx")).0, Level::Warn);
        assert_eq!(eval_xmodifiers(None).0, Level::Warn);

        assert_eq!(
            eval_x11_im_module("GTK_IM_MODULE", Some("xuche")).0,
            Level::Ok
        );
        assert_eq!(eval_x11_im_module("GTK_IM_MODULE", None).0, Level::Warn);
        assert_eq!(
            eval_x11_im_module("QT_IM_MODULE", Some("kime")).0,
            Level::Warn
        );
        assert_eq!(
            eval_x11_im_module("QT_IM_MODULES", Some("xuche")).0,
            Level::Ok
        );
    }

    #[test]
    fn gnome_wayland_im_env_marks_ibus_as_ok_warn_and_others_as_warn() {
        assert!(eval_gnome_wayland_im_env("GTK_IM_MODULE", None).is_none());
        assert_eq!(
            eval_gnome_wayland_im_env("GTK_IM_MODULE", Some("ibus"))
                .unwrap()
                .0,
            Level::OkWarn
        );
        assert_eq!(
            eval_gnome_wayland_im_env("QT_IM_MODULE", Some("ibus"))
                .unwrap()
                .0,
            Level::OkWarn
        );
        assert_eq!(
            eval_gnome_wayland_im_env("QT_IM_MODULES", Some("ibus"))
                .unwrap()
                .0,
            Level::OkWarn
        );
        assert_eq!(
            eval_gnome_wayland_im_env("QT_IM_MODULES", Some("wayland;ibus"))
                .unwrap()
                .0,
            Level::OkWarn
        );
        assert!(eval_gnome_wayland_im_env("QT_IM_MODULES", Some("wayland")).is_none());
        assert_eq!(
            eval_gnome_wayland_im_env("GTK_IM_MODULE", Some("xuche"))
                .unwrap()
                .0,
            Level::Warn
        );
        assert_eq!(
            eval_gnome_wayland_im_env("QT_IM_MODULES", Some("wayland;xuche"))
                .unwrap()
                .0,
            Level::Warn
        );
    }
}
