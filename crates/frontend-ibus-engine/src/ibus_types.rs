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
pub const IBUS_MOD4_MASK: u32 = 1 << 6; // Super on X11/GDK
pub const IBUS_SUPER_MASK: u32 = 1 << 26;
pub const IBUS_RELEASE_MASK: u32 = 1 << 30;

// IBusPreeditFocusMode for `org.freedesktop.IBus.Engine.UpdatePreeditText` (4th arg).
// Matches `ibus-hangul`: `COMMIT (1)` lets ibus-daemon/clients commit preedit
// synchronously at the old cursor position on FocusOut/Reset without dropping
// or misplacing the final Hangul syllable.
pub const IBUS_ENGINE_PREEDIT_COMMIT: u32 = 1;

// IBusAttribute type/value constants for preedit underline styling.
pub const IBUS_ATTR_TYPE_UNDERLINE: u32 = 1;
pub const IBUS_ATTR_UNDERLINE_SINGLE: u32 = 1;

// IBusInputPurpose values that must always bypass IME composition.
pub const IBUS_INPUT_PURPOSE_PASSWORD: u32 = 5;
pub const IBUS_INPUT_PURPOSE_PIN: u32 = 6;

pub const ENGINE_BUS_NAME: &str = "org.freedesktop.IBus.MyIme";
pub const ENGINE_NAME: &str = "my-ime";

/// Returns `true` when the focused widget requests a password or PIN (must bypass IME).
pub const fn is_sensitive_purpose(purpose: u32) -> bool {
    matches!(
        purpose,
        IBUS_INPUT_PURPOSE_PASSWORD | IBUS_INPUT_PURPOSE_PIN
    )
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
    let pressed = (state & IBUS_RELEASE_MASK) == 0;
    (mods, pressed)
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
        .add_field("My IME (Korean)") // 4: s (longname)
        .add_field("Modular Korean Hangul Input Method") // 5: s (description)
        .add_field("ko") // 6: s (language)
        .add_field("MIT") // 7: s (license)
        .add_field("my-ime") // 8: s (author)
        .add_field("preferences-desktop-keyboard") // 9: s (icon)
        .add_field("us") // 10: s (layout)
        .add_field(99u32) // 11: u (rank)
        .add_field("") // 12: s (hotkeys)
        .add_field("한") // 13: s (symbol)
        .add_field("") // 14: s (setup)
        .add_field("") // 15: s (layout_variant)
        .add_field("") // 16: s (layout_option)
        .add_field(env!("CARGO_PKG_VERSION")) // 17: s (version)
        .add_field("my-ime") // 18: s (textdomain)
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
        .add_field("my-ime") // 7: s (author)
        .add_field("https://github.com/my-ime/my-ime") // 8: s (homepage)
        .add_field(exec_command.to_string()) // 9: s (exec)
        .add_field("my-ime") // 10: s (textdomain)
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
        /// Always `IBUS_ENGINE_PREEDIT_COMMIT` (`1`).
        mode: u32,
    },
    HidePreedit,
}

/// Translates an atomic `KeyResponse` into the exact ordered sequence of IBus
/// Engine signals along with the updated `preedit_visible` state.
///
/// When clearing an active preedit (`Some("")` while `preedit_visible == true`),
/// emits an empty invisible `UpdatePreeditText` BEFORE `HidePreeditText` so
/// `BusInputContext` and clients clear their cached preedit text buffer. Skips
/// redundant clears when `preedit_visible` is already `false`.
pub fn plan_engine_actions(resp: &KeyResponse, preedit_visible: bool) -> (Vec<EngineAction>, bool) {
    let mut actions = Vec::new();
    let mut next_visible = preedit_visible;

    if let Some(ref commit) = resp.commit {
        if !commit.is_empty() {
            actions.push(EngineAction::Commit(commit.clone()));
        }
    }

    if let Some(ref preedit) = resp.preedit {
        if preedit.is_empty() {
            if preedit_visible {
                actions.push(EngineAction::UpdatePreedit {
                    text: String::new(),
                    cursor_pos: 0,
                    visible: false,
                    mode: IBUS_ENGINE_PREEDIT_COMMIT,
                });
                actions.push(EngineAction::HidePreedit);
            }
            next_visible = false;
        } else {
            actions.push(EngineAction::UpdatePreedit {
                cursor_pos: preedit.chars().count() as u32,
                text: preedit.clone(),
                visible: true,
                mode: IBUS_ENGINE_PREEDIT_COMMIT,
            });
            next_visible = true;
        }
    }

    (actions, next_visible)
}

/// Plans signals to clear a stale preedit when the daemon disconnects mid-composition
/// (Fail-Open) or during `FocusOut`/`Reset`/`Disable` silent resets.
pub fn plan_fail_open_clear(preedit_visible: bool) -> (Vec<EngineAction>, bool) {
    if preedit_visible {
        (
            vec![
                EngineAction::UpdatePreedit {
                    text: String::new(),
                    cursor_pos: 0,
                    visible: false,
                    mode: IBUS_ENGINE_PREEDIT_COMMIT,
                },
                EngineAction::HidePreedit,
            ],
            false,
        )
    } else {
        (Vec::new(), false)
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
    preedit_visible: bool,
) -> (Vec<EngineAction>, bool) {
    plan_fail_open_clear(preedit_visible)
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
                    | IBUS_SUPER_MASK
            ),
            (
                Modifiers::SHIFT
                    | Modifiers::CAPS_LOCK
                    | Modifiers::CTRL
                    | Modifiers::ALT
                    | Modifiers::SUPER,
                true
            )
        );
    }

    #[test]
    fn sensitive_content_purpose_detection() {
        assert!(!is_sensitive_purpose(0));
        assert!(is_sensitive_purpose(IBUS_INPUT_PURPOSE_PASSWORD));
        assert!(is_sensitive_purpose(IBUS_INPUT_PURPOSE_PIN));
        assert!(!is_sensitive_purpose(7));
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
        let comp_val = build_ibus_component("my-ime-ibus-engine --ibus").expect("IBusComponent");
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
        // 도깨비불: simultaneous commit + preedit -> CommitText before UpdatePreeditText(mode=1).
        let dokkaebibul = KeyResponse {
            handled: true,
            commit: Some("가".into()),
            preedit: Some("나".into()),
        };
        assert_eq!(
            plan_engine_actions(&dokkaebibul, true),
            (
                vec![
                    EngineAction::Commit("가".into()),
                    EngineAction::UpdatePreedit {
                        text: "나".into(),
                        cursor_pos: 1,
                        visible: true,
                        mode: IBUS_ENGINE_PREEDIT_COMMIT,
                    },
                ],
                true,
            )
        );

        // Multi-char Korean preedit cursor_pos uses char count (2), not UTF-8 byte length (6).
        let multi = KeyResponse {
            handled: true,
            commit: None,
            preedit: Some("한글".into()),
        };
        assert_eq!(
            plan_engine_actions(&multi, false),
            (
                vec![EngineAction::UpdatePreedit {
                    text: "한글".into(),
                    cursor_pos: 2,
                    visible: true,
                    mode: 1,
                }],
                true,
            )
        );

        // Flush + bypass while visible: CommitText, empty UpdatePreeditText, then HidePreeditText.
        let flush = KeyResponse::flush_and_bypass("한".into());
        assert_eq!(
            plan_engine_actions(&flush, true),
            (
                vec![
                    EngineAction::Commit("한".into()),
                    EngineAction::UpdatePreedit {
                        text: String::new(),
                        cursor_pos: 0,
                        visible: false,
                        mode: IBUS_ENGINE_PREEDIT_COMMIT,
                    },
                    EngineAction::HidePreedit,
                ],
                false,
            )
        );

        // Empty preedit while visible: empty UpdatePreeditText then HidePreeditText.
        let clear = KeyResponse {
            handled: true,
            commit: None,
            preedit: Some(String::new()),
        };
        assert_eq!(
            plan_engine_actions(&clear, true),
            (
                vec![
                    EngineAction::UpdatePreedit {
                        text: String::new(),
                        cursor_pos: 0,
                        visible: false,
                        mode: IBUS_ENGINE_PREEDIT_COMMIT,
                    },
                    EngineAction::HidePreedit,
                ],
                false,
            )
        );

        // Empty preedit when already hidden: skip redundant signals.
        assert_eq!(plan_engine_actions(&clear, false), (Vec::new(), false));

        // Pure bypass: no signals, preserves preedit_visible.
        assert_eq!(
            plan_engine_actions(&KeyResponse::bypass(), false),
            (Vec::new(), false)
        );
        assert_eq!(
            plan_engine_actions(&KeyResponse::bypass(), true),
            (Vec::new(), true)
        );
    }

    #[test]
    fn plan_silent_reset_actions_hides_preedit_without_duplicate_commit() {
        let flush = KeyResponse::flush_and_bypass("한".into());
        assert_eq!(
            plan_silent_reset_actions(&flush, true),
            (
                vec![
                    EngineAction::UpdatePreedit {
                        text: String::new(),
                        cursor_pos: 0,
                        visible: false,
                        mode: IBUS_ENGINE_PREEDIT_COMMIT,
                    },
                    EngineAction::HidePreedit,
                ],
                false,
            )
        );
        assert_eq!(
            plan_silent_reset_actions(&flush, false),
            (Vec::new(), false)
        );
        assert_eq!(
            plan_silent_reset_actions(&KeyResponse::bypass(), false),
            (Vec::new(), false)
        );
        // Fail-Open bypass on FocusOut/Reset while preedit was visible still clears stale preedit.
        assert_eq!(
            plan_silent_reset_actions(&KeyResponse::bypass(), true),
            plan_fail_open_clear(true)
        );
    }
}
