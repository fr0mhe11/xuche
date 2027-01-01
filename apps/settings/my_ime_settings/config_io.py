"""Pure-Python TOML config I/O and KeyBinding helpers mirroring `crates/config`."""

from __future__ import annotations

from dataclasses import dataclass, field
import json
import os
from pathlib import Path
import tomllib
from typing import Optional

# Exact XKB keysym constants from `crates/protocol/src/keysym.rs`.
KEYSYM_SPACE = 0x0020
KEYSYM_BACKSPACE = 0xFF08
KEYSYM_TAB = 0xFF09
KEYSYM_RETURN = 0xFF0D
KEYSYM_ESCAPE = 0xFF1B
KEYSYM_HANGUL = 0xFF31
KEYSYM_HANGUL_HANJA = 0xFF34
KEYSYM_MODE_SWITCH = 0xFF7E
KEYSYM_ISO_LEVEL3_SHIFT = 0xFE03
KEYSYM_ISO_LEVEL3_LATCH = 0xFE04
KEYSYM_ISO_LEVEL3_LOCK = 0xFE05
KEYSYM_ISO_LEVEL5_SHIFT = 0xFE11
KEYSYM_ISO_LEVEL5_LATCH = 0xFE12
KEYSYM_ISO_LEVEL5_LOCK = 0xFE13
KEYSYM_SHIFT_L = 0xFFE1
KEYSYM_SHIFT_R = 0xFFE2
KEYSYM_CONTROL_L = 0xFFE3
KEYSYM_CONTROL_R = 0xFFE4
KEYSYM_CAPS_LOCK = 0xFFE5
KEYSYM_SHIFT_LOCK = 0xFFE6
KEYSYM_META_L = 0xFFE7
KEYSYM_META_R = 0xFFE8
KEYSYM_ALT_L = 0xFFE9
KEYSYM_ALT_R = 0xFFEA
KEYSYM_SUPER_L = 0xFFEB
KEYSYM_SUPER_R = 0xFFEC
KEYSYM_HYPER_L = 0xFFED
KEYSYM_HYPER_R = 0xFFEE

MOD_SHIFT = 1 << 0
MOD_CTRL = 1 << 1
MOD_ALT = 1 << 2
MOD_SUPER = 1 << 3
MOD_ALT_GR = 1 << 5
MOD_LEVEL5 = 1 << 6

NAMED_KEYSYMS_PARSE: dict[str, int] = {
    "hangul": KEYSYM_HANGUL,
    "hangul_hanja": KEYSYM_HANGUL_HANJA,
    "alt_r": KEYSYM_ALT_R,
    "alt_l": KEYSYM_ALT_L,
    "iso_level3_shift": KEYSYM_ISO_LEVEL3_SHIFT,
    "altgr": KEYSYM_ISO_LEVEL3_SHIFT,
    "iso_level5_shift": KEYSYM_ISO_LEVEL5_SHIFT,
    "level5": KEYSYM_ISO_LEVEL5_SHIFT,
    "mode_switch": KEYSYM_MODE_SWITCH,
    "shift_l": KEYSYM_SHIFT_L,
    "shift_r": KEYSYM_SHIFT_R,
    "control_l": KEYSYM_CONTROL_L,
    "ctrl_l": KEYSYM_CONTROL_L,
    "control_r": KEYSYM_CONTROL_R,
    "ctrl_r": KEYSYM_CONTROL_R,
    "super_l": KEYSYM_SUPER_L,
    "super_r": KEYSYM_SUPER_R,
    "space": KEYSYM_SPACE,
    "return": KEYSYM_RETURN,
    "enter": KEYSYM_RETURN,
    "tab": KEYSYM_TAB,
    "escape": KEYSYM_ESCAPE,
    "esc": KEYSYM_ESCAPE,
    "backspace": KEYSYM_BACKSPACE,
}

NAMED_KEYSYMS_FORMAT: dict[int, str] = {
    KEYSYM_HANGUL: "Hangul",
    KEYSYM_HANGUL_HANJA: "Hangul_Hanja",
    KEYSYM_ALT_R: "Alt_R",
    KEYSYM_ALT_L: "Alt_L",
    KEYSYM_ISO_LEVEL3_SHIFT: "ISO_Level3_Shift",
    KEYSYM_ISO_LEVEL5_SHIFT: "ISO_Level5_Shift",
    KEYSYM_MODE_SWITCH: "Mode_switch",
    KEYSYM_SHIFT_L: "Shift_L",
    KEYSYM_SHIFT_R: "Shift_R",
    KEYSYM_CONTROL_L: "Control_L",
    KEYSYM_CONTROL_R: "Control_R",
    KEYSYM_SUPER_L: "Super_L",
    KEYSYM_SUPER_R: "Super_R",
    KEYSYM_SPACE: "Space",
    KEYSYM_RETURN: "Return",
    KEYSYM_TAB: "Tab",
    KEYSYM_ESCAPE: "Escape",
    KEYSYM_BACKSPACE: "BackSpace",
}

HUMAN_KEY_NAMES: dict[str, str] = {
    "Hangul": "Hangul (한/영)",
    "Hangul_Hanja": "Hanja (한자)",
    "Alt_R": "Right Alt (한/영)",
    "Alt_L": "Left Alt",
    "ISO_Level3_Shift": "AltGr (Level 3 Shift)",
    "ISO_Level5_Shift": "Level 5 Shift",
    "Mode_switch": "Mode Switch (AltGr)",
    "Shift_L": "Left Shift",
    "Shift_R": "Right Shift",
    "Control_L": "Left Ctrl",
    "Control_R": "Right Ctrl",
    "Super_L": "Left Super",
    "Super_R": "Right Super",
    "Space": "Space",
    "Return": "Enter",
    "Tab": "Tab",
    "Escape": "Escape",
    "BackSpace": "BackSpace",
}

LAYOUT_CHOICES: tuple[tuple[str, str], ...] = (
    ("dubeolsik", "두벌식 표준 (2-Bulsik)"),
    ("sebeolsik_390", "세벌식 390"),
    ("sebeolsik_final", "세벌식 최종 (3-91)"),
)

LAYOUT_ALIASES: dict[str, str] = {
    "dubeolsik": "dubeolsik",
    "sebeolsik_390": "sebeolsik_390",
    "sebeolsik390": "sebeolsik_390",
    "sebeolsik-3-90": "sebeolsik_390",
    "sebeolsik_3_90": "sebeolsik_390",
    "390": "sebeolsik_390",
    "sebeolsik_final": "sebeolsik_final",
    "sebeolsik-3-91": "sebeolsik_final",
    "sebeolsik_3_91": "sebeolsik_final",
    "sebeolsik_391": "sebeolsik_final",
    "3final": "sebeolsik_final",
}

MODE_SCOPE_CHOICES: tuple[tuple[str, str], ...] = (
    ("global", "Global"),
    ("per_context", "Per Application"),
)

INITIAL_MODE_CHOICES: tuple[tuple[str, str], ...] = (
    ("latin", "English (Latin)"),
    ("hangul", "Hangul (한글)"),
)

DEFAULT_TOGGLE_KEYS: tuple[str, ...] = ("Hangul", "Alt_R", "Shift+Space")

PRESET_TOGGLE_KEYS: tuple[tuple[str, str], ...] = (
    ("Hangul", "Hangul (한/영)"),
    ("Alt_R", "Right Alt"),
    ("ISO_Level3_Shift", "AltGr"),
    ("Shift+Space", "Shift + Space"),
    ("Ctrl+Space", "Ctrl + Space"),
    ("Super+Space", "Super + Space"),
)


class ConfigError(ValueError):
    """Raised when `config.toml` cannot be parsed or contains invalid values."""


def is_modifier_keysym(sym: int) -> bool:
    return (
        (KEYSYM_SHIFT_L <= sym <= KEYSYM_HYPER_R)
        or (KEYSYM_ISO_LEVEL3_SHIFT <= sym <= KEYSYM_ISO_LEVEL3_LOCK)
        or (KEYSYM_ISO_LEVEL5_SHIFT <= sym <= KEYSYM_ISO_LEVEL5_LOCK)
        or sym == KEYSYM_MODE_SWITCH
    )


def self_modifier_for_keysym(sym: int) -> int:
    if sym in (KEYSYM_SHIFT_L, KEYSYM_SHIFT_R):
        return MOD_SHIFT
    if sym in (KEYSYM_CONTROL_L, KEYSYM_CONTROL_R):
        return MOD_CTRL
    if sym in (KEYSYM_ALT_L, KEYSYM_ALT_R):
        return MOD_ALT
    if sym in (
        KEYSYM_ISO_LEVEL3_SHIFT,
        KEYSYM_ISO_LEVEL3_LATCH,
        KEYSYM_ISO_LEVEL3_LOCK,
        KEYSYM_MODE_SWITCH,
    ):
        return MOD_ALT_GR
    if sym in (
        KEYSYM_ISO_LEVEL5_SHIFT,
        KEYSYM_ISO_LEVEL5_LATCH,
        KEYSYM_ISO_LEVEL5_LOCK,
    ):
        return MOD_LEVEL5
    if sym in (KEYSYM_SUPER_L, KEYSYM_SUPER_R):
        return MOD_SUPER
    return 0


def format_keysym(sym: int) -> str:
    if sym in NAMED_KEYSYMS_FORMAT:
        return NAMED_KEYSYMS_FORMAT[sym]
    if 0x21 <= sym <= 0x7E:
        return chr(sym)
    return f"0x{sym:04x}"


def format_key_binding(keysym: int, modifiers: int) -> str:
    """Formats `(keysym, modifiers)` matching `crates/config::KeyBinding::Display`."""
    parts: list[str] = []
    if modifiers & MOD_CTRL:
        parts.append("Ctrl")
    if modifiers & MOD_ALT:
        parts.append("Alt")
    if modifiers & MOD_SUPER:
        parts.append("Super")
    if modifiers & MOD_ALT_GR:
        parts.append("AltGr")
    if modifiers & MOD_LEVEL5:
        parts.append("Level5")
    if modifiers & MOD_SHIFT:
        parts.append("Shift")
    parts.append(format_keysym(keysym))
    return "+".join(parts)


def parse_key_binding(raw: str) -> tuple[int, int]:
    """Parses a `my-ime` key binding string into `(keysym, modifiers)`."""
    trimmed = raw.strip()
    if not trimmed:
        raise ConfigError(f"invalid key binding '{raw}'")

    parts = [p.strip() for p in trimmed.split("+")]
    key_part = parts[-1]
    mod_parts = parts[:-1]

    modifiers = 0
    for mod in mod_parts:
        low = mod.lower()
        if low == "shift":
            modifiers |= MOD_SHIFT
        elif low in ("ctrl", "control"):
            modifiers |= MOD_CTRL
        elif low == "alt":
            modifiers |= MOD_ALT
        elif low in ("super", "meta"):
            modifiers |= MOD_SUPER
        elif low in ("altgr", "iso_level3_shift"):
            modifiers |= MOD_ALT_GR
        elif low in ("level5", "iso_level5_shift"):
            modifiers |= MOD_LEVEL5
        else:
            raise ConfigError(f"invalid key binding '{raw}'")

    low_key = key_part.lower()
    if low_key in NAMED_KEYSYMS_PARSE:
        keysym = NAMED_KEYSYMS_PARSE[low_key]
    elif low_key.startswith("0x") and len(low_key) > 2:
        try:
            keysym = int(low_key[2:], 16)
        except ValueError as exc:
            raise ConfigError(f"invalid key binding '{raw}'") from exc
        if keysym < 0 or keysym > 0xFFFFFFFF:
            raise ConfigError(f"invalid key binding '{raw}'")
    elif len(key_part) == 1 and 0x21 <= ord(key_part) <= 0x7E:
        keysym = ord(key_part)
    else:
        raise ConfigError(f"invalid key binding '{raw}'")

    return keysym, modifiers


def normalize_key_binding(raw: str) -> str:
    keysym, modifiers = parse_key_binding(raw)
    return format_key_binding(keysym, modifiers)


def gdk_event_to_binding(
    keyval: int,
    *,
    shift: bool = False,
    ctrl: bool = False,
    alt: bool = False,
    super_mod: bool = False,
    altgr: bool = False,
    level5: bool = False,
) -> Optional[str]:
    """Converts a GTK4 keyval + modifier flags into a canonical `my-ime` key binding."""
    if keyval <= 0 or keyval in (KEYSYM_CAPS_LOCK, KEYSYM_SHIFT_LOCK):
        return None

    modifiers = 0
    if shift:
        modifiers |= MOD_SHIFT
    if ctrl:
        modifiers |= MOD_CTRL
    if alt:
        modifiers |= MOD_ALT
    if super_mod:
        modifiers |= MOD_SUPER
    if altgr:
        modifiers |= MOD_ALT_GR
    if level5:
        modifiers |= MOD_LEVEL5

    # Strip a modifier key's own bit so solo Right Alt / AltGr formats as `Alt_R` / `ISO_Level3_Shift`.
    self_mod = self_modifier_for_keysym(keyval)
    if self_mod:
        modifiers &= ~self_mod

    return format_key_binding(keyval, modifiers)


def human_label_for_binding(binding: str) -> str:
    """Formats a binding token into a friendly UI label."""
    try:
        canonical = normalize_key_binding(binding)
    except ConfigError:
        return binding
    parts = canonical.split("+")
    key_label = HUMAN_KEY_NAMES.get(parts[-1], parts[-1])
    if len(parts) == 1:
        return key_label
    return " + ".join([*parts[:-1], key_label])


@dataclass
class SettingsConfig:
    layout: str = "dubeolsik"
    mode_scope: str = "global"
    initial_mode: str = "latin"
    toggle_keys: list[str] = field(default_factory=lambda: list(DEFAULT_TOGGLE_KEYS))
    toggle_modifier_on_release: bool = False
    flexible_compose_order: bool = False
    compose_choseong_ssang: bool = False

    @classmethod
    def defaults(cls) -> "SettingsConfig":
        return cls()

    @classmethod
    def from_toml_str(cls, content: str) -> "SettingsConfig":
        try:
            data = tomllib.loads(content)
        except tomllib.TOMLDecodeError as exc:
            raise ConfigError(f"failed to parse TOML config: {exc}") from exc

        cfg = cls.defaults()

        if "layout" in data:
            raw_layout = data["layout"]
            if not isinstance(raw_layout, str) or raw_layout not in LAYOUT_ALIASES:
                raise ConfigError(f"unknown layout: {raw_layout!r}")
            cfg.layout = LAYOUT_ALIASES[raw_layout]

        if "mode_scope" in data:
            raw_scope = data["mode_scope"]
            if raw_scope not in ("global", "per_context"):
                raise ConfigError(f"unknown mode_scope: {raw_scope!r}")
            cfg.mode_scope = raw_scope

        if "initial_mode" in data:
            raw_mode = data["initial_mode"]
            if raw_mode not in ("latin", "hangul"):
                raise ConfigError(f"unknown initial_mode: {raw_mode!r}")
            cfg.initial_mode = raw_mode

        if "toggle_keys" in data:
            raw_keys = data["toggle_keys"]
            if not isinstance(raw_keys, list) or not all(
                isinstance(k, str) for k in raw_keys
            ):
                raise ConfigError("toggle_keys must be a list of strings")
            cfg.toggle_keys = [normalize_key_binding(k) for k in raw_keys]

        if "toggle_modifier_on_release" in data:
            val = data["toggle_modifier_on_release"]
            if not isinstance(val, bool):
                raise ConfigError("toggle_modifier_on_release must be a boolean")
            cfg.toggle_modifier_on_release = val

        if "flexible_compose_order" in data:
            val = data["flexible_compose_order"]
            if not isinstance(val, bool):
                raise ConfigError("flexible_compose_order must be a boolean")
            cfg.flexible_compose_order = val

        if "compose_choseong_ssang" in data:
            val = data["compose_choseong_ssang"]
            if not isinstance(val, bool):
                raise ConfigError("compose_choseong_ssang must be a boolean")
            cfg.compose_choseong_ssang = val

        return cfg

    def to_toml_str(self) -> str:
        """Serializes config in exact schema parity with `crates/config::Config`."""
        keys_toml = ", ".join(json.dumps(k) for k in self.toggle_keys)
        lines = [
            f"layout = {json.dumps(self.layout)}",
            f"mode_scope = {json.dumps(self.mode_scope)}",
            f"initial_mode = {json.dumps(self.initial_mode)}",
            f"toggle_keys = [{keys_toml}]",
            f"toggle_modifier_on_release = {'true' if self.toggle_modifier_on_release else 'false'}",
            f"flexible_compose_order = {'true' if self.flexible_compose_order else 'false'}",
            f"compose_choseong_ssang = {'true' if self.compose_choseong_ssang else 'false'}",
            "",
        ]
        return "\n".join(lines)


def load_config_or_default(path: Path) -> SettingsConfig:
    """Loads config from `path`, falling back to defaults only if missing."""
    try:
        content = path.read_text(encoding="utf-8")
    except FileNotFoundError:
        return SettingsConfig.defaults()
    except OSError as exc:
        raise ConfigError(f"failed to read config file: {exc}") from exc
    return SettingsConfig.from_toml_str(content)


def save_config_atomic(path: Path, cfg: SettingsConfig) -> None:
    """Atomically writes `cfg` as TOML to `path`, creating parent dirs if needed."""
    path.parent.mkdir(parents=True, exist_ok=True)
    content = cfg.to_toml_str()
    tmp_path = path.parent / f".{path.name}.tmp.{os.getpid()}"
    try:
        with open(tmp_path, "w", encoding="utf-8") as handle:
            handle.write(content)
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(tmp_path, path)
    except Exception:
        try:
            tmp_path.unlink(missing_ok=True)
        except OSError:
            pass
        raise
