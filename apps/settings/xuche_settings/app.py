"""GTK4 + Libadwaita Preferences UI for `xuche`."""

from __future__ import annotations

import argparse
from collections.abc import Mapping
from copy import deepcopy
import os
from pathlib import Path
import re
import subprocess
import threading
from typing import Optional

import gi

gi.require_version("Gtk", "4.0")
gi.require_version("Adw", "1")
from gi.repository import Adw, Gio, GLib, Gtk, Pango  # noqa: E402

from . import APP_ID, VERSION  # noqa: E402
from .config_io import (  # noqa: E402
    ConfigError,
    INITIAL_MODE_CHOICES,
    LAYOUT_CHOICES,
    MODE_SCOPE_CHOICES,
    SettingsConfig,
    human_label_for_binding,
    load_config_or_default,
    save_config_atomic,
)
from .ipc import (  # noqa: E402
    DaemonStatus,
    IpcError,
    default_config_path,
    default_socket_dir,
    query_status,
    reload_config,
    run_cli_action,
)
from .key_dialog import KeyCaptureDialog  # noqa: E402


_KNOWN_XKB_LABELS: dict[str, str] = {
    "us": "English (US)",
    "us+intl": "English (US, Intl)",
    "us+altgr-intl": "English (US, AltGr Intl)",
    "us+dvorak": "English (US, Dvorak)",
    "us+dvp": "English (US, Programmer Dvorak)",
    "us+colemak": "English (US, Colemak)",
    "us+workman": "English (US, Workman)",
    "gb": "English (UK)",
    "gb+extd": "English (UK, Extended)",
    "ie": "English (Ireland)",
    "ca": "English / French (Canada)",
    "de": "German (QWERTZ)",
    "fr": "French (AZERTY)",
}

_GSETTINGS_XKB_RE = re.compile(r"\('xkb',\s*'([^']+)'\)")


def format_xkb_layout_label(spec: str) -> str:
    """Formats an XKB layout spec (e.g. `gb`, `us+intl`) for human display."""
    cleaned = spec.strip()
    if not cleaned:
        return "System Default"
    friendly = _KNOWN_XKB_LABELS.get(cleaned)
    if friendly:
        return f"{friendly} ({cleaned})"
    return cleaned


def parse_gsettings_xkb_layout(output: str) -> Optional[str]:
    """Extracts the first XKB layout spec from `gsettings get org.gnome.desktop.input-sources sources`."""
    match = _GSETTINGS_XKB_RE.search(output)
    if match:
        return match.group(1).strip() or None
    return None


def parse_localectl_xkb_layout(output: str) -> Optional[str]:
    """Extracts `layout[+variant]` from `localectl status` output."""
    layout: Optional[str] = None
    variant: Optional[str] = None
    for line in output.splitlines():
        stripped = line.strip()
        if stripped.startswith("X11 Layout:"):
            raw = stripped.split(":", 1)[1].strip().split(",")[0].strip()
            if raw and raw != "(unset)":
                layout = raw
        elif stripped.startswith("X11 Variant:"):
            raw = stripped.split(":", 1)[1].strip().split(",")[0].strip()
            if raw and raw != "(unset)":
                variant = raw
    if not layout:
        return None
    return f"{layout}+{variant}" if variant else layout


def detect_os_latin_layout() -> str:
    """Best-effort detection of the active OS/DE XKB Latin keyboard layout."""
    for cmd, parser in (
        (
            ["gsettings", "get", "org.gnome.desktop.input-sources", "sources"],
            parse_gsettings_xkb_layout,
        ),
        (["localectl", "status"], parse_localectl_xkb_layout),
    ):
        try:
            proc = subprocess.run(
                cmd,
                capture_output=True,
                text=True,
                timeout=0.5,
                check=False,
            )
        except (OSError, subprocess.SubprocessError):
            continue
        if proc.returncode == 0 and proc.stdout:
            spec = parser(proc.stdout)
            if spec:
                return format_xkb_layout_label(spec)
    return "System Default"


def is_gnome_wayland_session(env: Optional[Mapping[str, str]] = None) -> bool:
    """Returns True when running inside a GNOME Wayland session."""
    source = os.environ if env is None else env
    session_type = source.get("XDG_SESSION_TYPE", "").strip().lower()
    is_wayland = session_type == "wayland" or (
        not session_type and bool(source.get("WAYLAND_DISPLAY", "").strip())
    )
    if not is_wayland:
        return False

    desktops = [
        tok.strip().lower()
        for tok in source.get("XDG_CURRENT_DESKTOP", "").split(":")
        if tok.strip()
    ]
    session_desktop = source.get("XDG_SESSION_DESKTOP", "").strip().lower()
    return any("gnome" in tok for tok in desktops) or "gnome" in session_desktop


def _make_no_ellipsize_factory() -> Gtk.SignalListItemFactory:
    """ListItemFactory for `Adw.ComboRow` that never truncates text with `...`."""
    factory = Gtk.SignalListItemFactory()

    def on_setup(_factory: Gtk.SignalListItemFactory, list_item: Gtk.ListItem) -> None:
        label = Gtk.Label()
        label.set_xalign(0.0)
        label.set_ellipsize(Pango.EllipsizeMode.NONE)
        list_item.set_child(label)

    def on_bind(_factory: Gtk.SignalListItemFactory, list_item: Gtk.ListItem) -> None:
        label = list_item.get_child()
        item = list_item.get_item()
        if isinstance(label, Gtk.Label) and isinstance(item, Gtk.StringObject):
            label.set_text(item.get_string())

    factory.connect("setup", on_setup)
    factory.connect("bind", on_bind)
    return factory


class SettingsWindow(Adw.ApplicationWindow):
    """Main settings window with explicit Apply/Revert bar and full non-ellipsized labels."""

    def __init__(
        self,
        app: Adw.Application,
        config_path: Path,
        socket_dir: Path,
        script_path: Optional[Path] = None,
    ) -> None:
        super().__init__(application=app, title="Xuche Settings")
        self.set_icon_name(APP_ID)
        self.set_default_size(680, 740)
        self.set_size_request(520, 520)

        self._config_path = config_path
        self._socket_dir = socket_dir
        self._script_path = script_path
        self._saved_config = SettingsConfig.defaults()
        self._config = SettingsConfig.defaults()
        self._config_had_parse_error = False
        self._is_gnome_wayland = is_gnome_wayland_session()
        self._updating_ui = False
        self._busy_action = False
        self._allow_close = False
        self._toggle_rows: list[Gtk.Widget] = []

        self._toast_overlay = Adw.ToastOverlay()
        toolbar_view = Adw.ToolbarView()

        # Header bar + primary menu
        header = Adw.HeaderBar()
        menu = Gio.Menu()
        menu.append("Reset to Defaults…", "win.reset-defaults")
        menu.append("Open Config Folder", "win.open-config-dir")
        menu.append("About Xuche", "win.about")

        menu_btn = Gtk.MenuButton()
        menu_btn.set_icon_name("open-menu-symbolic")
        menu_btn.set_tooltip_text("Main Menu")
        menu_btn.set_menu_model(menu)
        header.pack_end(menu_btn)
        toolbar_view.add_top_bar(header)

        # Corrupt-config warning banner (hidden unless load_config_or_default fails)
        self._error_banner = Adw.Banner()
        self._error_banner.set_button_label("Load Defaults")
        self._error_banner.set_revealed(False)
        self._error_banner.connect("button-clicked", lambda *_: self._confirm_reset())
        toolbar_view.add_top_bar(self._error_banner)

        # Roomy scrollable container (760px clamp avoids narrow Adwaita text truncation)
        groups_box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=24)
        groups_box.set_margin_top(20)
        groups_box.set_margin_bottom(24)
        groups_box.set_margin_start(20)
        groups_box.set_margin_end(20)

        self._build_daemon_group(groups_box)
        self._build_layout_group(groups_box)
        self._build_mode_group(groups_box)
        self._build_toggle_keys_group(groups_box)

        clamp = Adw.Clamp()
        clamp.set_maximum_size(760)
        clamp.set_tightening_threshold(620)
        clamp.set_child(groups_box)

        scrolled = Gtk.ScrolledWindow()
        scrolled.set_policy(Gtk.PolicyType.NEVER, Gtk.PolicyType.AUTOMATIC)
        scrolled.set_child(clamp)
        toolbar_view.set_content(scrolled)

        # Explicit bottom action bar with dirty state, Revert, and Apply
        toolbar_view.add_bottom_bar(self._build_bottom_bar())

        self._toast_overlay.set_child(toolbar_view)
        self.set_content(self._toast_overlay)

        self._install_actions(app)
        self._load_initial_config()
        self._refresh_daemon_status()

        self.connect("notify::is-active", self._on_window_active_changed)
        self.connect("close-request", self._on_close_request)

    def _build_bottom_bar(self) -> Gtk.Widget:
        outer = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=0)
        outer.append(Gtk.Separator(orientation=Gtk.Orientation.HORIZONTAL))

        bar = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=12)
        bar.set_margin_top(12)
        bar.set_margin_bottom(12)
        bar.set_margin_start(20)
        bar.set_margin_end(20)

        self._dirty_label = Gtk.Label(label="All changes applied")
        self._dirty_label.set_xalign(0.0)
        self._dirty_label.set_hexpand(True)
        self._dirty_label.add_css_class("dim-label")
        bar.append(self._dirty_label)

        self._revert_btn = Gtk.Button(label="Revert")
        self._revert_btn.set_sensitive(False)
        self._revert_btn.connect("clicked", lambda *_: self._revert_changes())
        bar.append(self._revert_btn)

        self._apply_btn = Gtk.Button(label="Apply")
        self._apply_btn.add_css_class("suggested-action")
        self._apply_btn.set_sensitive(False)
        self._apply_btn.set_tooltip_text("Save config.toml and reload daemon (Ctrl+S)")
        self._apply_btn.connect("clicked", lambda *_: self._apply_changes())
        bar.append(self._apply_btn)

        outer.append(bar)
        return outer

    def _install_actions(self, app: Adw.Application) -> None:
        apply_act = Gio.SimpleAction.new("apply", None)
        apply_act.connect("activate", lambda *_: self._apply_changes())
        self.add_action(apply_act)
        app.set_accels_for_action("win.apply", ["<Primary>s"])

        reset_act = Gio.SimpleAction.new("reset-defaults", None)
        reset_act.connect("activate", lambda *_: self._confirm_reset())
        self.add_action(reset_act)

        open_dir_act = Gio.SimpleAction.new("open-config-dir", None)
        open_dir_act.connect("activate", lambda *_: self._open_config_folder())
        self.add_action(open_dir_act)

        about_act = Gio.SimpleAction.new("about", None)
        about_act.connect("activate", lambda *_: self._show_about())
        self.add_action(about_act)

    def _build_daemon_group(self, container: Gtk.Box) -> None:
        group = Adw.PreferencesGroup(title="Daemon")
        group.set_description(f"Config: {self._config_path}")

        self._status_row = Adw.ActionRow(title="Checking daemon status…")
        self._status_row.set_title_lines(0)
        self._status_row.set_subtitle_lines(0)
        self._status_icon = Gtk.Image.new_from_icon_name("system-run-symbolic")
        self._status_row.add_prefix(self._status_icon)

        btn_box = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=6)
        btn_box.set_valign(Gtk.Align.CENTER)

        self._daemon_action_btn = Gtk.Button(label="Start")
        self._daemon_action_btn.connect("clicked", self._on_daemon_action_clicked)
        btn_box.append(self._daemon_action_btn)

        self._refresh_btn = Gtk.Button.new_from_icon_name("view-refresh-symbolic")
        self._refresh_btn.set_tooltip_text("Refresh Daemon Status")
        self._refresh_btn.add_css_class("flat")
        self._refresh_btn.connect("clicked", lambda *_: self._refresh_daemon_status())
        btn_box.append(self._refresh_btn)

        self._status_row.add_suffix(btn_box)
        group.add(self._status_row)
        container.append(group)

    def _build_layout_group(self, container: Gtk.Box) -> None:
        group = Adw.PreferencesGroup(
            title="Keyboard Layout",
            description="Hangul layouts map physical keys independently of your Latin/OS layout.",
        )

        self._layout_row = Adw.ComboRow(
            title="Hangul Layout",
            subtitle="Physical keymap used while Hangul mode is active",
        )
        self._layout_row.set_title_lines(0)
        self._layout_row.set_subtitle_lines(0)
        self._layout_row.set_factory(_make_no_ellipsize_factory())
        self._layout_row.set_model(
            Gtk.StringList.new([label for _, label in LAYOUT_CHOICES])
        )
        self._layout_row.connect("notify::selected", self._on_layout_changed)
        group.add(self._layout_row)

        self._flexible_row = Adw.SwitchRow(
            title="Flexible Composition Order (모아치기)",
            subtitle="Allow out-of-order jamo entry on 3-bulsik layouts (e.g. ㅏ + ㄱ → 가)",
        )
        self._flexible_row.set_title_lines(0)
        self._flexible_row.set_subtitle_lines(0)
        self._flexible_row.connect("notify::active", self._on_flexible_changed)
        group.add(self._flexible_row)

        self._ssang_row = Adw.SwitchRow(
            title="Standalone Compound Consonants (ㄱ+ㄱ→ㄲ, ㅂ+ㅅ→ㅄ)",
            subtitle="Combine doubled (ㄲ/ㄸ/ㅃ/ㅆ/ㅉ) and compound (ㄳ/ㄵ/ㄶ/ㄺ/…/ㅄ) consonants without a vowel in 2-bulsik",
        )
        self._ssang_row.set_title_lines(0)
        self._ssang_row.set_subtitle_lines(0)
        self._ssang_row.connect("notify::active", self._on_ssang_changed)
        group.add(self._ssang_row)

        self._latin_layout_row = Adw.ActionRow(
            title="English / Latin Layout",
            subtitle="Follows your OS / desktop keyboard settings (including AltGr and dead keys)",
        )
        self._latin_layout_row.set_use_markup(False)
        self._latin_layout_row.set_title_lines(0)
        self._latin_layout_row.set_subtitle_lines(0)
        self._latin_layout_label = Gtk.Label(label=detect_os_latin_layout())
        self._latin_layout_label.add_css_class("dim-label")
        self._latin_layout_label.set_valign(Gtk.Align.CENTER)
        self._latin_layout_row.add_suffix(self._latin_layout_label)
        group.add(self._latin_layout_row)

        container.append(group)

    def _build_mode_group(self, container: Gtk.Box) -> None:
        group = Adw.PreferencesGroup(title="Input Mode")

        scope_subtitle = (
            "Fixed to Global on GNOME Wayland (GNOME Shell shares one IBus context across Wayland apps)"
            if self._is_gnome_wayland
            else "Share Hangul/Latin state globally or keep it independent per window"
        )
        self._scope_row = Adw.ComboRow(
            title="Mode Scope",
            subtitle=scope_subtitle,
        )
        self._scope_row.set_title_lines(0)
        self._scope_row.set_subtitle_lines(0)
        self._scope_row.set_factory(_make_no_ellipsize_factory())
        self._scope_row.set_model(
            Gtk.StringList.new([label for _, label in MODE_SCOPE_CHOICES])
        )
        if self._is_gnome_wayland:
            self._scope_row.set_selected(0)
            self._scope_row.set_sensitive(False)
        self._scope_row.connect("notify::selected", self._on_scope_changed)
        group.add(self._scope_row)

        self._initial_mode_row = Adw.ComboRow(
            title="Initial Mode",
            subtitle="Default input mode for newly created input contexts",
        )
        self._initial_mode_row.set_title_lines(0)
        self._initial_mode_row.set_subtitle_lines(0)
        self._initial_mode_row.set_factory(_make_no_ellipsize_factory())
        self._initial_mode_row.set_model(
            Gtk.StringList.new([label for _, label in INITIAL_MODE_CHOICES])
        )
        self._initial_mode_row.connect("notify::selected", self._on_initial_mode_changed)
        group.add(self._initial_mode_row)

        container.append(group)

    def _build_toggle_keys_group(self, container: Gtk.Box) -> None:
        self._keys_group = Adw.PreferencesGroup(
            title="Hangul / Latin Toggle Keys",
            description="Keys that switch between English (Latin) and Hangul mode.",
        )

        add_btn = Gtk.Button()
        add_btn.add_css_class("flat")
        add_content = Adw.ButtonContent(
            icon_name="list-add-symbolic",
            label="Add Key…",
        )
        add_btn.set_child(add_content)
        add_btn.connect("clicked", self._on_add_key_clicked)
        self._keys_group.set_header_suffix(add_btn)

        self._modifier_release_row = Adw.SwitchRow(
            title="Toggle Modifier Keys on Release",
            subtitle="Switch on solo release for Alt_R / AltGr so Alt_R+Tab shortcuts don't toggle",
        )
        self._modifier_release_row.set_title_lines(0)
        self._modifier_release_row.set_subtitle_lines(0)
        self._modifier_release_row.connect(
            "notify::active", self._on_modifier_release_changed
        )
        self._keys_group.add(self._modifier_release_row)

        container.append(self._keys_group)

    def _has_unsaved_changes(self) -> bool:
        return self._config != self._saved_config or self._config_had_parse_error

    def _update_dirty_ui(self) -> None:
        dirty = self._has_unsaved_changes()
        self._apply_btn.set_sensitive(dirty)
        self._revert_btn.set_sensitive(self._config != self._saved_config)
        if self._config_had_parse_error:
            self._dirty_label.set_text("Config parse error — click Apply to overwrite")
            self._dirty_label.remove_css_class("dim-label")
            self._dirty_label.add_css_class("warning")
        elif dirty:
            self._dirty_label.set_text("Unsaved changes")
            self._dirty_label.remove_css_class("dim-label")
            self._dirty_label.remove_css_class("warning")
        else:
            self._dirty_label.set_text("All changes applied")
            self._dirty_label.remove_css_class("warning")
            self._dirty_label.add_css_class("dim-label")

    def _load_initial_config(self) -> None:
        try:
            loaded = load_config_or_default(self._config_path)
            self._config = deepcopy(loaded)
            self._saved_config = deepcopy(loaded)
            self._config_had_parse_error = False
            self._error_banner.set_revealed(False)
        except ConfigError as exc:
            defaults = SettingsConfig.defaults()
            self._config = deepcopy(defaults)
            self._saved_config = deepcopy(defaults)
            self._config_had_parse_error = True
            self._error_banner.set_title(
                f"Could not parse {self._config_path.name}: {exc}"
            )
            self._error_banner.set_revealed(True)
        self._sync_widgets_from_config()
        self._update_dirty_ui()

    def _sync_widgets_from_config(self) -> None:
        self._updating_ui = True
        try:
            layout_ids = [item[0] for item in LAYOUT_CHOICES]
            self._layout_row.set_selected(
                layout_ids.index(self._config.layout)
                if self._config.layout in layout_ids
                else 0
            )
            self._flexible_row.set_active(self._config.flexible_compose_order)
            self._flexible_row.set_sensitive(self._config.layout != "dubeolsik")
            self._sync_ssang_row()

            scope_ids = [item[0] for item in MODE_SCOPE_CHOICES]
            if self._is_gnome_wayland:
                self._scope_row.set_selected(0)
                self._scope_row.set_sensitive(False)
            else:
                self._scope_row.set_selected(
                    scope_ids.index(self._config.mode_scope)
                    if self._config.mode_scope in scope_ids
                    else 0
                )
                self._scope_row.set_sensitive(True)

            mode_ids = [item[0] for item in INITIAL_MODE_CHOICES]
            self._initial_mode_row.set_selected(
                mode_ids.index(self._config.initial_mode)
                if self._config.initial_mode in mode_ids
                else 0
            )

            self._modifier_release_row.set_active(
                self._config.toggle_modifier_on_release
            )
            self._rebuild_toggle_key_rows()
        finally:
            self._updating_ui = False

    def _rebuild_toggle_key_rows(self) -> None:
        for row in self._toggle_rows:
            self._keys_group.remove(row)
        self._toggle_rows.clear()

        if not self._config.toggle_keys:
            empty_row = Adw.ActionRow(
                title="No toggle keys configured",
                subtitle="Click 'Add Key…' above to add a Hangul/Latin switch key.",
            )
            empty_row.set_title_lines(0)
            empty_row.set_subtitle_lines(0)
            self._keys_group.add(empty_row)
            self._toggle_rows.append(empty_row)
            return

        for idx, token in enumerate(self._config.toggle_keys):
            row = Adw.ActionRow(
                title=human_label_for_binding(token),
                subtitle=token,
            )
            row.set_title_lines(0)
            row.set_subtitle_lines(0)
            remove_btn = Gtk.Button.new_from_icon_name("user-trash-symbolic")
            remove_btn.add_css_class("flat")
            remove_btn.set_valign(Gtk.Align.CENTER)
            remove_btn.set_tooltip_text(f"Remove {token}")
            remove_btn.connect("clicked", self._on_remove_key_clicked, idx)
            row.add_suffix(remove_btn)
            self._keys_group.add(row)
            self._toggle_rows.append(row)

    def _show_toast(self, message: str, timeout: int = 2) -> None:
        toast = Adw.Toast.new(message)
        toast.set_timeout(timeout)
        self._toast_overlay.add_toast(toast)

    def _apply_changes(self) -> bool:
        if not self._has_unsaved_changes():
            return True

        if self._is_gnome_wayland:
            self._config.mode_scope = "global"

        try:
            save_config_atomic(self._config_path, self._config)
            self._saved_config = deepcopy(self._config)
            self._config_had_parse_error = False
            self._error_banner.set_revealed(False)
            self._update_dirty_ui()
        except OSError as exc:
            self._show_toast(f"Failed to save config: {exc}", timeout=4)
            return False

        try:
            status = reload_config(self._socket_dir)
        except IpcError as exc:
            self._show_toast(f"Saved, but daemon reload failed: {exc}", timeout=4)
            return True

        if status is not None:
            self._apply_status_to_ui(status)
            self._show_toast("Applied to running daemon")
        else:
            self._apply_status_to_ui(None)
            self._show_toast("Saved (daemon not running)")
        return True

    def _revert_changes(self) -> None:
        self._config = deepcopy(self._saved_config)
        self._sync_widgets_from_config()
        self._update_dirty_ui()
        self._show_toast("Reverted unsaved changes")

    def _apply_status_to_ui(self, status: Optional[DaemonStatus]) -> None:
        if status is None:
            self._status_row.set_title("Stopped")
            self._status_row.set_subtitle(
                "Daemon is not running — settings will still be saved to config.toml"
            )
            self._status_icon.set_from_icon_name("media-playback-stop-symbolic")
            self._status_icon.remove_css_class("success")
            self._daemon_action_btn.set_label("Start")
            self._daemon_action_btn.add_css_class("suggested-action")
            self._daemon_action_btn.set_tooltip_text("Start xuche-daemon")
        else:
            mode_label = "Hangul" if status.mode == "hangul" else "Latin"
            ctx_word = "context" if status.active_contexts == 1 else "contexts"
            self._status_row.set_title("Running")
            self._status_row.set_subtitle(
                f"PID {status.pid} · {status.layout} · {mode_label} · "
                f"{status.active_contexts} active {ctx_word}"
            )
            self._status_icon.set_from_icon_name("emblem-ok-symbolic")
            self._status_icon.add_css_class("success")
            self._daemon_action_btn.set_label("Restart")
            self._daemon_action_btn.remove_css_class("suggested-action")
            self._daemon_action_btn.set_tooltip_text("Restart xuche-daemon")

    def _refresh_daemon_status(self) -> None:
        try:
            status = query_status(self._socket_dir)
        except IpcError as exc:
            self._status_row.set_title("IPC Error")
            self._status_row.set_subtitle(str(exc))
            return
        self._apply_status_to_ui(status)

    def _on_window_active_changed(self, _win: Gtk.Window, _pspec: object) -> None:
        if self.is_active() and not self._busy_action:
            self._refresh_daemon_status()
            self._latin_layout_label.set_label(detect_os_latin_layout())

    def _on_close_request(self, _win: Gtk.Window) -> bool:
        if self._allow_close or not self._has_unsaved_changes():
            return False

        dialog = Adw.AlertDialog(
            heading="Apply Unsaved Changes?",
            body="You have modified settings that have not been applied yet.",
        )
        dialog.add_response("cancel", "Cancel")
        dialog.add_response("discard", "Discard")
        dialog.add_response("apply", "Apply & Close")
        dialog.set_response_appearance("discard", Adw.ResponseAppearance.DESTRUCTIVE)
        dialog.set_response_appearance("apply", Adw.ResponseAppearance.SUGGESTED)
        dialog.set_default_response("apply")
        dialog.set_close_response("cancel")
        dialog.connect("response", self._on_close_dialog_response)
        dialog.present(self)
        return True

    def _on_close_dialog_response(self, _dialog: Adw.AlertDialog, response: str) -> None:
        if response == "discard":
            self._allow_close = True
            self.close()
        elif response == "apply":
            if self._apply_changes():
                self._allow_close = True
                self.close()

    def _on_daemon_action_clicked(self, _button: Gtk.Button) -> None:
        if self._busy_action:
            return
        action = "restart" if self._daemon_action_btn.get_label() == "Restart" else "start"
        self._busy_action = True
        self._daemon_action_btn.set_sensitive(False)
        self._refresh_btn.set_sensitive(False)
        self._status_row.set_title(
            "Restarting daemon…" if action == "restart" else "Starting daemon…"
        )

        def worker() -> None:
            ok, msg = run_cli_action(
                action,
                socket_dir=self._socket_dir,
                config_path=self._config_path,
                script_path=self._script_path,
            )
            GLib.idle_add(self._on_daemon_action_done, ok, msg)

        threading.Thread(target=worker, daemon=True).start()

    def _on_daemon_action_done(self, ok: bool, msg: str) -> bool:
        self._busy_action = False
        self._daemon_action_btn.set_sensitive(True)
        self._refresh_btn.set_sensitive(True)
        self._refresh_daemon_status()
        self._show_toast(msg if ok else f"Error: {msg}", timeout=3 if ok else 5)
        return False

    def _sync_ssang_row(self) -> None:
        is_2bul = self._config.layout == "dubeolsik"
        self._ssang_row.set_sensitive(is_2bul)
        self._ssang_row.set_active(
            self._config.compose_choseong_ssang if is_2bul else True
        )

    def _on_layout_changed(self, row: Adw.ComboRow, _pspec: object) -> None:
        if self._updating_ui:
            return
        idx = row.get_selected()
        if 0 <= idx < len(LAYOUT_CHOICES):
            self._config.layout = LAYOUT_CHOICES[idx][0]
            self._flexible_row.set_sensitive(self._config.layout != "dubeolsik")
            self._updating_ui = True
            try:
                self._sync_ssang_row()
            finally:
                self._updating_ui = False
            self._update_dirty_ui()

    def _on_flexible_changed(self, row: Adw.SwitchRow, _pspec: object) -> None:
        if self._updating_ui:
            return
        self._config.flexible_compose_order = row.get_active()
        self._update_dirty_ui()

    def _on_ssang_changed(self, row: Adw.SwitchRow, _pspec: object) -> None:
        if self._updating_ui:
            return
        self._config.compose_choseong_ssang = row.get_active()
        self._update_dirty_ui()

    def _on_scope_changed(self, row: Adw.ComboRow, _pspec: object) -> None:
        if self._updating_ui or self._is_gnome_wayland:
            return
        idx = row.get_selected()
        if 0 <= idx < len(MODE_SCOPE_CHOICES):
            self._config.mode_scope = MODE_SCOPE_CHOICES[idx][0]
            self._update_dirty_ui()

    def _on_initial_mode_changed(self, row: Adw.ComboRow, _pspec: object) -> None:
        if self._updating_ui:
            return
        idx = row.get_selected()
        if 0 <= idx < len(INITIAL_MODE_CHOICES):
            self._config.initial_mode = INITIAL_MODE_CHOICES[idx][0]
            self._update_dirty_ui()

    def _on_modifier_release_changed(self, row: Adw.SwitchRow, _pspec: object) -> None:
        if self._updating_ui:
            return
        self._config.toggle_modifier_on_release = row.get_active()
        self._update_dirty_ui()

    def _on_add_key_clicked(self, _button: Gtk.Button) -> None:
        dialog = KeyCaptureDialog(
            existing_keys=self._config.toggle_keys,
            on_captured=self._add_toggle_key,
        )
        dialog.present(self)

    def _add_toggle_key(self, binding: str) -> None:
        if binding in self._config.toggle_keys:
            return
        self._config.toggle_keys.append(binding)
        self._rebuild_toggle_key_rows()
        self._update_dirty_ui()

    def _on_remove_key_clicked(self, _button: Gtk.Button, idx: int) -> None:
        if 0 <= idx < len(self._config.toggle_keys):
            self._config.toggle_keys.pop(idx)
            self._rebuild_toggle_key_rows()
            self._update_dirty_ui()

    def _confirm_reset(self) -> None:
        dialog = Adw.AlertDialog(
            heading="Load Default Settings?",
            body="This resets the form to the default Dubeolsik layout and toggle keys. Click Apply to save.",
        )
        dialog.add_response("cancel", "Cancel")
        dialog.add_response("reset", "Load Defaults")
        dialog.set_response_appearance("reset", Adw.ResponseAppearance.DESTRUCTIVE)
        dialog.set_default_response("cancel")
        dialog.set_close_response("cancel")
        dialog.connect("response", self._on_reset_response)
        dialog.present(self)

    def _on_reset_response(self, _dialog: Adw.AlertDialog, response: str) -> None:
        if response != "reset":
            return
        self._config = SettingsConfig.defaults()
        self._sync_widgets_from_config()
        self._update_dirty_ui()
        self._show_toast("Defaults loaded — click Apply to save")

    def _open_config_folder(self) -> None:
        folder = self._config_path.parent
        try:
            folder.mkdir(parents=True, exist_ok=True)
            subprocess.Popen(
                ["xdg-open", str(folder)],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
        except OSError as exc:
            self._show_toast(f"Could not open folder: {exc}", timeout=4)

    def _show_about(self) -> None:
        about = Adw.AboutDialog(
            application_name="Xuche Settings",
            application_icon=APP_ID,
            version=VERSION,
            developer_name="xuche",
            comments="Modular Korean Hangul Input Method for Linux / Wayland / GNOME",
            license_type=Gtk.License.MIT_X11,
        )
        about.present(self)


class XucheSettingsApp(Adw.Application):
    """Libadwaita settings application."""

    def __init__(
        self,
        config_path: Path,
        socket_dir: Path,
        script_path: Optional[Path] = None,
    ) -> None:
        super().__init__(
            application_id=APP_ID,
            flags=Gio.ApplicationFlags.NON_UNIQUE,
        )
        Gtk.Window.set_default_icon_name(APP_ID)
        self._config_path = config_path
        self._socket_dir = socket_dir
        self._script_path = script_path

    def do_activate(self) -> None:
        win = self.props.active_window
        if win is None:
            win = SettingsWindow(
                self,
                config_path=self._config_path,
                socket_dir=self._socket_dir,
                script_path=self._script_path,
            )
        win.present()


def parse_cli_args(argv: list[str]) -> tuple[argparse.Namespace, list[str]]:
    parser = argparse.ArgumentParser(
        prog="xuche-settings",
        description="GTK4 + Libadwaita settings GUI for xuche",
    )
    parser.add_argument(
        "--config",
        type=Path,
        default=None,
        help="Path to config.toml (defaults to $XDG_CONFIG_HOME/xuche/config.toml)",
    )
    parser.add_argument(
        "--socket-dir",
        type=Path,
        default=None,
        help="Override IPC socket directory",
    )
    return parser.parse_known_args(argv[1:])


def run_app(argv: list[str], script_path: Optional[Path] = None) -> int:
    ns, gtk_args = parse_cli_args(argv)
    config_path = ns.config if ns.config is not None else default_config_path()
    socket_dir = ns.socket_dir if ns.socket_dir is not None else default_socket_dir()
    app = XucheSettingsApp(
        config_path=config_path,
        socket_dir=socket_dir,
        script_path=script_path,
    )
    try:
        return int(app.run([argv[0], *gtk_args]))
    except KeyboardInterrupt:
        return 130
