//! TOML configuration schema, defaults, and keybinding matcher for `my-ime`.

use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::str::FromStr;

use protocol::{keysym, InputMode, Modifiers};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read config file: {0}")]
    Io(#[from] std::io::Error),
    #[error("failed to parse TOML config: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("failed to serialize TOML config: {0}")]
    Serialize(#[from] toml::ser::Error),
    #[error("invalid key binding '{0}'")]
    InvalidKeyBinding(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HangulLayout {
    #[default]
    Dubeolsik,
    #[serde(
        rename = "sebeolsik_390",
        alias = "sebeolsik390",
        alias = "sebeolsik-3-90",
        alias = "sebeolsik_3_90",
        alias = "390"
    )]
    Sebeolsik390,
    #[serde(
        alias = "sebeolsik-3-91",
        alias = "sebeolsik_3_91",
        alias = "sebeolsik_391",
        alias = "3final"
    )]
    SebeolsikFinal,
}

impl HangulLayout {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dubeolsik => "dubeolsik",
            Self::Sebeolsik390 => "sebeolsik_390",
            Self::SebeolsikFinal => "sebeolsik_final",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModeScope {
    #[default]
    Global,
    PerContext,
}

impl ModeScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::PerContext => "per_context",
        }
    }
}

/// Key + modifier combination used for bindings such as Hangul/Latin toggle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyBinding {
    pub keysym: u32,
    pub modifiers: Modifiers,
}

impl KeyBinding {
    pub const fn new(keysym: u32, modifiers: Modifiers) -> Self {
        Self { keysym, modifiers }
    }

    /// Returns true if an incoming key press matches this binding.
    ///
    /// CapsLock is ignored so toggling still works when CapsLock is active.
    /// When a binding targets a modifier key itself (e.g. `Alt_R`), its own
    /// modifier bit is stripped from the incoming mask because Wayland/X11
    /// compositors differ on whether the modifier bit is already set on the
    /// key's own press event.
    pub fn matches(&self, incoming_keysym: u32, incoming_modifiers: Modifiers) -> bool {
        if self.keysym != incoming_keysym {
            return false;
        }
        let mut effective = incoming_modifiers - Modifiers::CAPS_LOCK;
        if let Some(self_mod) = self_modifier_for_keysym(self.keysym) {
            if !self.modifiers.contains(self_mod) {
                effective.remove(self_mod);
            }
        }
        effective == (self.modifiers - Modifiers::CAPS_LOCK)
    }
}

const fn self_modifier_for_keysym(sym: u32) -> Option<Modifiers> {
    match sym {
        keysym::SHIFT_L | keysym::SHIFT_R => Some(Modifiers::SHIFT),
        keysym::CONTROL_L | keysym::CONTROL_R => Some(Modifiers::CTRL),
        keysym::ALT_L | keysym::ALT_R => Some(Modifiers::ALT),
        keysym::ISO_LEVEL3_SHIFT
        | keysym::ISO_LEVEL3_LATCH
        | keysym::ISO_LEVEL3_LOCK
        | keysym::MODE_SWITCH => Some(Modifiers::ALT_GR),
        keysym::ISO_LEVEL5_SHIFT | keysym::ISO_LEVEL5_LATCH | keysym::ISO_LEVEL5_LOCK => {
            Some(Modifiers::LEVEL5)
        }
        keysym::SUPER_L | keysym::SUPER_R => Some(Modifiers::SUPER),
        _ => None,
    }
}

fn parse_named_keysym(token: &str) -> Option<u32> {
    match token.to_ascii_lowercase().as_str() {
        "hangul" => Some(keysym::HANGUL),
        "hangul_hanja" => Some(keysym::HANGUL_HANJA),
        "alt_r" => Some(keysym::ALT_R),
        "alt_l" => Some(keysym::ALT_L),
        "iso_level3_shift" | "altgr" => Some(keysym::ISO_LEVEL3_SHIFT),
        "iso_level5_shift" | "level5" => Some(keysym::ISO_LEVEL5_SHIFT),
        "mode_switch" => Some(keysym::MODE_SWITCH),
        "shift_l" => Some(keysym::SHIFT_L),
        "shift_r" => Some(keysym::SHIFT_R),
        "control_l" | "ctrl_l" => Some(keysym::CONTROL_L),
        "control_r" | "ctrl_r" => Some(keysym::CONTROL_R),
        "super_l" => Some(keysym::SUPER_L),
        "super_r" => Some(keysym::SUPER_R),
        "space" => Some(keysym::SPACE),
        "return" | "enter" => Some(keysym::RETURN),
        "tab" => Some(keysym::TAB),
        "escape" | "esc" => Some(keysym::ESCAPE),
        "backspace" => Some(keysym::BACKSPACE),
        _ => {
            if let Some(hex) = token
                .strip_prefix("0x")
                .or_else(|| token.strip_prefix("0X"))
            {
                u32::from_str_radix(hex, 16).ok()
            } else {
                let mut chars = token.chars();
                match (chars.next(), chars.next()) {
                    (Some(c), None) if c.is_ascii_graphic() => Some(c as u32),
                    _ => None,
                }
            }
        }
    }
}

fn format_keysym(sym: u32, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match sym {
        keysym::HANGUL => f.write_str("Hangul"),
        keysym::HANGUL_HANJA => f.write_str("Hangul_Hanja"),
        keysym::ALT_R => f.write_str("Alt_R"),
        keysym::ALT_L => f.write_str("Alt_L"),
        keysym::ISO_LEVEL3_SHIFT => f.write_str("ISO_Level3_Shift"),
        keysym::ISO_LEVEL5_SHIFT => f.write_str("ISO_Level5_Shift"),
        keysym::MODE_SWITCH => f.write_str("Mode_switch"),
        keysym::SHIFT_L => f.write_str("Shift_L"),
        keysym::SHIFT_R => f.write_str("Shift_R"),
        keysym::CONTROL_L => f.write_str("Control_L"),
        keysym::CONTROL_R => f.write_str("Control_R"),
        keysym::SUPER_L => f.write_str("Super_L"),
        keysym::SUPER_R => f.write_str("Super_R"),
        keysym::SPACE => f.write_str("Space"),
        keysym::RETURN => f.write_str("Return"),
        keysym::TAB => f.write_str("Tab"),
        keysym::ESCAPE => f.write_str("Escape"),
        keysym::BACKSPACE => f.write_str("BackSpace"),
        0x21..=0x7e => {
            if let Some(c) = char::from_u32(sym) {
                write!(f, "{c}")
            } else {
                write!(f, "0x{sym:04x}")
            }
        }
        _ => write!(f, "0x{sym:04x}"),
    }
}

impl FromStr for KeyBinding {
    type Err = ConfigError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Err(ConfigError::InvalidKeyBinding(s.to_string()));
        }

        let parts: Vec<&str> = trimmed.split('+').map(str::trim).collect();
        let (key_part, mod_parts) = parts
            .split_last()
            .ok_or_else(|| ConfigError::InvalidKeyBinding(s.to_string()))?;

        let mut modifiers = Modifiers::empty();
        for m in mod_parts {
            match m.to_ascii_lowercase().as_str() {
                "shift" => modifiers |= Modifiers::SHIFT,
                "ctrl" | "control" => modifiers |= Modifiers::CTRL,
                "alt" => modifiers |= Modifiers::ALT,
                "super" | "meta" => modifiers |= Modifiers::SUPER,
                "altgr" | "iso_level3_shift" => modifiers |= Modifiers::ALT_GR,
                "level5" | "iso_level5_shift" => modifiers |= Modifiers::LEVEL5,
                _ => return Err(ConfigError::InvalidKeyBinding(s.to_string())),
            }
        }

        let keysym = parse_named_keysym(key_part)
            .ok_or_else(|| ConfigError::InvalidKeyBinding(s.to_string()))?;

        Ok(Self { keysym, modifiers })
    }
}

impl fmt::Display for KeyBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.modifiers.contains(Modifiers::CTRL) {
            f.write_str("Ctrl+")?;
        }
        if self.modifiers.contains(Modifiers::ALT) {
            f.write_str("Alt+")?;
        }
        if self.modifiers.contains(Modifiers::SUPER) {
            f.write_str("Super+")?;
        }
        if self.modifiers.contains(Modifiers::ALT_GR) {
            f.write_str("AltGr+")?;
        }
        if self.modifiers.contains(Modifiers::LEVEL5) {
            f.write_str("Level5+")?;
        }
        if self.modifiers.contains(Modifiers::SHIFT) {
            f.write_str("Shift+")?;
        }
        format_keysym(self.keysym, f)
    }
}

impl Serialize for KeyBinding {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for KeyBinding {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// Top-level `my-ime` configuration loaded from TOML.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub layout: HangulLayout,
    pub mode_scope: ModeScope,
    pub initial_mode: InputMode,
    pub toggle_keys: Vec<KeyBinding>,
    /// When `true`, modifier-only toggle keys (e.g. `Alt_R`, `ISO_Level3_Shift`)
    /// toggle on solo Release instead of Press so shortcuts like `Alt_R+Tab`
    /// and `Alt_R+F4` never conflict with Hangul/Latin switching.
    pub toggle_modifier_on_release: bool,
    /// When `true` on 3-bulsik layouts, allows out-of-order syllable composition
    /// (모아치기, e.g. `ㅏ + ㄱ -> 가`, `ㄱ + $ㄱ + ㅏ -> 각`).
    pub flexible_compose_order: bool,
    /// When `true` on 2-bulsik (`dubeolsik`), pressing a compatible initial
    /// consonant twice (`ㄱ+ㄱ -> ㄲ`, `ㄷ+ㄷ -> ㄸ`, `ㅂ+ㅂ -> ㅃ`, `ㅅ+ㅅ -> ㅆ`,
    /// `ㅈ+ㅈ -> ㅉ`) composes the doubled choseong, and BackSpace decomposes
    /// `ㄲ -> ㄱ`. Always enabled on 3-bulsik layouts.
    pub compose_choseong_ssang: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            layout: HangulLayout::Dubeolsik,
            mode_scope: ModeScope::Global,
            initial_mode: InputMode::Latin,
            toggle_keys: default_toggle_keys(),
            toggle_modifier_on_release: false,
            flexible_compose_order: false,
            compose_choseong_ssang: false,
        }
    }
}

/// Default Hangul/Latin toggle bindings: `Hangul`, `Alt_R`, `Shift+Space`.
pub fn default_toggle_keys() -> Vec<KeyBinding> {
    vec![
        KeyBinding::new(keysym::HANGUL, Modifiers::empty()),
        KeyBinding::new(keysym::ALT_R, Modifiers::empty()),
        KeyBinding::new(keysym::SPACE, Modifiers::SHIFT),
    ]
}

impl Config {
    pub fn from_toml_str(content: &str) -> Result<Self, ConfigError> {
        Ok(toml::from_str(content)?)
    }

    pub fn to_toml_string(&self) -> Result<String, ConfigError> {
        Ok(toml::to_string_pretty(self)?)
    }

    pub fn load_from_path(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let content = fs::read_to_string(path)?;
        Self::from_toml_str(&content)
    }

    /// Loads config from `path`, falling back to `Config::default()` only if
    /// the file does not exist. Syntax/permission errors are still returned.
    pub fn load_or_default(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        match fs::read_to_string(path) {
            Ok(content) => Self::from_toml_str(&content),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(ConfigError::Io(err)),
        }
    }

    pub fn is_toggle_key(&self, incoming_keysym: u32, incoming_modifiers: Modifiers) -> bool {
        self.toggle_keys
            .iter()
            .any(|binding| binding.matches(incoming_keysym, incoming_modifiers))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_values() {
        let cfg = Config::default();
        assert_eq!(cfg.layout, HangulLayout::Dubeolsik);
        assert_eq!(cfg.mode_scope, ModeScope::Global);
        assert_eq!(cfg.initial_mode, InputMode::Latin);
        assert!(!cfg.toggle_modifier_on_release);
        assert!(!cfg.flexible_compose_order);
        assert!(!cfg.compose_choseong_ssang);
        assert_eq!(cfg.toggle_keys.len(), 3);
        assert!(cfg.is_toggle_key(keysym::HANGUL, Modifiers::empty()));
        assert!(cfg.is_toggle_key(keysym::ALT_R, Modifiers::empty()));
        assert!(cfg.is_toggle_key(keysym::ALT_R, Modifiers::ALT));
        assert!(cfg.is_toggle_key(keysym::SPACE, Modifiers::SHIFT));
        assert!(!cfg.is_toggle_key(keysym::SPACE, Modifiers::empty()));
        assert!(!cfg.is_toggle_key(keysym::SPACE, Modifiers::CTRL));
    }

    #[test]
    fn toml_empty_uses_defaults() {
        let cfg = Config::from_toml_str("").expect("empty toml");
        assert_eq!(cfg, Config::default());
    }

    #[test]
    fn toml_custom_mode_scope_and_toggle_keys() {
        let raw = r#"
layout = "dubeolsik"
mode_scope = "per_context"
initial_mode = "hangul"
toggle_keys = ["Hangul", "Ctrl+Space", "0xffea"]
"#;
        let cfg = Config::from_toml_str(raw).expect("parse custom toml");
        assert_eq!(cfg.mode_scope, ModeScope::PerContext);
        assert_eq!(cfg.initial_mode, InputMode::Hangul);
        assert!(cfg.is_toggle_key(keysym::HANGUL, Modifiers::empty()));
        assert!(cfg.is_toggle_key(keysym::SPACE, Modifiers::CTRL));
        assert!(cfg.is_toggle_key(keysym::ALT_R, Modifiers::empty()));
        assert!(!cfg.is_toggle_key(keysym::SPACE, Modifiers::SHIFT));
    }

    #[test]
    fn toml_roundtrip_default_config() {
        let original = Config::default();
        let serialized = original.to_toml_string().expect("serialize");
        let parsed = Config::from_toml_str(&serialized).expect("re-parse");
        assert_eq!(parsed, original);
    }

    #[test]
    fn toggle_key_ignores_caps_lock() {
        let cfg = Config::default();
        assert!(cfg.is_toggle_key(keysym::HANGUL, Modifiers::CAPS_LOCK));
        assert!(cfg.is_toggle_key(keysym::SPACE, Modifiers::SHIFT | Modifiers::CAPS_LOCK));
    }

    #[test]
    fn invalid_key_binding_rejected() {
        let err = Config::from_toml_str(r#"toggle_keys = ["BogusMod+Space"]"#).unwrap_err();
        assert!(matches!(err, ConfigError::Parse(_)));
    }

    #[test]
    fn load_or_default_missing_file_returns_default() {
        let cfg = Config::load_or_default("/tmp/my-ime-nonexistent-config-test-file.toml")
            .expect("missing file should fall back to default");
        assert_eq!(cfg, Config::default());
    }

    #[test]
    fn iso_level3_shift_and_toggle_modifier_on_release_parse_and_roundtrip() {
        let raw = r#"
toggle_keys = ["Hangul", "ISO_Level3_Shift", "AltGr", "ISO_Level5_Shift"]
toggle_modifier_on_release = true
"#;
        let cfg = Config::from_toml_str(raw).expect("parse iso_level3_shift toml");
        assert!(cfg.toggle_modifier_on_release);
        assert!(cfg.is_toggle_key(keysym::ISO_LEVEL3_SHIFT, Modifiers::empty()));
        assert!(cfg.is_toggle_key(keysym::ISO_LEVEL3_SHIFT, Modifiers::ALT_GR));
        assert!(!cfg.is_toggle_key(keysym::ISO_LEVEL3_SHIFT, Modifiers::ALT));
        assert!(cfg.is_toggle_key(keysym::ISO_LEVEL5_SHIFT, Modifiers::empty()));
        assert!(cfg.is_toggle_key(keysym::ISO_LEVEL5_SHIFT, Modifiers::LEVEL5));
        assert_eq!(cfg.toggle_keys[1].to_string(), "ISO_Level3_Shift");
        assert_eq!(cfg.toggle_keys[2].to_string(), "ISO_Level3_Shift");
        assert_eq!(cfg.toggle_keys[3].to_string(), "ISO_Level5_Shift");

        let serialized = cfg.to_toml_string().expect("serialize");
        let parsed = Config::from_toml_str(&serialized).expect("re-parse");
        assert_eq!(parsed, cfg);
    }

    #[test]
    fn sebeolsik_layouts_and_flexible_compose_order_parse_and_roundtrip() {
        for (raw, expected) in [
            ("layout = \"sebeolsik_390\"", HangulLayout::Sebeolsik390),
            ("layout = \"sebeolsik-3-90\"", HangulLayout::Sebeolsik390),
            ("layout = \"390\"", HangulLayout::Sebeolsik390),
            ("layout = \"sebeolsik_final\"", HangulLayout::SebeolsikFinal),
            ("layout = \"sebeolsik-3-91\"", HangulLayout::SebeolsikFinal),
            ("layout = \"3final\"", HangulLayout::SebeolsikFinal),
        ] {
            let cfg = Config::from_toml_str(raw).expect("parse sebeolsik layout");
            assert_eq!(cfg.layout, expected);
            assert!(!cfg.flexible_compose_order);
        }

        let raw = r#"
layout = "sebeolsik_390"
flexible_compose_order = true
compose_choseong_ssang = true
"#;
        let cfg = Config::from_toml_str(raw).expect("parse sebeolsik config");
        assert_eq!(cfg.layout, HangulLayout::Sebeolsik390);
        assert!(cfg.flexible_compose_order);
        assert!(cfg.compose_choseong_ssang);
        let serialized = cfg.to_toml_string().expect("serialize");
        let parsed = Config::from_toml_str(&serialized).expect("re-parse");
        assert_eq!(parsed, cfg);
    }
}
