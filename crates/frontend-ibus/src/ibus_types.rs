//! IBus D-Bus wire-format builders, modifier bitmask translation, and signal planning.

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

// IBusPreeditFocusMode: commit preedit on focus-out (used by UpdatePreeditTextWithMode).
pub const IBUS_PREEDIT_COMMIT: u32 = 1;

// IBusAttribute type/value constants for preedit underline styling.
pub const IBUS_ATTR_TYPE_UNDERLINE: u32 = 1;
pub const IBUS_ATTR_UNDERLINE_SINGLE: u32 = 1;

// IBusInputPurpose values that must always bypass IME composition.
pub const IBUS_INPUT_PURPOSE_PASSWORD: u32 = 5;
pub const IBUS_INPUT_PURPOSE_PIN: u32 = 6;

/// Returns `true` when the focused widget requests a password or PIN (must bypass IME).
pub const fn is_sensitive_purpose(purpose: u32) -> bool {
    matches!(
        purpose,
        IBUS_INPUT_PURPOSE_PASSWORD | IBUS_INPUT_PURPOSE_PIN
    )
}

/// Translates an IBus `state` bitmask into `(protocol::Modifiers, pressed)`.
///
/// `IBUS_RELEASE_MASK` (`1 << 30`) indicates a key-release event (`pressed = false`).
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

/// Builds an empty D-Bus `a{sv}` attachments dictionary required by all IBus serializables.
fn empty_attachments() -> HashMap<String, OwnedValue> {
    HashMap::new()
}

/// Builds an `IBusAttribute` struct with exact D-Bus signature `(sa{sv}uuuu)`.
///
/// `end_index` MUST be a Unicode character count (not UTF-8 byte length).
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
/// The attribute list MUST always be typed as `av` (array of variants), even
/// when empty, so GTK/Qt IBus clients never crash on deserialization.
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
/// When `underline` is true (preedit text), attaches a single underline
/// `IBusAttribute` spanning `0..text.chars().count()`.
pub fn build_ibus_text(text: &str, underline: bool) -> zbus::zvariant::Result<Value<'static>> {
    let char_len = text.chars().count() as u32;
    let attr_list = build_ibus_attr_list(underline.then_some(char_len))?;
    // OwnedValue implements Type with signature `v` -> single variant field `(sa{sv}sv)`.
    let attr_list_variant = OwnedValue::try_from(Value::from(attr_list))?;

    let ibus_text = StructureBuilder::new()
        .add_field("IBusText")
        .add_field(empty_attachments())
        .add_field(text.to_string())
        .add_field(attr_list_variant)
        .build()?;

    Ok(Value::from(ibus_text))
}

/// Ordered D-Bus signals to emit BEFORE `ProcessKeyEvent` returns `bool`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextSignal {
    Commit(String),
    UpdatePreedit {
        text: String,
        /// Unicode character count (`text.chars().count() as u32`).
        cursor_pos: u32,
        visible: bool,
    },
    HidePreedit,
}

/// Translates an atomic `KeyResponse` into the exact ordered sequence of IBus
/// D-Bus signals to emit prior to returning `handled`, along with the updated
/// `preedit_visible` state.
///
/// When clearing an active preedit (`Some("")` while `preedit_visible == true`),
/// emits an empty invisible `UpdatePreedit` BEFORE `HidePreedit` so Qt/GTK IBus
/// clients clear their cached preedit string buffer. Skips redundant clears when
/// `preedit_visible` is already `false`.
pub fn plan_signals(resp: &KeyResponse, preedit_visible: bool) -> (Vec<ContextSignal>, bool) {
    let mut signals = Vec::new();
    let mut next_visible = preedit_visible;

    if let Some(ref commit) = resp.commit {
        if !commit.is_empty() {
            signals.push(ContextSignal::Commit(commit.clone()));
        }
    }

    if let Some(ref preedit) = resp.preedit {
        if preedit.is_empty() {
            if preedit_visible {
                signals.push(ContextSignal::UpdatePreedit {
                    text: String::new(),
                    cursor_pos: 0,
                    visible: false,
                });
                signals.push(ContextSignal::HidePreedit);
            }
            next_visible = false;
        } else {
            signals.push(ContextSignal::UpdatePreedit {
                cursor_pos: preedit.chars().count() as u32,
                text: preedit.clone(),
                visible: true,
            });
            next_visible = true;
        }
    }

    (signals, next_visible)
}

/// Plans signals to clear a stale preedit when the daemon disconnects mid-composition
/// (Fail-Open), avoiding ghost underlines without disturbing normal modifier bypasses.
pub fn plan_fail_open_clear(preedit_visible: bool) -> (Vec<ContextSignal>, bool) {
    if preedit_visible {
        (
            vec![
                ContextSignal::UpdatePreedit {
                    text: String::new(),
                    cursor_pos: 0,
                    visible: false,
                },
                ContextSignal::HidePreedit,
            ],
            false,
        )
    } else {
        (Vec::new(), false)
    }
}

/// Plans D-Bus signals for `FocusOut` / `Reset` flush responses.
///
/// When `client_commit_preedit` is enabled (GTK3 `im-ibus.so`), the client
/// already auto-commits the preedit locally because we send `IBUS_PREEDIT_COMMIT`.
/// Emitting `CommitText` again here would double-commit, so only an empty
/// invisible `UpdatePreedit` + `HidePreedit` are emitted when a preedit was visible.
/// If `preedit_visible` is still `true` even after a Fail-Open `bypass()`, clears
/// the stale preedit unconditionally so focus loss/reset never leaves ghosts.
pub fn plan_flush_signals(
    resp: &KeyResponse,
    client_commit_preedit: bool,
    preedit_visible: bool,
) -> (Vec<ContextSignal>, bool) {
    if client_commit_preedit {
        plan_fail_open_clear(preedit_visible)
    } else if resp.preedit.is_none() && resp.commit.is_none() && preedit_visible {
        plan_fail_open_clear(true)
    } else {
        plan_signals(resp, preedit_visible)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ibus_state_maps_all_modifiers_and_release_mask() {
        assert_eq!(parse_ibus_state(0), (Modifiers::empty(), true));
        assert_eq!(parse_ibus_state(IBUS_SHIFT_MASK), (Modifiers::SHIFT, true));
        assert_eq!(
            parse_ibus_state(IBUS_LOCK_MASK),
            (Modifiers::CAPS_LOCK, true)
        );
        assert_eq!(parse_ibus_state(IBUS_CONTROL_MASK), (Modifiers::CTRL, true));
        assert_eq!(parse_ibus_state(IBUS_MOD1_MASK), (Modifiers::ALT, true));
        assert_eq!(parse_ibus_state(IBUS_SUPER_MASK), (Modifiers::SUPER, true));

        // Release mask (1 << 30) must yield pressed = false while preserving modifiers.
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
    fn ibus_wire_signatures_match_spec_exactly() {
        // IBusAttribute: (sa{sv}uuuu)
        let attr = build_ibus_attribute(IBUS_ATTR_TYPE_UNDERLINE, IBUS_ATTR_UNDERLINE_SINGLE, 0, 2)
            .expect("build IBusAttribute");
        assert_eq!(attr.signature().to_string(), "(sa{sv}uuuu)");

        // Empty IBusAttrList MUST still be (sa{sv}av), never (sa{sv}au)!
        let empty_list = build_ibus_attr_list(None).expect("build empty IBusAttrList");
        assert_eq!(empty_list.signature().to_string(), "(sa{sv}av)");

        // Populated IBusAttrList: (sa{sv}av)
        let underlined_list = build_ibus_attr_list(Some(2)).expect("build underlined IBusAttrList");
        assert_eq!(underlined_list.signature().to_string(), "(sa{sv}av)");

        // Commit IBusText: Value wrapping (sa{sv}sv)
        let commit_val = build_ibus_text("가", false).expect("build commit IBusText");
        assert_eq!(commit_val.value_signature().to_string(), "(sa{sv}sv)");

        // Preedit IBusText: Value wrapping (sa{sv}sv) with underline attr using Unicode char count
        let preedit_val = build_ibus_text("한글", true).expect("build preedit IBusText");
        assert_eq!(preedit_val.value_signature().to_string(), "(sa{sv}sv)");

        // Inspect inner attribute end_index == 2 (char count of "한글", NOT 6 UTF-8 bytes)
        let Value::Structure(text_struct) = preedit_val else {
            panic!("expected IBusText Structure");
        };
        let fields = text_struct.fields();
        assert_eq!(fields.len(), 4);
        let Value::Value(boxed_attr_list) = &fields[3] else {
            panic!("expected boxed IBusAttrList variant at field 3");
        };
        let Value::Structure(attr_list_struct) = boxed_attr_list.as_ref() else {
            panic!("expected IBusAttrList Structure");
        };
        assert_eq!(attr_list_struct.signature().to_string(), "(sa{sv}av)");
        let Value::Array(attrs_arr) = &attr_list_struct.fields()[2] else {
            panic!("expected av Array");
        };
        assert_eq!(attrs_arr.len(), 1);
        let Value::Value(boxed_attr) = &attrs_arr[0] else {
            panic!("expected variant element inside av");
        };
        let Value::Structure(attr_struct) = boxed_attr.as_ref() else {
            panic!("expected IBusAttribute Structure");
        };
        assert_eq!(attr_struct.signature().to_string(), "(sa{sv}uuuu)");
        assert_eq!(attr_struct.fields()[2], Value::U32(1)); // UNDERLINE
        assert_eq!(attr_struct.fields()[3], Value::U32(1)); // SINGLE
        assert_eq!(attr_struct.fields()[4], Value::U32(0)); // start_index
        assert_eq!(attr_struct.fields()[5], Value::U32(2)); // end_index == char count (2, not 6)
    }

    #[test]
    fn plan_signals_orders_commit_before_preedit_and_uses_char_count() {
        // 도깨비불: simultaneous commit("달") + preedit("가")
        let dokkaebibul = KeyResponse {
            handled: true,
            commit: Some("달".into()),
            preedit: Some("가".into()),
        };
        assert_eq!(
            plan_signals(&dokkaebibul, true),
            (
                vec![
                    ContextSignal::Commit("달".into()),
                    ContextSignal::UpdatePreedit {
                        text: "가".into(),
                        cursor_pos: 1,
                        visible: true,
                    },
                ],
                true,
            )
        );

        // Multi-character preedit uses Unicode char count (2), not UTF-8 bytes (6).
        let multi = KeyResponse {
            handled: true,
            commit: None,
            preedit: Some("한글".into()),
        };
        assert_eq!(
            plan_signals(&multi, false),
            (
                vec![ContextSignal::UpdatePreedit {
                    text: "한글".into(),
                    cursor_pos: 2,
                    visible: true,
                }],
                true,
            )
        );

        // Flush + bypass while preedit visible: CommitText, empty UpdatePreedit, then HidePreeditText.
        let flush = KeyResponse::flush_and_bypass("한".into());
        assert_eq!(
            plan_signals(&flush, true),
            (
                vec![
                    ContextSignal::Commit("한".into()),
                    ContextSignal::UpdatePreedit {
                        text: String::new(),
                        cursor_pos: 0,
                        visible: false,
                    },
                    ContextSignal::HidePreedit,
                ],
                false,
            )
        );

        // Empty preedit clear while visible: empty UpdatePreedit then HidePreeditText.
        let clear = KeyResponse {
            handled: true,
            commit: None,
            preedit: Some(String::new()),
        };
        assert_eq!(
            plan_signals(&clear, true),
            (
                vec![
                    ContextSignal::UpdatePreedit {
                        text: String::new(),
                        cursor_pos: 0,
                        visible: false,
                    },
                    ContextSignal::HidePreedit,
                ],
                false,
            )
        );

        // Empty preedit clear when already hidden: skip redundant signals.
        assert_eq!(plan_signals(&clear, false), (Vec::new(), false));

        // Pure bypass: no signals, preserves preedit_visible.
        assert_eq!(plan_signals(&KeyResponse::bypass(), false), (Vec::new(), false));
        assert_eq!(plan_signals(&KeyResponse::bypass(), true), (Vec::new(), true));
    }

    #[test]
    fn sensitive_content_purpose_detection() {
        assert!(!is_sensitive_purpose(0));
        assert!(is_sensitive_purpose(IBUS_INPUT_PURPOSE_PASSWORD));
        assert!(is_sensitive_purpose(IBUS_INPUT_PURPOSE_PIN));
        assert!(!is_sensitive_purpose(7));
        assert!(!is_sensitive_purpose(9));
    }

    #[test]
    fn plan_flush_signals_suppresses_commit_when_client_commit_preedit_enabled() {
        let flush = KeyResponse::flush_and_bypass("한".into());
        // With ClientCommitPreedit=true & visible: empty UpdatePreedit + HidePreedit only.
        assert_eq!(
            plan_flush_signals(&flush, true, true),
            (
                vec![
                    ContextSignal::UpdatePreedit {
                        text: String::new(),
                        cursor_pos: 0,
                        visible: false,
                    },
                    ContextSignal::HidePreedit,
                ],
                false,
            )
        );
        // With ClientCommitPreedit=true & already hidden: no redundant signals.
        assert_eq!(plan_flush_signals(&flush, true, false), (Vec::new(), false));
        // With ClientCommitPreedit=false & visible: Commit + empty UpdatePreedit + HidePreedit.
        assert_eq!(
            plan_flush_signals(&flush, false, true),
            (
                vec![
                    ContextSignal::Commit("한".into()),
                    ContextSignal::UpdatePreedit {
                        text: String::new(),
                        cursor_pos: 0,
                        visible: false,
                    },
                    ContextSignal::HidePreedit,
                ],
                false,
            )
        );
        // Empty bypass when already hidden emits nothing in both modes.
        assert_eq!(
            plan_flush_signals(&KeyResponse::bypass(), true, false),
            (Vec::new(), false)
        );
        assert_eq!(
            plan_flush_signals(&KeyResponse::bypass(), false, false),
            (Vec::new(), false)
        );
        // Fail-Open bypass on FocusOut/Reset while preedit was visible still clears stale preedit.
        assert_eq!(
            plan_flush_signals(&KeyResponse::bypass(), true, true),
            plan_fail_open_clear(true)
        );
        assert_eq!(
            plan_flush_signals(&KeyResponse::bypass(), false, true),
            plan_fail_open_clear(true)
        );
    }
}
