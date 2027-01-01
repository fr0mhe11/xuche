"""Interactive GTK4/Libadwaita key-capture dialog for `toggle_keys`."""

from __future__ import annotations

from typing import Callable, Optional

import gi

gi.require_version("Gtk", "4.0")
gi.require_version("Adw", "1")
from gi.repository import Adw, Gdk, Gtk  # noqa: E402

from .config_io import (  # noqa: E402
    KEYSYM_ESCAPE,
    KEYSYM_ISO_LEVEL3_SHIFT,
    KEYSYM_ISO_LEVEL5_SHIFT,
    KEYSYM_MODE_SWITCH,
    PRESET_TOGGLE_KEYS,
    gdk_event_to_binding,
    human_label_for_binding,
    is_modifier_keysym,
)


class KeyCaptureDialog(Adw.Dialog):
    """Modal dialog capturing a shortcut combo, solo modifier key, or quick preset."""

    def __init__(
        self,
        existing_keys: list[str],
        on_captured: Callable[[str], None],
    ) -> None:
        super().__init__()
        self._existing = set(existing_keys)
        self._on_captured = on_captured
        self._pending_modifier: Optional[int] = None
        self._captured_binding: Optional[str] = None
        self._altgr_held = False
        self._level5_held = False

        self.set_title("Add Toggle Key")
        self.set_content_width(480)
        self.set_content_height(380)

        toolbar_view = Adw.ToolbarView()
        header = Adw.HeaderBar()
        header.set_show_start_title_buttons(False)
        header.set_show_end_title_buttons(False)

        cancel_btn = Gtk.Button(label="Cancel")
        cancel_btn.connect("clicked", lambda *_: self.close())
        header.pack_start(cancel_btn)

        self._add_btn = Gtk.Button(label="Add")
        self._add_btn.add_css_class("suggested-action")
        self._add_btn.set_sensitive(False)
        self._add_btn.connect("clicked", self._on_confirm_clicked)
        header.pack_end(self._add_btn)

        toolbar_view.add_top_bar(header)

        content = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=18)
        content.set_margin_top(20)
        content.set_margin_bottom(20)
        content.set_margin_start(20)
        content.set_margin_end(20)

        prompt = Gtk.Label(
            label="Press a key or shortcut combination, or pick a preset below."
        )
        prompt.set_wrap(True)
        prompt.set_justify(Gtk.Justification.CENTER)
        prompt.add_css_class("dim-label")
        content.append(prompt)

        capture_card = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=6)
        capture_card.add_css_class("card")
        capture_card.set_margin_top(4)
        capture_card.set_margin_bottom(4)
        capture_card.set_hexpand(True)

        self._preview_label = Gtk.Label(label="Waiting for key…")
        self._preview_label.add_css_class("title-2")
        self._preview_label.set_margin_top(18)
        self._preview_label.set_margin_start(12)
        self._preview_label.set_margin_end(12)
        capture_card.append(self._preview_label)

        self._hint_label = Gtk.Label(
            label="Tip: release Right Alt / AltGr alone to bind it, or hold with another key. Esc cancels."
        )
        self._hint_label.set_wrap(True)
        self._hint_label.set_justify(Gtk.Justification.CENTER)
        self._hint_label.add_css_class("caption")
        self._hint_label.add_css_class("dim-label")
        self._hint_label.set_margin_bottom(16)
        self._hint_label.set_margin_start(12)
        self._hint_label.set_margin_end(12)
        capture_card.append(self._hint_label)

        content.append(capture_card)

        presets_title = Gtk.Label(label="Quick Presets")
        presets_title.set_xalign(0.0)
        presets_title.add_css_class("heading")
        content.append(presets_title)

        flow = Gtk.FlowBox()
        flow.set_selection_mode(Gtk.SelectionMode.NONE)
        flow.set_max_children_per_line(3)
        flow.set_row_spacing(8)
        flow.set_column_spacing(8)
        flow.set_homogeneous(False)

        for token, label in PRESET_TOGGLE_KEYS:
            btn = Gtk.Button(label=label)
            btn.add_css_class("pill")
            btn.set_focusable(False)
            if token in self._existing:
                btn.set_sensitive(False)
                btn.set_tooltip_text(f"{token} is already configured")
            else:
                btn.set_tooltip_text(f"Use {token}")
                btn.connect("clicked", self._on_preset_clicked, token)
            flow.append(btn)

        content.append(flow)
        toolbar_view.set_content(content)
        self.set_child(toolbar_view)

        key_ctrl = Gtk.EventControllerKey()
        key_ctrl.set_propagation_phase(Gtk.PropagationPhase.CAPTURE)
        key_ctrl.connect("key-pressed", self._on_key_pressed)
        key_ctrl.connect("key-released", self._on_key_released)
        self.add_controller(key_ctrl)

    def _set_candidate(self, binding: str) -> None:
        self._captured_binding = binding
        self._preview_label.set_label(human_label_for_binding(binding))
        if binding in self._existing:
            self._hint_label.set_label(f"'{binding}' is already in your toggle keys.")
            self._add_btn.set_sensitive(False)
        else:
            self._hint_label.set_label(f"Config token: {binding}")
            self._add_btn.set_sensitive(True)

    def _on_preset_clicked(self, _button: Gtk.Button, token: str) -> None:
        self._pending_modifier = None
        self._on_captured(token)
        self.close()

    def _on_confirm_clicked(self, _button: Gtk.Button) -> None:
        if self._captured_binding and self._captured_binding not in self._existing:
            self._on_captured(self._captured_binding)
            self.close()

    def _on_key_pressed(
        self,
        controller: Gtk.EventControllerKey,
        keyval: int,
        _keycode: int,
        state: Gdk.ModifierType,
    ) -> bool:
        shift = bool(state & Gdk.ModifierType.SHIFT_MASK)
        ctrl = bool(state & Gdk.ModifierType.CONTROL_MASK)
        alt = bool(state & Gdk.ModifierType.ALT_MASK)
        super_mod = bool(state & Gdk.ModifierType.SUPER_MASK)
        altgr = self._altgr_held or bool(int(state) & (1 << 7))
        level5 = self._level5_held

        event = controller.get_current_event()
        if event is not None and isinstance(event, Gdk.KeyEvent):
            level = event.get_level()
            if level in (2, 3):
                altgr = True
            elif level >= 4:
                level5 = True

        if keyval in (KEYSYM_ISO_LEVEL3_SHIFT, KEYSYM_MODE_SWITCH):
            self._altgr_held = True
        elif keyval == KEYSYM_ISO_LEVEL5_SHIFT:
            self._level5_held = True

        if keyval == KEYSYM_ESCAPE and not (shift or ctrl or alt or super_mod or altgr or level5):
            self.close()
            return True

        if is_modifier_keysym(keyval):
            # Defer solo modifier capture until key-released so combos like Shift+Space work cleanly.
            self._pending_modifier = keyval
            binding = gdk_event_to_binding(
                keyval, shift=False, ctrl=False, alt=False, super_mod=False
            )
            if binding:
                self._preview_label.set_label(f"{human_label_for_binding(binding)} …")
                self._hint_label.set_label(
                    f"Release to bind '{binding}', or press another key for a combo."
                )
            return True

        self._pending_modifier = None
        binding = gdk_event_to_binding(
            keyval,
            shift=shift,
            ctrl=ctrl,
            alt=alt,
            super_mod=super_mod,
            altgr=altgr,
            level5=level5,
        )
        if binding is None:
            return True

        self._set_candidate(binding)
        return True

    def _on_key_released(
        self,
        _controller: Gtk.EventControllerKey,
        keyval: int,
        _keycode: int,
        _state: Gdk.ModifierType,
    ) -> None:
        if keyval in (KEYSYM_ISO_LEVEL3_SHIFT, KEYSYM_MODE_SWITCH):
            self._altgr_held = False
        elif keyval == KEYSYM_ISO_LEVEL5_SHIFT:
            self._level5_held = False

        if self._pending_modifier is not None and keyval == self._pending_modifier:
            self._pending_modifier = None
            binding = gdk_event_to_binding(
                keyval, shift=False, ctrl=False, alt=False, super_mod=False
            )
            if binding:
                self._set_candidate(binding)
