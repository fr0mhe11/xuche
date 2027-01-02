//! Official IBus D-Bus wire-format builders, modifier translation, and signal action planning.
//!
//! All D-Bus signatures strictly match upstream `libibus` C serializables:
//! - `IBusAttribute`:  `(sa{sv}uuuu)`
//! - `IBusAttrList`:   `(sa{sv}av)`
//! - `IBusText`:       `(sa{sv}sv)`
//! - `IBusEngineDesc`: `(sa{sv}ssssssssussssssss)` (19 fields)
//! - `IBusComponent`:  `(sa{sv}ssssssssavav)` (12 fields)

use std::collections::HashMap;

use protocol::{KeyResponse, Modifiers};
use zbus::zvariant::{OwnedValue, Structure, StructureBuilder, Value};

// IBus modifier bitmask constants (from `ibustypes.h`).
pub const IBUS_SHIFT_MASK: u32 = 1 << 0;
pub const IBUS_LOCK_MASK: u32 = 1 << 1;
pub const IBUS_CONTROL_MASK: u32 = 1 << 2;
pub const IBUS_MOD1_MASK: u32 = 1 << 3; // Alt
                                        // `1 << 4` is Mod2 (NumLock) and `1 << 5` is Mod3 (often bound to ScrollLock);
                                        // neither must be blindly treated as a shortcut modifier.
pub const IBUS_MOD4_MASK: u32 = 1 << 6; // Super on X11/GDK
pub const IBUS_MOD5_MASK: u32 = 1 << 7; // AltGr (ISO_Level3_Shift)
pub const IBUS_FORWARD_MASK: u32 = 1 << 25; // IBUS_IGNORED_MASK / IBUS_FORWARD_MASK
pub const IBUS_SUPER_MASK: u32 = 1 << 26;
pub const IBUS_RELEASE_MASK: u32 = 1 << 30;

// IBusPreeditFocusMode for `org.freedesktop.IBus.Engine.UpdatePreeditText` (4th arg).
// Matches `ibus-hangul`: `COMMIT (1)` on active preedit lets ibus-daemon/clients
// commit synchronously at the old cursor position on FocusOut/Reset; `CLEAR (0)`
// matches `ibus_engine_update_preedit_text("", 0, FALSE)` when clearing.
pub const IBUS_ENGINE_PREEDIT_CLEAR: u32 = 0;
pub const IBUS_ENGINE_PREEDIT_COMMIT: u32 = 1;

// IBusAttribute type/value constants for preedit underline styling.
pub const IBUS_ATTR_TYPE_UNDERLINE: u32 = 1;
pub const IBUS_ATTR_UNDERLINE_SINGLE: u32 = 1;

/// Official `IBusInputPurpose` enum values (from `ibustypes.h` / `gi.repository.IBus.InputPurpose`).
///
/// Kept as a complete `#[repr(u32)]` enum so numeric values (`5=URL`, `6=EMAIL`,
/// `8=PASSWORD`, `9=PIN`, `10=TERMINAL`) cannot be miscounted across updates.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IBusInputPurpose {
    FreeForm = 0,
    Alpha = 1,
    Digits = 2,
    Number = 3,
    Phone = 4,
    Url = 5,
    Email = 6,
    Name = 7,
    Password = 8,
    Pin = 9,
    Terminal = 10,
    Date = 11,
    Time = 12,
    DateTime = 13,
}

impl IBusInputPurpose {
    pub const fn from_raw(raw: u32) -> Option<Self> {
        match raw {
            0 => Some(Self::FreeForm),
            1 => Some(Self::Alpha),
            2 => Some(Self::Digits),
            3 => Some(Self::Number),
            4 => Some(Self::Phone),
            5 => Some(Self::Url),
            6 => Some(Self::Email),
            7 => Some(Self::Name),
            8 => Some(Self::Password),
            9 => Some(Self::Pin),
            10 => Some(Self::Terminal),
            11 => Some(Self::Date),
            12 => Some(Self::Time),
            13 => Some(Self::DateTime),
            _ => None,
        }
    }

    pub const fn is_sensitive(self) -> bool {
        matches!(self, Self::Password | Self::Pin)
    }
}

pub const ENGINE_BUS_NAME: &str = "org.freedesktop.IBus.Xuche";
pub const ENGINE_NAME: &str = "xuche";

/// Tracks a key whose initial press was consumed (`handled == true`) by the IME.
///
/// On GNOME Wayland (Mutter `ClutterInputMethod` + `wl_keyboard` < v10), when the
/// initial physical `KeyPress` is consumed (`handled == true`), Mutter drives
/// compositor-side repeats into `ProcessKeyEvent` but drops subsequent repeat ticks
/// that return `handled == false` (e.g. holding `BackSpace` after Hangul preedit
/// becomes empty). Detecting that `handled: true -> false` transition lets the
/// engine forward each remaining repeat tick via balanced `ForwardKeyEvent` pairs.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ConsumedRepeatTracker {
    held: Option<(u32, u32)>,
}

impl ConsumedRepeatTracker {
    pub fn reset(&mut self) {
        self.held = None;
    }

    /// Updates state after processing `(keycode, keyval, pressed)` with `handled`.
    ///
    /// Returns `true` when an unhandled `Press` repeats the currently held
    /// IME-consumed key and should be forwarded via `ForwardKeyEvent`.
    pub fn on_key_result(
        &mut self,
        keycode: u32,
        keyval: u32,
        pressed: bool,
        handled: bool,
    ) -> bool {
        if !pressed {
            if self.matches(keycode, keyval) {
                self.held = None;
            }
            return false;
        }

        if handled {
            self.held = Some((keycode, keyval));
            return false;
        }

        if self.matches(keycode, keyval) {
            return true;
        }

        self.held = None;
        false
    }

    fn matches(&self, keycode: u32, keyval: u32) -> bool {
        let Some((held_kc, held_kv)) = self.held else {
            return false;
        };
        if held_kc != 0 && keycode != 0 {
            held_kc == keycode
        } else {
            held_kv == keyval
        }
    }
}

/// Returns `true` when the focused widget requests a password or PIN (must bypass IME).
pub const fn is_sensitive_purpose(purpose: u32) -> bool {
    match IBusInputPurpose::from_raw(purpose) {
        Some(p) => p.is_sensitive(),
        None => false,
    }
}

/// Translates an IBus `state` bitmask into `(protocol::Modifiers, pressed)`.
///
/// `IBUS_RELEASE_MASK` (`1 << 30`) indicates key release (`pressed = false`).
pub const fn parse_ibus_state(state: u32) -> (Modifiers, bool) {
    let mut mods = Modifiers::empty();
    if state & IBUS_SHIFT_MASK != 0 {
        mods = mods.union(Modifiers::SHIFT);
    }
    if state & IBUS_LOCK_MASK != 0 {
        mods = mods.union(Modifiers::CAPS_LOCK);
    }
    if state & IBUS_CONTROL_MASK != 0 {
        mods = mods.union(Modifiers::CTRL);
    }
    if state & IBUS_MOD1_MASK != 0 {
        mods = mods.union(Modifiers::ALT);
    }
    if state & (IBUS_SUPER_MASK | IBUS_MOD4_MASK) != 0 {
        mods = mods.union(Modifiers::SUPER);
    }
    if state & IBUS_MOD5_MASK != 0 {
        mods = mods.union(Modifiers::ALT_GR);
    }
    let pressed = (state & IBUS_RELEASE_MASK) == 0;
    (mods, pressed)
}

/// Tracks `ISO_Level5_Shift` (`0xfe11`) press/release state and updates `modifiers`
/// with `Modifiers::LEVEL5` without blindly mapping raw `Mod3` (`1 << 5`), which
/// some XKB keymaps bind to `ScrollLock`.
///
/// Exact ordering matches `frontends/gtk/common.h` (`xuche_gtk_track_level_modifiers`)
/// and `frontends/qt/input_context.cpp` (`XucheInputContext::filterEvent`).
pub fn apply_level5_modifier(
    level5_held: &mut bool,
    keyval: u32,
    pressed: bool,
    modifiers: &mut Modifiers,
) {
    if keyval == protocol::keysym::ISO_LEVEL5_SHIFT {
        *level5_held = pressed;
        if pressed {
            *modifiers |= Modifiers::LEVEL5;
        } else {
            modifiers.remove(Modifiers::LEVEL5);
        }
    } else if *level5_held {
        *modifiers |= Modifiers::LEVEL5;
    }
}

/// Builds an empty D-Bus `a{sv}` attachments dictionary required by all `IBusSerializable` structs.
fn empty_attachments() -> HashMap<String, OwnedValue> {
    HashMap::new()
}

/// Builds an `IBusAttribute` struct with exact D-Bus signature `(sa{sv}uuuu)`.
///
/// `end_index` MUST be a Unicode character count (`text.chars().count() as u32`).
pub fn build_ibus_attribute(
    attr_type: u32,
    value: u32,
    start_index: u32,
    end_index: u32,
) -> zbus::zvariant::Result<Structure<'static>> {
    StructureBuilder::new()
        .add_field("IBusAttribute")
        .add_field(empty_attachments())
        .add_field(attr_type)
        .add_field(value)
        .add_field(start_index)
        .add_field(end_index)
        .build()
}

/// Builds an `IBusAttrList` struct with exact D-Bus signature `(sa{sv}av)`.
///
/// Always emits `av` (array of variants), even when empty.
pub fn build_ibus_attr_list(
    underline_char_len: Option<u32>,
) -> zbus::zvariant::Result<Structure<'static>> {
    let mut attrs: Vec<OwnedValue> = Vec::new();
    if let Some(char_len) = underline_char_len {
        if char_len > 0 {
            let attr = build_ibus_attribute(
                IBUS_ATTR_TYPE_UNDERLINE,
                IBUS_ATTR_UNDERLINE_SINGLE,
                0,
                char_len,
            )?;
            attrs.push(OwnedValue::try_from(Value::from(attr))?);
        }
    }

    StructureBuilder::new()
        .add_field("IBusAttrList")
        .add_field(empty_attachments())
        .add_field(attrs)
        .build()
}

/// Builds an `IBusText` variant (`Value` wrapping `(sa{sv}sv)`).
///
/// When `underline` is true (preedit text), attaches a single-underline
/// `IBusAttribute` spanning `0..text.chars().count()`.
pub fn build_ibus_text(text: &str, underline: bool) -> zbus::zvariant::Result<Value<'static>> {
    let char_len = text.chars().count() as u32;
    let attr_list = build_ibus_attr_list(underline.then_some(char_len))?;
    let attr_list_variant = OwnedValue::try_from(Value::from(attr_list))?;

    let ibus_text = StructureBuilder::new()
        .add_field("IBusText")
        .add_field(empty_attachments())
        .add_field(text.to_string())
        .add_field(attr_list_variant)
        .build()?;

    Ok(Value::from(ibus_text))
}

/// Builds an `IBusEngineDesc` struct with exact D-Bus signature `(sa{sv}ssssssssussssssss)` (19 fields).
pub fn build_ibus_engine_desc() -> zbus::zvariant::Result<Structure<'static>> {
    StructureBuilder::new()
        .add_field("IBusEngineDesc") // 1: s
        .add_field(empty_attachments()) // 2: a{sv}
        .add_field(ENGINE_NAME) // 3: s (name)
        .add_field("Xuche (Korean)") // 4: s (longname)
        .add_field("Modular Korean Hangul Input Method") // 5: s (description)
        .add_field("ko") // 6: s (language)
        .add_field("MIT") // 7: s (license)
        .add_field("xuche") // 8: s (author)
        .add_field("preferences-desktop-keyboard") // 9: s (icon)
        .add_field("default") // 10: s (layout; matches ibus-hangul and avoids setxkbmap on Wayland)
        .add_field(99u32) // 11: u (rank)
        .add_field("") // 12: s (hotkeys)
        .add_field("한") // 13: s (symbol)
        .add_field("xuche-settings") // 14: s (setup)
        .add_field("") // 15: s (layout_variant)
        .add_field("") // 16: s (layout_option)
        .add_field(env!("CARGO_PKG_VERSION")) // 17: s (version)
        .add_field("xuche") // 18: s (textdomain)
        .add_field("") // 19: s (icon_prop_key)
        .build()
}

/// Builds an `IBusComponent` variant (`Value` wrapping `(sa{sv}ssssssssavav)`, 12 fields)
/// for standalone `org.freedesktop.IBus.RegisterComponent`.
pub fn build_ibus_component(exec_command: &str) -> zbus::zvariant::Result<Value<'static>> {
    let observed_paths: Vec<OwnedValue> = Vec::new();
    let engine_desc = build_ibus_engine_desc()?;
    let engines: Vec<OwnedValue> = vec![OwnedValue::try_from(Value::from(engine_desc))?];

    let component = StructureBuilder::new()
        .add_field("IBusComponent") // 1: s
        .add_field(empty_attachments()) // 2: a{sv}
        .add_field(ENGINE_BUS_NAME) // 3: s (name)
        .add_field("Modular Korean Hangul Input Method") // 4: s (description)
        .add_field(env!("CARGO_PKG_VERSION")) // 5: s (version)
        .add_field("MIT") // 6: s (license)
        .add_field("xuche") // 7: s (author)
        .add_field("https://github.com/fr0mhe11/xuche") // 8: s (homepage)
        .add_field(exec_command.to_string()) // 9: s (exec)
        .add_field("xuche") // 10: s (textdomain)
        .add_field(observed_paths) // 11: av (observed_paths)
        .add_field(engines) // 12: av (engines)
        .build()?;

    Ok(Value::from(component))
}

/// Ordered `org.freedesktop.IBus.Engine` D-Bus signals emitted BEFORE `ProcessKeyEvent` returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineAction {
    Commit(String),
    /// Emits 4-arg `UpdatePreeditText(text, cursor_pos, visible, mode)` with signature `(vubu)`.
    UpdatePreedit {
        text: String,
        /// Unicode character count (`text.chars().count() as u32`).
        cursor_pos: u32,
        visible: bool,
        /// `IBUS_ENGINE_PREEDIT_COMMIT` (`1`) when visible, `IBUS_ENGINE_PREEDIT_CLEAR` (`0`) when clearing.
        mode: u32,
    },
    HidePreedit,
}

/// Output of planning IBus Engine signals for a `KeyResponse`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedActions {
    /// Signals emitted synchronously before `ProcessKeyEvent` returns.
    pub immediate: Vec<EngineAction>,
    /// Client-visible preedit state immediately after `immediate` signals finish.
    pub next_preedit: Option<String>,
    /// Optional identical preedit (`ㄱ` + `ㄱ`) deferred until after `ProcessKeyEvent`
    /// returns so Mutter flushes `CommitText` in `done #1` and the new identical
    /// preedit in `done #2`, avoiding Chromium/Electron's single-`done()` drop.
    pub deferred_preedit: Option<String>,
}

/// Translates an atomic `KeyResponse` into immediate IBus Engine signals, the
/// resulting client-visible `last_preedit`, and an optional deferred identical preedit.
///
/// For distinct syllable transitions (`ㄱ -> ㄴ`) and flushes (`Space`), emits
/// `CommitText` + `UpdatePreeditText` synchronously so Mutter coalesces them into
/// one atomic `zwp_text_input_v3.done()` (zero flicker in Firefox/Zen URL bar).
/// When committing and immediately starting an identical preedit (`prev_preedit == next`,
/// e.g. `ㄱ` + `ㄱ`), emits `CommitText` + empty clear synchronously and defers the
/// new identical `UpdatePreeditText` until after `ProcessKeyEvent` returns (flushed on
/// the client's `SetCursorLocation`/`SetSurroundingText` ack or a 1-frame fallback).
pub fn plan_engine_actions(resp: &KeyResponse, prev_preedit: Option<&str>) -> PlannedActions {
    let mut immediate = Vec::new();
    let commit_text = resp.commit.as_deref().filter(|s| !s.is_empty());

    if let Some(commit) = commit_text {
        immediate.push(EngineAction::Commit(commit.to_string()));
    }

    match resp.preedit.as_deref() {
        Some("") => {
            if prev_preedit.is_some() {
                // Match fcitx5 & ibus-hangul during ProcessKeyEvent (Space/BackSpace):
                // emit a single empty invisible UpdatePreeditText(mode=CLEAR) without
                // an extra HidePreeditText signal so Mutter coalesces CommitText + clear
                // into one atomic zwp_text_input_v3.done().
                immediate.push(EngineAction::UpdatePreedit {
                    text: String::new(),
                    cursor_pos: 0,
                    visible: false,
                    mode: IBUS_ENGINE_PREEDIT_CLEAR,
                });
            }
            PlannedActions {
                immediate,
                next_preedit: None,
                deferred_preedit: None,
            }
        }
        Some(preedit) => {
            if commit_text.is_some() && prev_preedit == Some(preedit) {
                immediate.push(EngineAction::UpdatePreedit {
                    text: String::new(),
                    cursor_pos: 0,
                    visible: false,
                    mode: IBUS_ENGINE_PREEDIT_CLEAR,
                });
                return PlannedActions {
                    immediate,
                    next_preedit: None,
                    deferred_preedit: Some(preedit.to_string()),
                };
            }
            immediate.push(EngineAction::UpdatePreedit {
                cursor_pos: preedit.chars().count() as u32,
                text: preedit.to_string(),
                visible: true,
                mode: IBUS_ENGINE_PREEDIT_COMMIT,
            });
            PlannedActions {
                immediate,
                next_preedit: Some(preedit.to_string()),
                deferred_preedit: None,
            }
        }
        None => PlannedActions {
            immediate,
            next_preedit: prev_preedit.map(str::to_string),
            deferred_preedit: None,
        },
    }
}

/// Plans signals to clear a stale preedit when the daemon disconnects mid-composition
/// (Fail-Open) or during `FocusOut`/`Reset`/`Disable` silent resets.
pub fn plan_fail_open_clear(prev_preedit: Option<&str>) -> (Vec<EngineAction>, Option<String>) {
    if prev_preedit.is_some() {
        (
            vec![
                EngineAction::UpdatePreedit {
                    text: String::new(),
                    cursor_pos: 0,
                    visible: false,
                    mode: IBUS_ENGINE_PREEDIT_CLEAR,
                },
                EngineAction::HidePreedit,
            ],
            None,
        )
    } else {
        (Vec::new(), None)
    }
}

/// Plans signals for `FocusOut` / `Reset` / `Disable` silent resets.
///
/// Because `UpdatePreeditText` uses `IBUS_ENGINE_PREEDIT_COMMIT (1)`, `ibus-daemon`
/// and the client have already committed the live preedit before notifying the
/// engine. Re-emitting `CommitText` here would double-commit, so only an empty
/// invisible `UpdatePreedit` + `HidePreedit` are emitted whenever a preedit was
/// visible (including after a Fail-Open disconnect).
pub fn plan_silent_reset_actions(
    _resp: &KeyResponse,
    prev_preedit: Option<&str>,
) -> (Vec<EngineAction>, Option<String>) {
    plan_fail_open_clear(prev_preedit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ibus_state_maps_modifiers_and_release_mask() {
        assert_eq!(parse_ibus_state(0), (Modifiers::empty(), true));
        assert_eq!(parse_ibus_state(IBUS_SHIFT_MASK), (Modifiers::SHIFT, true));
        assert_eq!(
            parse_ibus_state(IBUS_LOCK_MASK),
            (Modifiers::CAPS_LOCK, true)
        );
        assert_eq!(parse_ibus_state(IBUS_CONTROL_MASK), (Modifiers::CTRL, true));
        assert_eq!(parse_ibus_state(IBUS_MOD1_MASK), (Modifiers::ALT, true));
        assert_eq!(parse_ibus_state(IBUS_SUPER_MASK), (Modifiers::SUPER, true));
        assert_eq!(parse_ibus_state(IBUS_MOD4_MASK), (Modifiers::SUPER, true));
        assert_eq!(parse_ibus_state(IBUS_MOD5_MASK), (Modifiers::ALT_GR, true));
        // Mod2 (NumLock = 1 << 4) and raw Mod3 (1 << 5, often ScrollLock) must not
        // map to any shortcut modifier.
        assert_eq!(parse_ibus_state(1 << 4), (Modifiers::empty(), true));
        assert_eq!(parse_ibus_state(1 << 5), (Modifiers::empty(), true));

        assert_eq!(
            parse_ibus_state(IBUS_RELEASE_MASK),
            (Modifiers::empty(), false)
        );
        assert_eq!(
            parse_ibus_state(IBUS_CONTROL_MASK | IBUS_SHIFT_MASK | IBUS_RELEASE_MASK),
            (Modifiers::CTRL | Modifiers::SHIFT, false)
        );
        assert_eq!(
            parse_ibus_state(
                IBUS_SHIFT_MASK
                    | IBUS_LOCK_MASK
                    | IBUS_CONTROL_MASK
                    | IBUS_MOD1_MASK
                    | (1 << 5)
                    | IBUS_MOD5_MASK
                    | IBUS_SUPER_MASK
            ),
            (
                Modifiers::SHIFT
                    | Modifiers::CAPS_LOCK
                    | Modifiers::CTRL
                    | Modifiers::ALT
                    | Modifiers::ALT_GR
                    | Modifiers::SUPER,
                true
            )
        );
    }

    #[test]
    fn apply_level5_modifier_tracks_toggle_and_chord_identically_to_gtk_qt() {
        let mut held = false;

        let (mut mods, pressed) = parse_ibus_state(1 << 5);
        apply_level5_modifier(
            &mut held,
            protocol::keysym::ISO_LEVEL5_SHIFT,
            pressed,
            &mut mods,
        );
        assert!(held);
        assert_eq!(mods, Modifiers::LEVEL5);

        let (mut chord_mods, chord_pressed) = parse_ibus_state(1 << 5);
        apply_level5_modifier(&mut held, b'k' as u32, chord_pressed, &mut chord_mods);
        assert!(held);
        assert_eq!(chord_mods, Modifiers::LEVEL5);

        let (mut rel_mods, rel_pressed) = parse_ibus_state(IBUS_RELEASE_MASK);
        apply_level5_modifier(
            &mut held,
            protocol::keysym::ISO_LEVEL5_SHIFT,
            rel_pressed,
            &mut rel_mods,
        );
        assert!(!held);
        assert_eq!(rel_mods, Modifiers::empty());

        let (mut next_mods, next_pressed) = parse_ibus_state(1 << 5);
        apply_level5_modifier(&mut held, b'r' as u32, next_pressed, &mut next_mods);
        assert!(!held);
        assert_eq!(next_mods, Modifiers::empty());
    }

    #[test]
    fn sensitive_content_purpose_detection() {
        assert_eq!(IBusInputPurpose::from_raw(5), Some(IBusInputPurpose::Url));
        assert_eq!(IBusInputPurpose::from_raw(6), Some(IBusInputPurpose::Email));
        assert_eq!(
            IBusInputPurpose::from_raw(8),
            Some(IBusInputPurpose::Password)
        );
        assert_eq!(IBusInputPurpose::from_raw(9), Some(IBusInputPurpose::Pin));
        assert_eq!(
            IBusInputPurpose::from_raw(10),
            Some(IBusInputPurpose::Terminal)
        );

        for raw in 0..=15 {
            let expected = matches!(raw, 8 | 9);
            assert_eq!(
                is_sensitive_purpose(raw),
                expected,
                "unexpected sensitivity for IBusInputPurpose={raw}"
            );
        }
    }

    #[test]
    fn ibus_wire_signatures_match_official_c_spec() {
        // IBusAttribute: (sa{sv}uuuu)
        let attr = build_ibus_attribute(IBUS_ATTR_TYPE_UNDERLINE, IBUS_ATTR_UNDERLINE_SINGLE, 0, 2)
            .expect("build IBusAttribute");
        assert_eq!(attr.signature().to_string(), "(sa{sv}uuuu)");

        // IBusAttrList (empty & populated): (sa{sv}av)
        let empty_list = build_ibus_attr_list(None).expect("build empty IBusAttrList");
        assert_eq!(empty_list.signature().to_string(), "(sa{sv}av)");
        let underlined_list = build_ibus_attr_list(Some(2)).expect("build underlined IBusAttrList");
        assert_eq!(underlined_list.signature().to_string(), "(sa{sv}av)");

        // IBusText: (sa{sv}sv)
        let commit_val = build_ibus_text("가", false).expect("build commit IBusText");
        assert_eq!(commit_val.value_signature().to_string(), "(sa{sv}sv)");
        let preedit_val = build_ibus_text("한글", true).expect("build preedit IBusText");
        assert_eq!(preedit_val.value_signature().to_string(), "(sa{sv}sv)");

        // Verify preedit attribute end_index uses Unicode char count (2), not UTF-8 byte len (6).
        let Value::Structure(text_struct) = preedit_val else {
            panic!("expected IBusText Structure");
        };
        let Value::Value(boxed_attr_list) = &text_struct.fields()[3] else {
            panic!("expected boxed IBusAttrList variant");
        };
        let Value::Structure(attr_list_struct) = boxed_attr_list.as_ref() else {
            panic!("expected IBusAttrList Structure");
        };
        let Value::Array(attrs_arr) = &attr_list_struct.fields()[2] else {
            panic!("expected av Array");
        };
        assert_eq!(attrs_arr.len(), 1);
        let Value::Value(boxed_attr) = &attrs_arr[0] else {
            panic!("expected variant inside av");
        };
        let Value::Structure(attr_struct) = boxed_attr.as_ref() else {
            panic!("expected IBusAttribute Structure");
        };
        assert_eq!(attr_struct.fields()[4], Value::U32(0));
        assert_eq!(attr_struct.fields()[5], Value::U32(2));

        // IBusEngineDesc: (sa{sv}ssssssssussssssss) — 19 fields
        let engine_desc = build_ibus_engine_desc().expect("build IBusEngineDesc");
        assert_eq!(engine_desc.fields().len(), 19);
        assert_eq!(
            engine_desc.signature().to_string(),
            "(sa{sv}ssssssssussssssss)"
        );

        // IBusComponent: (sa{sv}ssssssssavav) — 12 fields
        let comp_val = build_ibus_component("xuche-ibus-engine --ibus").expect("IBusComponent");
        assert_eq!(
            comp_val.value_signature().to_string(),
            "(sa{sv}ssssssssavav)"
        );
        let Value::Structure(comp_struct) = comp_val else {
            panic!("expected IBusComponent Structure");
        };
        assert_eq!(comp_struct.fields().len(), 12);
        let Value::Array(engines_arr) = &comp_struct.fields()[11] else {
            panic!("expected engines av array");
        };
        assert_eq!(engines_arr.len(), 1);
        let Value::Value(boxed_engine) = &engines_arr[0] else {
            panic!("expected variant element in engines av");
        };
        assert_eq!(
            boxed_engine.value_signature().to_string(),
            "(sa{sv}ssssssssussssssss)"
        );
    }

    #[test]
    fn plan_engine_actions_emits_4_arg_update_preedit_with_mode_commit() {
        // 도깨비불 (distinct preedit): CommitText before UpdatePreeditText (no pre-commit hide flicker).
        let dokkaebibul = KeyResponse {
            handled: true,
            commit: Some("가".into()),
            preedit: Some("나".into()),
        };
        assert_eq!(
            plan_engine_actions(&dokkaebibul, Some("간")),
            PlannedActions {
                immediate: vec![
                    EngineAction::Commit("가".into()),
                    EngineAction::UpdatePreedit {
                        text: "나".into(),
                        cursor_pos: 1,
                        visible: true,
                        mode: IBUS_ENGINE_PREEDIT_COMMIT,
                    },
                ],
                next_preedit: Some("나".into()),
                deferred_preedit: None,
            }
        );

        // Identical commit + preedit (e.g. ㄱ + ㄱ): commits and clears synchronously
        // so Mutter flushes done #1, then defers the identical new preedit for done #2.
        let repeated_jamo = KeyResponse {
            handled: true,
            commit: Some("ㄱ".into()),
            preedit: Some("ㄱ".into()),
        };
        assert_eq!(
            plan_engine_actions(&repeated_jamo, Some("ㄱ")),
            PlannedActions {
                immediate: vec![
                    EngineAction::Commit("ㄱ".into()),
                    EngineAction::UpdatePreedit {
                        text: String::new(),
                        cursor_pos: 0,
                        visible: false,
                        mode: IBUS_ENGINE_PREEDIT_CLEAR,
                    },
                ],
                next_preedit: None,
                deferred_preedit: Some("ㄱ".into()),
            }
        );

        // Multi-char Korean preedit cursor_pos uses char count (2), not UTF-8 byte length (6).
        let multi = KeyResponse {
            handled: true,
            commit: None,
            preedit: Some("한글".into()),
        };
        assert_eq!(
            plan_engine_actions(&multi, None),
            PlannedActions {
                immediate: vec![EngineAction::UpdatePreedit {
                    text: "한글".into(),
                    cursor_pos: 2,
                    visible: true,
                    mode: 1,
                }],
                next_preedit: Some("한글".into()),
                deferred_preedit: None,
            }
        );

        // Flush + bypass while visible: CommitText + single empty UpdatePreeditText(mode=0)
        // matching fcitx5 & ibus-hangul (no trailing HidePreeditText during ProcessKeyEvent).
        let flush = KeyResponse::flush_and_bypass("한".into());
        assert_eq!(
            plan_engine_actions(&flush, Some("한")),
            PlannedActions {
                immediate: vec![
                    EngineAction::Commit("한".into()),
                    EngineAction::UpdatePreedit {
                        text: String::new(),
                        cursor_pos: 0,
                        visible: false,
                        mode: IBUS_ENGINE_PREEDIT_CLEAR,
                    },
                ],
                next_preedit: None,
                deferred_preedit: None,
            }
        );

        // Empty preedit while visible: single empty UpdatePreeditText(mode=0).
        let clear = KeyResponse {
            handled: true,
            commit: None,
            preedit: Some(String::new()),
        };
        assert_eq!(
            plan_engine_actions(&clear, Some("ㄱ")),
            PlannedActions {
                immediate: vec![EngineAction::UpdatePreedit {
                    text: String::new(),
                    cursor_pos: 0,
                    visible: false,
                    mode: IBUS_ENGINE_PREEDIT_CLEAR,
                }],
                next_preedit: None,
                deferred_preedit: None,
            }
        );

        // Empty preedit when already hidden: skip redundant signals.
        assert_eq!(
            plan_engine_actions(&clear, None),
            PlannedActions {
                immediate: Vec::new(),
                next_preedit: None,
                deferred_preedit: None,
            }
        );

        // Pure bypass: no signals, preserves last_preedit.
        assert_eq!(
            plan_engine_actions(&KeyResponse::bypass(), None),
            PlannedActions {
                immediate: Vec::new(),
                next_preedit: None,
                deferred_preedit: None,
            }
        );
        assert_eq!(
            plan_engine_actions(&KeyResponse::bypass(), Some("가")),
            PlannedActions {
                immediate: Vec::new(),
                next_preedit: Some("가".into()),
                deferred_preedit: None,
            }
        );
    }

    #[test]
    fn plan_silent_reset_actions_hides_preedit_without_duplicate_commit() {
        let flush = KeyResponse::flush_and_bypass("한".into());
        assert_eq!(
            plan_silent_reset_actions(&flush, Some("한")),
            (
                vec![
                    EngineAction::UpdatePreedit {
                        text: String::new(),
                        cursor_pos: 0,
                        visible: false,
                        mode: IBUS_ENGINE_PREEDIT_CLEAR,
                    },
                    EngineAction::HidePreedit,
                ],
                None,
            )
        );
        assert_eq!(plan_silent_reset_actions(&flush, None), (Vec::new(), None));
        assert_eq!(
            plan_silent_reset_actions(&KeyResponse::bypass(), None),
            (Vec::new(), None)
        );
        // Fail-Open bypass on FocusOut/Reset while preedit was visible still clears stale preedit.
        assert_eq!(
            plan_silent_reset_actions(&KeyResponse::bypass(), Some("한")),
            plan_fail_open_clear(Some("한"))
        );
    }

    #[test]
    fn consumed_repeat_tracker_forwards_only_held_key_after_handled_to_bypass_transition() {
        let mut tracker = ConsumedRepeatTracker::default();

        // BackSpace pressed with empty preedit (handled=false) -> never forwarded synthetically.
        assert!(!tracker.on_key_result(14, 0xff08, true, false));
        assert!(!tracker.on_key_result(14, 0xff08, true, false));
        assert!(!tracker.on_key_result(14, 0xff08, false, false));

        // "ㅌㅌㅌㅌㅌ가" + hold BackSpace:
        // Tick 1 (가 -> ㄱ): handled=true -> recorded, not forwarded.
        assert!(!tracker.on_key_result(14, 0xff08, true, true));
        // Tick 2 (ㄱ -> ""): handled=true -> still recorded, not forwarded.
        assert!(!tracker.on_key_result(14, 0xff08, true, true));
        // Tick 3+ (empty preedit): handled=false while same key held -> forward!
        assert!(tracker.on_key_result(14, 0xff08, true, false));
        assert!(tracker.on_key_result(14, 0xff08, true, false));
        // Physical release clears tracking.
        assert!(!tracker.on_key_result(14, 0xff08, false, false));
        assert!(!tracker.on_key_result(14, 0xff08, true, false));

        // Pressing a different unhandled key (e.g. rollover Space) clears tracking without forwarding.
        assert!(!tracker.on_key_result(19, 0x72, true, true));
        assert!(!tracker.on_key_result(57, 0x20, true, false));
        assert!(!tracker.on_key_result(19, 0x72, true, false));

        // Reset clears tracking (FocusOut / Reset / Disable / disconnect).
        assert!(!tracker.on_key_result(14, 0xff08, true, true));
        tracker.reset();
        assert!(!tracker.on_key_result(14, 0xff08, true, false));

        // Releasing Shift before releasing a shifted key matches by hardware keycode.
        assert!(!tracker.on_key_result(19, b'R' as u32, true, true));
        assert!(!tracker.on_key_result(42, 0xffe1, false, false)); // Shift_L release doesn't clear
        assert!(!tracker.on_key_result(19, b'r' as u32, false, false)); // lowercase 'r' release clears
        assert!(!tracker.on_key_result(19, b'r' as u32, true, false));
    }
}
