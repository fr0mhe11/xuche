//! IBus D-Bus wire-format builders, modifier bitmask translation, and signal planning.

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
pub const IBUS_SUPER_MASK: u32 = 1 << 26;
pub const IBUS_RELEASE_MASK: u32 = 1 << 30;

// IBusPreeditFocusMode (used by UpdatePreeditTextWithMode).
pub const IBUS_PREEDIT_CLEAR: u32 = 0;
pub const IBUS_PREEDIT_COMMIT: u32 = 1;

// IBus PostProcessKeyEvent `a(yv)` event tag bytes (from `libibus` `ibusinputcontext.c`).
pub const POST_PROCESS_COMMIT: u8 = b'c';
pub const POST_PROCESS_UPDATE_PREEDIT: u8 = b'u';
pub const POST_PROCESS_UPDATE_PREEDIT_WITH_MODE: u8 = b'm';
pub const POST_PROCESS_HIDE_PREEDIT: u8 = b'h';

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

/// Returns `true` when the focused widget requests a password or PIN (must bypass IME).
pub const fn is_sensitive_purpose(purpose: u32) -> bool {
    match IBusInputPurpose::from_raw(purpose) {
        Some(p) => p.is_sensitive(),
        None => false,
    }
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
/// Translates an atomic `KeyResponse` into ordered IBus signals plus updated `last_preedit`.
///
/// Emits `CommitText` before updating preedit so clients replace the active preedit
/// in-place without vanishing for a frame. When a commit is followed by an identical
/// preedit string (e.g. `ㄱ` + `ㄱ`), emits an intermediate empty invisible
/// `UpdatePreedit` to invalidate client/portal preedit caches without flicker.
pub fn plan_signals(
    resp: &KeyResponse,
    prev_preedit: Option<&str>,
) -> (Vec<ContextSignal>, Option<String>) {
    let mut signals = Vec::new();
    let mut committed = false;

    if let Some(ref commit) = resp.commit {
        if !commit.is_empty() {
            signals.push(ContextSignal::Commit(commit.clone()));
            committed = true;
        }
    }

    let next_preedit = match resp.preedit.as_deref() {
        Some("") => {
            if prev_preedit.is_some() {
                signals.push(ContextSignal::UpdatePreedit {
                    text: String::new(),
                    cursor_pos: 0,
                    visible: false,
                });
                signals.push(ContextSignal::HidePreedit);
            }
            None
        }
        Some(preedit) => {
            if committed && prev_preedit == Some(preedit) {
                signals.push(ContextSignal::UpdatePreedit {
                    text: String::new(),
                    cursor_pos: 0,
                    visible: false,
                });
            }
            signals.push(ContextSignal::UpdatePreedit {
                cursor_pos: preedit.chars().count() as u32,
                text: preedit.to_string(),
                visible: true,
            });
            Some(preedit.to_string())
        }
        None => prev_preedit.map(str::to_string),
    };

    (signals, next_preedit)
}

/// Plans signals to clear a stale preedit when the daemon disconnects mid-composition
/// (Fail-Open), avoiding ghost underlines without disturbing normal modifier bypasses.
pub fn plan_fail_open_clear(prev_preedit: Option<&str>) -> (Vec<ContextSignal>, Option<String>) {
    if prev_preedit.is_some() {
        (
            vec![
                ContextSignal::UpdatePreedit {
                    text: String::new(),
                    cursor_pos: 0,
                    visible: false,
                },
                ContextSignal::HidePreedit,
            ],
            None,
        )
    } else {
        (Vec::new(), None)
    }
}

/// Plans D-Bus signals for `FocusOut` / `Reset` flush responses.
///
/// When `client_commit_preedit` is enabled (GTK3 `im-ibus.so`), the client
/// already auto-commits the preedit locally because we send `IBUS_PREEDIT_COMMIT`.
/// Emitting `CommitText` again here would double-commit, so only an empty
/// invisible `UpdatePreedit` + `HidePreedit` are emitted when a preedit was visible.
/// If `prev_preedit` is still `Some` even after a Fail-Open `bypass()`, clears
/// the stale preedit unconditionally so focus loss/reset never leaves ghosts.
pub fn plan_flush_signals(
    resp: &KeyResponse,
    client_commit_preedit: bool,
    prev_preedit: Option<&str>,
) -> (Vec<ContextSignal>, Option<String>) {
    if client_commit_preedit
        || (resp.preedit.is_none() && resp.commit.is_none() && prev_preedit.is_some())
    {
        plan_fail_open_clear(prev_preedit)
    } else {
        plan_signals(resp, prev_preedit)
    }
}

/// Encodes ordered `ContextSignal`s into IBus `PostProcessKeyEvent` `a(yv)` entries.
///
/// `libibus` (`ibus_input_context_post_process_key_event`) deserializes every
/// entry's `v` payload via `ibus_serializable_deserialize_object` and checks
/// `IBUS_IS_TEXT(obj)` *before* switching on the tag byte:
/// - `'c'` (`Commit`): 1 entry `(b'c', IBusText(text))`
/// - `'u'` (`UpdatePreedit`, `use_with_mode=false`): 2 entries
///   `(b'u', IBusText(text, underline=visible))`, `(b'u', IBusText("{cursor_pos},{0|1}"))`
/// - `'m'` (`UpdatePreedit`, `use_with_mode=true`): 2 entries
///   `(b'm', IBusText(text, underline=visible))`, `(b'm', IBusText("{cursor_pos},{0|1},{mode}"))`
/// - `'h'` (`HidePreedit`): 1 entry `(b'h', IBusText(""))`
pub fn encode_post_process_events(
    signals: &[ContextSignal],
    use_with_mode: bool,
) -> zbus::zvariant::Result<Vec<(u8, OwnedValue)>> {
    let mut events = Vec::with_capacity(signals.len() * 2);
    for sig in signals {
        match sig {
            ContextSignal::Commit(text) => {
                let val = OwnedValue::try_from(build_ibus_text(text, false)?)?;
                events.push((POST_PROCESS_COMMIT, val));
            }
            ContextSignal::UpdatePreedit {
                text,
                cursor_pos,
                visible,
            } => {
                let text_val = OwnedValue::try_from(build_ibus_text(text, *visible)?)?;
                let vis_num = u8::from(*visible);
                if use_with_mode {
                    let mode = if *visible {
                        IBUS_PREEDIT_COMMIT
                    } else {
                        IBUS_PREEDIT_CLEAR
                    };
                    let meta = format!("{cursor_pos},{vis_num},{mode}");
                    let meta_val = OwnedValue::try_from(build_ibus_text(&meta, false)?)?;
                    events.push((POST_PROCESS_UPDATE_PREEDIT_WITH_MODE, text_val));
                    events.push((POST_PROCESS_UPDATE_PREEDIT_WITH_MODE, meta_val));
                } else {
                    let meta = format!("{cursor_pos},{vis_num}");
                    let meta_val = OwnedValue::try_from(build_ibus_text(&meta, false)?)?;
                    events.push((POST_PROCESS_UPDATE_PREEDIT, text_val));
                    events.push((POST_PROCESS_UPDATE_PREEDIT, meta_val));
                }
            }
            ContextSignal::HidePreedit => {
                let val = OwnedValue::try_from(build_ibus_text("", false)?)?;
                events.push((POST_PROCESS_HIDE_PREEDIT, val));
            }
        }
    }
    Ok(events)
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
        assert_eq!(parse_ibus_state(IBUS_MOD5_MASK), (Modifiers::ALT_GR, true));
        // Mod2 (NumLock = 1 << 4) and raw Mod3 (1 << 5, often ScrollLock) must not
        // map to any shortcut modifier.
        assert_eq!(parse_ibus_state(1 << 4), (Modifiers::empty(), true));
        assert_eq!(parse_ibus_state(1 << 5), (Modifiers::empty(), true));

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

        // 1. ISO_Level5_Shift Press sets held=true and LEVEL5 (for both self-toggle and chord).
        let (mut mods, pressed) = parse_ibus_state(1 << 5);
        apply_level5_modifier(
            &mut held,
            protocol::keysym::ISO_LEVEL5_SHIFT,
            pressed,
            &mut mods,
        );
        assert!(held);
        assert_eq!(mods, Modifiers::LEVEL5);

        // 2. Chord: regular key while ISO_Level5_Shift is held receives LEVEL5.
        let (mut chord_mods, chord_pressed) = parse_ibus_state(1 << 5);
        apply_level5_modifier(&mut held, b'k' as u32, chord_pressed, &mut chord_mods);
        assert!(held);
        assert_eq!(chord_mods, Modifiers::LEVEL5);

        // 3. ISO_Level5_Shift Release clears held=false and removes LEVEL5.
        let (mut rel_mods, rel_pressed) = parse_ibus_state(IBUS_RELEASE_MASK);
        apply_level5_modifier(
            &mut held,
            protocol::keysym::ISO_LEVEL5_SHIFT,
            rel_pressed,
            &mut rel_mods,
        );
        assert!(!held);
        assert_eq!(rel_mods, Modifiers::empty());

        // 4. Subsequent regular key with raw Mod3 (ScrollLock) active has no LEVEL5.
        let (mut next_mods, next_pressed) = parse_ibus_state(1 << 5);
        apply_level5_modifier(&mut held, b'r' as u32, next_pressed, &mut next_mods);
        assert!(!held);
        assert_eq!(next_mods, Modifiers::empty());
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
        // 도깨비불 (distinct preedit): CommitText before UpdatePreedit (flicker-free).
        let dokkaebibul = KeyResponse {
            handled: true,
            commit: Some("달".into()),
            preedit: Some("가".into()),
        };
        assert_eq!(
            plan_signals(&dokkaebibul, Some("닭")),
            (
                vec![
                    ContextSignal::Commit("달".into()),
                    ContextSignal::UpdatePreedit {
                        text: "가".into(),
                        cursor_pos: 1,
                        visible: true,
                    },
                ],
                Some("가".into()),
            )
        );

        // Identical commit + preedit (ㄱ + ㄱ): invalidate cached preedit after CommitText.
        let repeated_jamo = KeyResponse {
            handled: true,
            commit: Some("ㄱ".into()),
            preedit: Some("ㄱ".into()),
        };
        assert_eq!(
            plan_signals(&repeated_jamo, Some("ㄱ")),
            (
                vec![
                    ContextSignal::Commit("ㄱ".into()),
                    ContextSignal::UpdatePreedit {
                        text: String::new(),
                        cursor_pos: 0,
                        visible: false,
                    },
                    ContextSignal::UpdatePreedit {
                        text: "ㄱ".into(),
                        cursor_pos: 1,
                        visible: true,
                    },
                ],
                Some("ㄱ".into()),
            )
        );

        // Multi-character preedit uses Unicode char count (2), not UTF-8 bytes (6).
        let multi = KeyResponse {
            handled: true,
            commit: None,
            preedit: Some("한글".into()),
        };
        assert_eq!(
            plan_signals(&multi, None),
            (
                vec![ContextSignal::UpdatePreedit {
                    text: "한글".into(),
                    cursor_pos: 2,
                    visible: true,
                }],
                Some("한글".into()),
            )
        );

        // Flush + bypass while preedit visible: CommitText, empty UpdatePreedit, then HidePreedit.
        let flush = KeyResponse::flush_and_bypass("한".into());
        assert_eq!(
            plan_signals(&flush, Some("한")),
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
                None,
            )
        );

        // Empty preedit clear while visible: empty UpdatePreedit then HidePreeditText.
        let clear = KeyResponse {
            handled: true,
            commit: None,
            preedit: Some(String::new()),
        };
        assert_eq!(
            plan_signals(&clear, Some("ㄱ")),
            (
                vec![
                    ContextSignal::UpdatePreedit {
                        text: String::new(),
                        cursor_pos: 0,
                        visible: false,
                    },
                    ContextSignal::HidePreedit,
                ],
                None,
            )
        );

        // Empty preedit clear when already hidden: skip redundant signals.
        assert_eq!(plan_signals(&clear, None), (Vec::new(), None));

        // Pure bypass: no signals, preserves last_preedit.
        assert_eq!(
            plan_signals(&KeyResponse::bypass(), None),
            (Vec::new(), None)
        );
        assert_eq!(
            plan_signals(&KeyResponse::bypass(), Some("가")),
            (Vec::new(), Some("가".into()))
        );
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
    fn plan_flush_signals_suppresses_commit_when_client_commit_preedit_enabled() {
        let flush = KeyResponse::flush_and_bypass("한".into());
        // With ClientCommitPreedit=true & visible: empty UpdatePreedit + HidePreedit only.
        assert_eq!(
            plan_flush_signals(&flush, true, Some("한")),
            (
                vec![
                    ContextSignal::UpdatePreedit {
                        text: String::new(),
                        cursor_pos: 0,
                        visible: false,
                    },
                    ContextSignal::HidePreedit,
                ],
                None,
            )
        );
        // With ClientCommitPreedit=true & already hidden: no redundant signals.
        assert_eq!(plan_flush_signals(&flush, true, None), (Vec::new(), None));
        // With ClientCommitPreedit=false & visible: Commit + empty UpdatePreedit + HidePreedit.
        assert_eq!(
            plan_flush_signals(&flush, false, Some("한")),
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
                None,
            )
        );
        // Empty bypass when already hidden emits nothing in both modes.
        assert_eq!(
            plan_flush_signals(&KeyResponse::bypass(), true, None),
            (Vec::new(), None)
        );
        assert_eq!(
            plan_flush_signals(&KeyResponse::bypass(), false, None),
            (Vec::new(), None)
        );
        // Fail-Open bypass on FocusOut/Reset while preedit was visible still clears stale preedit.
        assert_eq!(
            plan_flush_signals(&KeyResponse::bypass(), true, Some("한")),
            plan_fail_open_clear(Some("한"))
        );
        assert_eq!(
            plan_flush_signals(&KeyResponse::bypass(), false, Some("한")),
            plan_fail_open_clear(Some("한"))
        );
    }

    fn extract_ibus_text_str(val: &OwnedValue) -> String {
        let raw: &Value<'_> = val;
        assert_eq!(raw.value_signature().to_string(), "(sa{sv}sv)");
        let Value::Structure(s) = raw else {
            panic!("expected IBusText Structure");
        };
        assert_eq!(s.fields()[0], Value::from("IBusText"));
        let Value::Str(text) = &s.fields()[2] else {
            panic!("expected Str field in IBusText");
        };
        text.to_string()
    }

    #[test]
    fn encode_post_process_events_matches_libibus_wire_protocol() {
        use zbus::zvariant::Type;

        // PostProcessKeyEvent inner value MUST be `a(yv)`, never `(a(yv))`.
        assert_eq!(Vec::<(u8, OwnedValue)>::SIGNATURE.to_string(), "a(yv)");

        // Flush sequence on Space ("ㄴㅇ|" + Space): Commit("ㅇ"), clear UpdatePreedit, HidePreedit.
        let flush_signals = vec![
            ContextSignal::Commit("ㅇ".into()),
            ContextSignal::UpdatePreedit {
                text: String::new(),
                cursor_pos: 0,
                visible: false,
            },
            ContextSignal::HidePreedit,
        ];

        // GTK4 / ClientCommitPreedit=true uses `'m'` with "cursor,visible,mode".
        let with_mode = encode_post_process_events(&flush_signals, true).expect("encode with mode");
        assert_eq!(with_mode.len(), 4);
        assert_eq!(with_mode[0].0, b'c');
        assert_eq!(extract_ibus_text_str(&with_mode[0].1), "ㅇ");
        assert_eq!(with_mode[1].0, b'm');
        assert_eq!(extract_ibus_text_str(&with_mode[1].1), "");
        assert_eq!(with_mode[2].0, b'm');
        assert_eq!(extract_ibus_text_str(&with_mode[2].1), "0,0,0");
        assert_eq!(with_mode[3].0, b'h');
        assert_eq!(extract_ibus_text_str(&with_mode[3].1), "");

        // Visible preedit with mode uses IBUS_PREEDIT_COMMIT (1).
        let active_preedit = vec![ContextSignal::UpdatePreedit {
            text: "한글".into(),
            cursor_pos: 2,
            visible: true,
        }];
        let active_with_mode =
            encode_post_process_events(&active_preedit, true).expect("encode active with mode");
        assert_eq!(active_with_mode.len(), 2);
        assert_eq!(active_with_mode[0].0, b'm');
        assert_eq!(extract_ibus_text_str(&active_with_mode[0].1), "한글");
        assert_eq!(active_with_mode[1].0, b'm');
        assert_eq!(extract_ibus_text_str(&active_with_mode[1].1), "2,1,1");

        // ClientCommitPreedit=false uses `'u'` with "cursor,visible".
        let without_mode =
            encode_post_process_events(&active_preedit, false).expect("encode without mode");
        assert_eq!(without_mode.len(), 2);
        assert_eq!(without_mode[0].0, b'u');
        assert_eq!(extract_ibus_text_str(&without_mode[0].1), "한글");
        assert_eq!(without_mode[1].0, b'u');
        assert_eq!(extract_ibus_text_str(&without_mode[1].1), "2,1");
    }
}
