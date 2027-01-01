"""Unit, mock-IPC, and real-daemon cross-language E2E tests for `my-ime-settings`."""

from __future__ import annotations

import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest

SETTINGS_DIR = Path(__file__).resolve().parent.parent
REPO_ROOT = SETTINGS_DIR.parent.parent
if str(SETTINGS_DIR) not in sys.path:
    sys.path.insert(0, str(SETTINGS_DIR))

from my_ime_settings.config_io import (  # noqa: E402
    ConfigError,
    KEYSYM_ALT_R,
    KEYSYM_CAPS_LOCK,
    KEYSYM_HANGUL,
    KEYSYM_ISO_LEVEL3_SHIFT,
    KEYSYM_ISO_LEVEL5_SHIFT,
    KEYSYM_MODE_SWITCH,
    KEYSYM_SPACE,
    SettingsConfig,
    gdk_event_to_binding,
    human_label_for_binding,
    is_modifier_keysym,
    load_config_or_default,
    normalize_key_binding,
    parse_key_binding,
    save_config_atomic,
)
from my_ime_settings.ipc import (  # noqa: E402
    IpcError,
    query_status,
    reload_config,
)


class ConfigIoTests(unittest.TestCase):
    def test_defaults_and_roundtrip(self) -> None:
        cfg = SettingsConfig.defaults()
        self.assertEqual(cfg.layout, "dubeolsik")
        self.assertEqual(cfg.mode_scope, "global")
        self.assertEqual(cfg.initial_mode, "latin")
        self.assertEqual(cfg.toggle_keys, ["Hangul", "Alt_R", "Shift+Space"])
        self.assertFalse(cfg.toggle_modifier_on_release)
        self.assertFalse(cfg.flexible_compose_order)
        self.assertFalse(cfg.compose_choseong_ssang)

        raw = cfg.to_toml_str()
        reparsed = SettingsConfig.from_toml_str(raw)
        self.assertEqual(reparsed, cfg)

    def test_layout_and_keybinding_aliases(self) -> None:
        raw = """
layout = "sebeolsik-3-90"
mode_scope = "per_context"
initial_mode = "hangul"
toggle_keys = ["hangul", "AltGr", "control+space", "0xffea"]
toggle_modifier_on_release = true
flexible_compose_order = true
compose_choseong_ssang = true
"""
        cfg = SettingsConfig.from_toml_str(raw)
        self.assertEqual(cfg.layout, "sebeolsik_390")
        self.assertEqual(cfg.mode_scope, "per_context")
        self.assertEqual(cfg.initial_mode, "hangul")
        self.assertEqual(
            cfg.toggle_keys, ["Hangul", "ISO_Level3_Shift", "Ctrl+Space", "Alt_R"]
        )
        self.assertTrue(cfg.toggle_modifier_on_release)
        self.assertTrue(cfg.flexible_compose_order)
        self.assertTrue(cfg.compose_choseong_ssang)

        self.assertEqual(
            SettingsConfig.from_toml_str('layout = "3final"').layout, "sebeolsik_final"
        )

    def test_invalid_toml_and_bindings_rejected(self) -> None:
        with self.assertRaises(ConfigError):
            SettingsConfig.from_toml_str("layout = [broken")
        with self.assertRaises(ConfigError):
            SettingsConfig.from_toml_str('layout = "unknown_layout"')
        with self.assertRaises(ConfigError):
            SettingsConfig.from_toml_str('toggle_keys = ["BogusMod+Space"]')
        with self.assertRaises(ConfigError):
            parse_key_binding("   ")

    def test_gdk_event_translation_and_human_labels(self) -> None:
        # Solo modifier strips its own modifier bit (Alt+Alt_R -> Alt_R, AltGr+ISO_Level3_Shift -> ISO_Level3_Shift).
        self.assertEqual(gdk_event_to_binding(KEYSYM_ALT_R, alt=True), "Alt_R")
        self.assertEqual(
            gdk_event_to_binding(KEYSYM_ISO_LEVEL3_SHIFT, altgr=True),
            "ISO_Level3_Shift",
        )
        self.assertEqual(
            gdk_event_to_binding(KEYSYM_ISO_LEVEL5_SHIFT, level5=True),
            "ISO_Level5_Shift",
        )
        self.assertEqual(
            gdk_event_to_binding(KEYSYM_MODE_SWITCH, altgr=True),
            "Mode_switch",
        )
        self.assertEqual(
            gdk_event_to_binding(KEYSYM_SPACE, altgr=True), "AltGr+Space"
        )
        self.assertEqual(
            gdk_event_to_binding(KEYSYM_SPACE, level5=True), "Level5+Space"
        )
        self.assertTrue(is_modifier_keysym(KEYSYM_ISO_LEVEL3_SHIFT))
        self.assertTrue(is_modifier_keysym(KEYSYM_ISO_LEVEL5_SHIFT))
        self.assertTrue(is_modifier_keysym(KEYSYM_MODE_SWITCH))
        self.assertEqual(gdk_event_to_binding(KEYSYM_HANGUL), "Hangul")
        self.assertEqual(
            gdk_event_to_binding(KEYSYM_SPACE, shift=True), "Shift+Space"
        )
        self.assertEqual(
            gdk_event_to_binding(KEYSYM_SPACE, ctrl=True, shift=True),
            "Ctrl+Shift+Space",
        )
        self.assertIsNone(gdk_event_to_binding(KEYSYM_CAPS_LOCK))
        self.assertEqual(normalize_key_binding("shift+ctrl+space"), "Ctrl+Shift+Space")
        self.assertEqual(normalize_key_binding("altgr+space"), "AltGr+Space")
        self.assertEqual(normalize_key_binding("level5+space"), "Level5+Space")
        self.assertEqual(human_label_for_binding("Shift+Space"), "Shift + Space")
        self.assertEqual(human_label_for_binding("Alt_R"), "Right Alt (한/영)")
        self.assertEqual(human_label_for_binding("ISO_Level5_Shift"), "Level 5 Shift")

    def test_load_missing_and_atomic_save(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            cfg_path = Path(td) / "nested" / "my-ime" / "config.toml"
            self.assertEqual(load_config_or_default(cfg_path), SettingsConfig.defaults())

            updated = SettingsConfig(
                layout="sebeolsik_final",
                mode_scope="per_context",
                initial_mode="hangul",
                toggle_keys=["Hangul", "Ctrl+Space"],
                toggle_modifier_on_release=True,
                flexible_compose_order=True,
            )
            save_config_atomic(cfg_path, updated)
            self.assertTrue(cfg_path.is_file())
            self.assertEqual(load_config_or_default(cfg_path), updated)


class MockIpcTests(unittest.TestCase):
    def test_stopped_daemon_returns_none(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sock_dir = Path(td)
            self.assertIsNone(query_status(sock_dir))
            self.assertIsNone(reload_config(sock_dir))

    def test_mock_status_reload_and_error(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sock_dir = Path(td)
            sock_path = sock_dir / "input.sock"
            responses = [
                {
                    "type": "status",
                    "pid": 1234,
                    "layout": "dubeolsik",
                    "mode": "latin",
                    "mode_scope": "global",
                    "flexible_compose_order": False,
                    "active_contexts": 2,
                    "config_path": "/tmp/config.toml",
                },
                {
                    "type": "status",
                    "pid": 1234,
                    "layout": "sebeolsik_390",
                    "mode": "hangul",
                    "mode_scope": "per_context",
                    "flexible_compose_order": True,
                    "active_contexts": 2,
                    "config_path": "/tmp/config.toml",
                },
                {"type": "error", "message": "broken TOML"},
            ]

            def server_thread() -> None:
                with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as srv:
                    srv.bind(str(sock_path))
                    srv.listen(4)
                    for reply in responses:
                        conn, _ = srv.accept()
                        with conn:
                            _ = conn.recv(4096)
                            conn.sendall((json.dumps(reply) + "\n").encode("utf-8"))

            t = threading.Thread(target=server_thread, daemon=True)
            t.start()
            # Wait briefly for socket bind
            deadline = time.monotonic() + 1.0
            while not sock_path.exists() and time.monotonic() < deadline:
                time.sleep(0.01)

            st = query_status(sock_dir)
            self.assertIsNotNone(st)
            assert st is not None
            self.assertEqual(st.pid, 1234)
            self.assertEqual(st.layout, "dubeolsik")
            self.assertEqual(st.active_contexts, 2)

            st2 = reload_config(sock_dir)
            self.assertIsNotNone(st2)
            assert st2 is not None
            self.assertEqual(st2.layout, "sebeolsik_390")
            self.assertTrue(st2.flexible_compose_order)

            with self.assertRaises(IpcError):
                reload_config(sock_dir)
            t.join(timeout=1.0)


class CrossLanguageDaemonE2eTests(unittest.TestCase):
    """Verifies Python `config_io` + `ipc` interoperate with the real Rust daemon."""

    def _find_daemon_binary(self) -> Path | None:
        for profile in ("release", "debug"):
            candidate = REPO_ROOT / "target" / profile / "my-ime-daemon"
            if candidate.is_file() and os.access(candidate, os.X_OK):
                return candidate
        return None

    def test_python_save_and_reload_against_real_rust_daemon(self) -> None:
        daemon_bin = self._find_daemon_binary()
        if daemon_bin is None:
            self.skipTest("my-ime-daemon binary not built yet")

        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            sock_dir = root / "sock"
            sock_dir.mkdir()
            cfg_path = root / "config.toml"

            initial = SettingsConfig.defaults()
            save_config_atomic(cfg_path, initial)

            env = os.environ.copy()
            env["MY_IME_SOCKET_DIR"] = str(sock_dir)
            proc = subprocess.Popen(
                [str(daemon_bin), "--config", str(cfg_path)],
                env=env,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.PIPE,
            )
            try:
                status = None
                deadline = time.monotonic() + 3.0
                while time.monotonic() < deadline:
                    status = query_status(sock_dir)
                    if status is not None:
                        break
                    time.sleep(0.02)
                self.assertIsNotNone(status, "daemon failed to become ready")
                assert status is not None
                self.assertEqual(status.layout, "dubeolsik")
                self.assertFalse(status.flexible_compose_order)
                self.assertFalse(status.compose_choseong_ssang)

                # Save updated config from Python settings and live-reload Rust daemon
                updated = SettingsConfig(
                    layout="sebeolsik_390",
                    mode_scope="per_context",
                    initial_mode="hangul",
                    toggle_keys=[
                        "Hangul",
                        "ISO_Level3_Shift",
                        "ISO_Level5_Shift",
                        "AltGr+Space",
                        "Ctrl+Space",
                    ],
                    toggle_modifier_on_release=True,
                    flexible_compose_order=True,
                    compose_choseong_ssang=True,
                )
                save_config_atomic(cfg_path, updated)

                reloaded = reload_config(sock_dir)
                self.assertIsNotNone(reloaded)
                assert reloaded is not None
                self.assertEqual(reloaded.layout, "sebeolsik_390")
                self.assertEqual(reloaded.mode_scope, "per_context")
                self.assertTrue(reloaded.flexible_compose_order)
                self.assertTrue(reloaded.compose_choseong_ssang)
            finally:
                proc.terminate()
                try:
                    proc.wait(timeout=2.0)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=2.0)
                if proc.stderr is not None:
                    proc.stderr.close()


class GtkModuleImportTests(unittest.TestCase):
    def test_app_and_dialog_modules_import_and_parse_args(self) -> None:
        from my_ime_settings.app import (  # noqa: PLC0415
            format_xkb_layout_label,
            is_gnome_wayland_session,
            parse_cli_args,
            parse_gsettings_xkb_layout,
            parse_localectl_xkb_layout,
        )
        from my_ime_settings.key_dialog import KeyCaptureDialog  # noqa: PLC0415

        self.assertIsNotNone(KeyCaptureDialog)
        self.assertEqual(
            parse_gsettings_xkb_layout("[('xkb', 'gb'), ('ibus', 'my-ime')]"),
            "gb",
        )
        self.assertEqual(
            parse_gsettings_xkb_layout("[('xkb', 'us+intl'), ('ibus', 'my-ime')]"),
            "us+intl",
        )
        self.assertIsNone(parse_gsettings_xkb_layout("[('ibus', 'my-ime')]"))
        self.assertEqual(
            parse_localectl_xkb_layout(
                "   System Locale: LANG=en_US.UTF-8\n"
                "      X11 Layout: gb,us\n"
                "     X11 Variant: extd,\n"
            ),
            "gb+extd",
        )
        self.assertEqual(format_xkb_layout_label("gb"), "English (UK) (gb)")
        self.assertEqual(
            format_xkb_layout_label("us+colemak"),
            "English (US, Colemak) (us+colemak)",
        )
        self.assertEqual(format_xkb_layout_label("se"), "se")
        ns, extra = parse_cli_args(
            ["my-ime-settings", "--config", "/tmp/a.toml", "--socket-dir", "/tmp/s", "--gapplication-service"]
        )
        self.assertEqual(ns.config, Path("/tmp/a.toml"))
        self.assertEqual(ns.socket_dir, Path("/tmp/s"))
        self.assertEqual(extra, ["--gapplication-service"])

        self.assertTrue(
            is_gnome_wayland_session(
                {"XDG_SESSION_TYPE": "wayland", "XDG_CURRENT_DESKTOP": "GNOME"}
            )
        )
        self.assertTrue(
            is_gnome_wayland_session(
                {"WAYLAND_DISPLAY": "wayland-0", "XDG_CURRENT_DESKTOP": "ubuntu:GNOME"}
            )
        )
        self.assertFalse(
            is_gnome_wayland_session(
                {"XDG_SESSION_TYPE": "x11", "XDG_CURRENT_DESKTOP": "GNOME"}
            )
        )
        self.assertFalse(
            is_gnome_wayland_session(
                {"XDG_SESSION_TYPE": "wayland", "XDG_CURRENT_DESKTOP": "KDE"}
            )
        )


if __name__ == "__main__":
    unittest.main()
