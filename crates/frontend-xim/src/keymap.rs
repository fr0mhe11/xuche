//! X11 modifier/keymap translation (with dynamic `GetModifierMapping`, XKB group
//! selection, `NumLock` keypad level, and `AltGr`/`Mode_switch`) and XIM
//! `PreeditDraw` Unicode-character lifecycle tracking.

use protocol::Modifiers;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::ConnectionExt;

// Standard X11 KeyButMask bits.
pub const X11_SHIFT_MASK: u16 = 1 << 0;
pub const X11_LOCK_MASK: u16 = 1 << 1;
pub const X11_CONTROL_MASK: u16 = 1 << 2;
pub const X11_MOD1_MASK: u16 = 1 << 3;
pub const X11_MOD2_MASK: u16 = 1 << 4;
pub const X11_MOD4_MASK: u16 = 1 << 6;
pub const X11_MOD5_MASK: u16 = 1 << 7;

// X11 keysyms used to resolve dynamic Mod1..Mod5 modifier bindings.
const XK_MODE_SWITCH: u32 = 0xff7e;
const XK_NUM_LOCK: u32 = 0xff7f;
const XK_ISO_LEVEL3_SHIFT: u32 = 0xfe03;
const XK_ISO_LEVEL5_SHIFT: u32 = 0xfe11;
const XK_ALT_L: u32 = 0xffe9;
const XK_ALT_R: u32 = 0xffea;
const XK_SUPER_L: u32 = 0xffeb;
const XK_SUPER_R: u32 = 0xffec;

// X11 Keypad keysym range (`XK_KP_Space` ..= `XK_KP_Equal`).
const XK_KP_FIRST: u32 = 0xff80;
const XK_KP_LAST: u32 = 0xffbd;

/// X11 keycodes match XKB keycodes (evdev + 8); normalize back to evdev range.
pub const fn normalize_x11_keycode(x11_keycode: u8) -> u32 {
    (x11_keycode as u32).saturating_sub(8)
}

/// Dynamic bitmask assignments for `Mod1..Mod5` resolved via `GetModifierMapping`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModifierMap {
    pub alt_mask: u16,
    pub super_mask: u16,
    pub num_lock_mask: u16,
    pub mode_switch_mask: u16,
    /// Dynamically resolved from `XK_ISO_LEVEL5_SHIFT`; defaults to `0` so
    /// `Mod3` bound to `Scroll_Lock` never causes permanent Hangul bypass.
    pub level5_mask: u16,
}

impl Default for ModifierMap {
    fn default() -> Self {
        Self {
            alt_mask: X11_MOD1_MASK,
            super_mask: X11_MOD4_MASK,
            num_lock_mask: X11_MOD2_MASK,
            mode_switch_mask: X11_MOD5_MASK,
            level5_mask: 0,
        }
    }
}

impl ModifierMap {
    /// Derives `Alt`, `Super`, `NumLock`, `Mode_switch`/`AltGr`, and `Level5` masks
    /// from an X11 `GetModifierMapping` reply (8 rows: Shift, Lock, Control, Mod1..Mod5).
    pub fn from_raw(keycodes_per_modifier: u8, keycodes: &[u8], keymap: &X11Keymap) -> Self {
        let per_mod = usize::from(keycodes_per_modifier);
        if per_mod == 0 {
            return Self::default();
        }

        let mut alt_mask = 0u16;
        let mut super_mask = 0u16;
        let mut num_lock_mask = 0u16;
        let mut mode_switch_mask = 0u16;
        let mut level5_mask = 0u16;

        // Rows 3..=7 correspond to Mod1 (1<<3) .. Mod5 (1<<7).
        for mod_idx in 3..8usize {
            let bit = 1u16 << mod_idx;
            let start = mod_idx.saturating_mul(per_mod);
            let Some(row) = keycodes.get(start..start.saturating_add(per_mod)) else {
                break;
            };
            for &kc in row {
                if kc == 0 {
                    continue;
                }
                for &sym in keymap.row_keysyms(kc) {
                    match sym {
                        XK_ALT_L | XK_ALT_R => alt_mask |= bit,
                        XK_SUPER_L | XK_SUPER_R => super_mask |= bit,
                        XK_NUM_LOCK => num_lock_mask |= bit,
                        XK_MODE_SWITCH | XK_ISO_LEVEL3_SHIFT => mode_switch_mask |= bit,
                        XK_ISO_LEVEL5_SHIFT => level5_mask |= bit,
                        _ => {}
                    }
                }
            }
        }

        let defaults = Self::default();
        Self {
            alt_mask: if alt_mask != 0 {
                alt_mask
            } else {
                defaults.alt_mask
            },
            super_mask: if super_mask != 0 {
                super_mask
            } else {
                defaults.super_mask
            },
            num_lock_mask: if num_lock_mask != 0 {
                num_lock_mask
            } else {
                defaults.num_lock_mask
            },
            mode_switch_mask: if mode_switch_mask != 0 {
                mode_switch_mask
            } else {
                defaults.mode_switch_mask
            },
            level5_mask,
        }
    }
}

/// Converts an X11 `KeyPressEvent::state` bitmask into `protocol::Modifiers`
/// using the active `ModifierMap`.
pub const fn parse_x11_modifiers_with_map(state: u16, map: &ModifierMap) -> Modifiers {
    let mut mods = Modifiers::empty();
    if state & X11_SHIFT_MASK != 0 {
        mods = mods.union(Modifiers::SHIFT);
    }
    if state & X11_LOCK_MASK != 0 {
        mods = mods.union(Modifiers::CAPS_LOCK);
    }
    if state & X11_CONTROL_MASK != 0 {
        mods = mods.union(Modifiers::CTRL);
    }
    if state & map.alt_mask != 0 {
        mods = mods.union(Modifiers::ALT);
    }
    if state & map.super_mask != 0 {
        mods = mods.union(Modifiers::SUPER);
    }
    if state & map.mode_switch_mask != 0 {
        mods = mods.union(Modifiers::ALT_GR);
    }
    if state & map.level5_mask != 0 {
        mods = mods.union(Modifiers::LEVEL5);
    }
    mods
}

/// Converts an X11 `KeyPressEvent::state` bitmask using standard Mod1/Mod4/Mod5 defaults.
#[cfg(test)]
pub const fn parse_x11_modifiers(state: u16) -> Modifiers {
    parse_x11_modifiers_with_map(
        state,
        &ModifierMap {
            alt_mask: X11_MOD1_MASK,
            super_mask: X11_MOD4_MASK,
            num_lock_mask: X11_MOD2_MASK,
            mode_switch_mask: X11_MOD5_MASK,
            level5_mask: 0,
        },
    )
}

const fn is_keypad_keysym(keysym: u32) -> bool {
    keysym >= XK_KP_FIRST && keysym <= XK_KP_LAST
}

const fn apply_caps_lock_ascii(keysym: u32) -> u32 {
    if keysym >= b'a' as u32 && keysym <= b'z' as u32 {
        keysym - (b'a' - b'A') as u32
    } else {
        keysym
    }
}

/// Cached X11 keyboard & modifier mapping obtained via `GetKeyboardMapping` +
/// `GetModifierMapping`.
#[derive(Debug, Clone, Default)]
pub struct X11Keymap {
    min_keycode: u8,
    keysyms_per_keycode: u8,
    keysyms: Vec<u32>,
    modifier_map: ModifierMap,
}

impl X11Keymap {
    pub fn from_raw(min_keycode: u8, keysyms_per_keycode: u8, keysyms: Vec<u32>) -> Self {
        Self {
            min_keycode,
            keysyms_per_keycode,
            keysyms,
            modifier_map: ModifierMap::default(),
        }
    }

    #[cfg(test)]
    pub fn with_modifier_map(mut self, modifier_map: ModifierMap) -> Self {
        self.modifier_map = modifier_map;
        self
    }

    pub fn load_from_connection(conn: &impl Connection) -> Result<Self, String> {
        let setup = conn.setup();
        let min_kc = setup.min_keycode;
        let max_kc = setup.max_keycode;
        let count = max_kc.saturating_sub(min_kc).saturating_add(1);
        let reply = conn
            .get_keyboard_mapping(min_kc, count)
            .map_err(|err| format!("GetKeyboardMapping request failed: {err}"))?
            .reply()
            .map_err(|err| format!("GetKeyboardMapping reply failed: {err}"))?;

        let mut map = Self::from_raw(min_kc, reply.keysyms_per_keycode, reply.keysyms);

        // Best-effort dynamic modifier mapping (falls back to standard Mod1/2/4/5).
        if let Ok(cookie) = conn.get_modifier_mapping() {
            if let Ok(mod_reply) = cookie.reply() {
                map.modifier_map = ModifierMap::from_raw(
                    mod_reply.keycodes_per_modifier(),
                    &mod_reply.keycodes,
                    &map,
                );
            }
        }

        Ok(map)
    }

    pub const fn parse_modifiers(&self, raw_state: u16) -> Modifiers {
        parse_x11_modifiers_with_map(raw_state, &self.modifier_map)
    }

    fn row_keysyms(&self, x11_keycode: u8) -> &[u32] {
        if x11_keycode < self.min_keycode || self.keysyms_per_keycode == 0 {
            return &[];
        }
        let per_kc = usize::from(self.keysyms_per_keycode);
        let start = usize::from(x11_keycode - self.min_keycode).saturating_mul(per_kc);
        let end = start.saturating_add(per_kc);
        self.keysyms.get(start..end).unwrap_or(&[])
    }

    fn group_pair(row: &[u32], group: usize) -> (u32, u32) {
        let base_col = group.saturating_mul(2);
        let c0 = row.get(base_col).copied().unwrap_or(0);
        let c1 = row.get(base_col + 1).copied().unwrap_or(0);
        if c0 != 0 || c1 != 0 {
            return (c0, c1);
        }
        // Fallback to Group 0 when higher group has no defined keysyms.
        (
            row.first().copied().unwrap_or(0),
            row.get(1).copied().unwrap_or(0),
        )
    }

    /// Resolves an X11 keysym for `(x11_keycode, raw_state)` following X11 Core /
    /// XKB compatibility rules:
    /// - Selects XKB layout group from bits 13..14 (`(raw_state >> 13) & 0x3`),
    ///   shifting by +1 group when `Mode_switch` / `AltGr` is active.
    /// - Handles `NumLock` (`num_lock_mask`) on keypad keysyms (`XK_KP_*`),
    ///   with `Shift` inverting `NumLock` per X11 spec §12.7.
    /// - Falls back to unshifted column when the shifted column is `0` (`NoSymbol`).
    /// - Applies `CapsLock` uppercase conversion to unshifted ASCII letters.
    pub fn lookup_keysym_with_state(&self, x11_keycode: u8, raw_state: u16) -> u32 {
        let row = self.row_keysyms(x11_keycode);
        if row.is_empty() {
            return 0;
        }

        let xkb_group = usize::from((raw_state >> 13) & 0x3);
        let mode_switch = (raw_state & self.modifier_map.mode_switch_mask) != 0;
        let effective_group = if mode_switch {
            xkb_group.saturating_add(1)
        } else {
            xkb_group
        };

        let (col0, col1) = Self::group_pair(row, effective_group);
        let shift = (raw_state & X11_SHIFT_MASK) != 0;
        let caps = (raw_state & X11_LOCK_MASK) != 0;
        let num_lock = (raw_state & self.modifier_map.num_lock_mask) != 0;

        if is_keypad_keysym(col0) || is_keypad_keysym(col1) {
            let want_shifted = shift ^ num_lock;
            return if want_shifted && col1 != 0 {
                col1
            } else {
                col0
            };
        }

        if shift {
            if col1 != 0 {
                return col1;
            }
            return col0;
        }

        if caps {
            return apply_caps_lock_ascii(col0);
        }

        col0
    }
}

/// Planned XIM `PreeditDraw` replacement frame using Unicode character counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreeditDrawPlan {
    pub send_start: bool,
    pub send_done: bool,
    pub chg_first: u32,
    /// Previous preedit length in Unicode characters to replace.
    pub chg_length: u32,
    /// Caret position in Unicode characters.
    pub caret: u32,
    /// Number of underline feedback entries (equals Unicode character count).
    pub feedback_len: u32,
    pub text: String,
}

/// Tracks wire-emitted per-IC preedit character count and `preedit_started` lifecycle.
///
/// Mutated strictly when `PreeditStart`/`PreeditDraw`/`PreeditDone` frames are
/// emitted to the X11 wire (never ahead of queued sync barriers).
#[derive(Debug, Clone, Default)]
pub struct PreeditTracker {
    supports_callbacks: bool,
    prev_preedit_chars: usize,
    preedit_started: bool,
}

impl PreeditTracker {
    pub const fn new(supports_callbacks: bool) -> Self {
        Self {
            supports_callbacks,
            prev_preedit_chars: 0,
            preedit_started: false,
        }
    }

    pub const fn supports_callbacks(&self) -> bool {
        self.supports_callbacks
    }

    pub const fn is_active(&self) -> bool {
        self.preedit_started
    }

    #[cfg(test)]
    pub const fn prev_preedit_chars(&self) -> usize {
        self.prev_preedit_chars
    }

    /// Disables On-The-Spot preedit callbacks (e.g. if client rejects `PreeditStart`
    /// with `return_value == 0`).
    pub fn disable_callbacks(&mut self) {
        self.supports_callbacks = false;
        self.prev_preedit_chars = 0;
        self.preedit_started = false;
    }

    /// Plans the wire `PreeditDrawPlan` for setting preedit to `text` (`""` clears).
    ///
    /// Returns `None` for non-callback styles or when clearing an already-inactive preedit.
    pub fn plan_text(&mut self, text: &str) -> Option<PreeditDrawPlan> {
        if !self.supports_callbacks {
            return None;
        }
        if text.is_empty() {
            self.plan_clear()
        } else {
            Some(self.plan_non_empty(text))
        }
    }

    /// Resets wire preedit tracking (used on `ResetIC`), returning a clear plan
    /// if a `PREEDIT_CALLBACKS` session was actively displayed on the client.
    pub fn reset(&mut self) -> Option<PreeditDrawPlan> {
        if self.supports_callbacks {
            self.plan_clear()
        } else {
            self.prev_preedit_chars = 0;
            self.preedit_started = false;
            None
        }
    }

    fn plan_clear(&mut self) -> Option<PreeditDrawPlan> {
        if !self.preedit_started {
            self.prev_preedit_chars = 0;
            return None;
        }
        let plan = PreeditDrawPlan {
            send_start: false,
            send_done: true,
            chg_first: 0,
            chg_length: self.prev_preedit_chars as u32,
            caret: 0,
            feedback_len: 0,
            text: String::new(),
        };
        self.prev_preedit_chars = 0;
        self.preedit_started = false;
        Some(plan)
    }

    fn plan_non_empty(&mut self, text: &str) -> PreeditDrawPlan {
        let char_count = text.chars().count();
        let send_start = !self.preedit_started;
        let plan = PreeditDrawPlan {
            send_start,
            send_done: false,
            chg_first: 0,
            chg_length: self.prev_preedit_chars as u32,
            caret: char_count as u32,
            feedback_len: char_count as u32,
            text: text.to_string(),
        };
        self.prev_preedit_chars = char_count;
        self.preedit_started = true;
        plan
    }
}

#[cfg(test)]
mod tests {
    use protocol::keysym;

    use super::*;

    const XK_KP_END: u32 = 0xff9c;
    const XK_KP_1: u32 = 0xffb1;

    #[test]
    fn x11_modifiers_and_keycode_normalization() {
        assert_eq!(parse_x11_modifiers(0), Modifiers::empty());
        assert_eq!(parse_x11_modifiers(X11_SHIFT_MASK), Modifiers::SHIFT);
        assert_eq!(parse_x11_modifiers(X11_LOCK_MASK), Modifiers::CAPS_LOCK);
        assert_eq!(parse_x11_modifiers(X11_CONTROL_MASK), Modifiers::CTRL);
        assert_eq!(parse_x11_modifiers(X11_MOD1_MASK), Modifiers::ALT);
        assert_eq!(parse_x11_modifiers(X11_MOD4_MASK), Modifiers::SUPER);
        assert_eq!(parse_x11_modifiers(X11_MOD5_MASK), Modifiers::ALT_GR);
        // Unbound Mod3 (1 << 5, e.g. ScrollLock) must not map to LEVEL5 by default.
        assert_eq!(parse_x11_modifiers(1 << 5), Modifiers::empty());
        assert_eq!(
            parse_x11_modifiers(
                X11_SHIFT_MASK
                    | X11_LOCK_MASK
                    | X11_CONTROL_MASK
                    | X11_MOD1_MASK
                    | X11_MOD4_MASK
                    | X11_MOD5_MASK
            ),
            Modifiers::SHIFT
                | Modifiers::CAPS_LOCK
                | Modifiers::CTRL
                | Modifiers::ALT
                | Modifiers::SUPER
                | Modifiers::ALT_GR
        );

        assert_eq!(normalize_x11_keycode(27), 19);
        assert_eq!(normalize_x11_keycode(8), 0);
        assert_eq!(normalize_x11_keycode(3), 0);
    }

    #[test]
    fn keymap_handles_shift_caps_numlock_multigroup_and_altgr() {
        // min_keycode = 20, keysyms_per_keycode = 4 (Group 0: cols 0..1, Group 1/AltGr: cols 2..3):
        // kc 20: ['r', 'R', 'q', 'Q']
        // kc 21: [Hangul, 0, 0, 0]
        // kc 22: [KP_End, KP_1, 0, 0]
        let map = X11Keymap::from_raw(
            20,
            4,
            vec![
                b'r' as u32,
                b'R' as u32,
                b'q' as u32,
                b'Q' as u32,
                keysym::HANGUL,
                0,
                0,
                0,
                XK_KP_END,
                XK_KP_1,
                0,
                0,
            ],
        );

        // Basic + Shift + CapsLock
        assert_eq!(map.lookup_keysym_with_state(20, 0), b'r' as u32);
        assert_eq!(
            map.lookup_keysym_with_state(20, X11_SHIFT_MASK),
            b'R' as u32
        );
        assert_eq!(map.lookup_keysym_with_state(20, X11_LOCK_MASK), b'R' as u32);

        // Shifted NoSymbol falls back to col 0.
        assert_eq!(
            map.lookup_keysym_with_state(21, X11_SHIFT_MASK),
            keysym::HANGUL
        );

        // XKB Group 1 via state bits 13..14 (`1 << 13`)
        assert_eq!(map.lookup_keysym_with_state(20, 1 << 13), b'q' as u32);
        assert_eq!(
            map.lookup_keysym_with_state(20, (1 << 13) | X11_SHIFT_MASK),
            b'Q' as u32
        );
        // Group 1 with NoSymbol falls back to Group 0.
        assert_eq!(map.lookup_keysym_with_state(21, 1 << 13), keysym::HANGUL);

        // AltGr / Mod5 selects next group columns.
        assert_eq!(map.lookup_keysym_with_state(20, X11_MOD5_MASK), b'q' as u32);

        // NumLock (Mod2) resolves keypad shifted level; Shift+NumLock inverts back.
        assert_eq!(map.lookup_keysym_with_state(22, 0), XK_KP_END);
        assert_eq!(map.lookup_keysym_with_state(22, X11_MOD2_MASK), XK_KP_1);
        assert_eq!(
            map.lookup_keysym_with_state(22, X11_MOD2_MASK | X11_SHIFT_MASK),
            XK_KP_END
        );
    }

    #[test]
    fn dynamic_modifier_mapping_supports_swapped_alt_super_and_level5() {
        // kc 64 = Super_L (on Mod1), kc 133 = Alt_L (on Mod4), kc 77 = Num_Lock (on Mod2),
        // kc 92 = ISO_Level5_Shift (on Mod3), kc 108 = ISO_Level3_Shift (on Mod5)
        let mut syms = vec![0u32; 140];
        syms[64 - 8] = XK_SUPER_L;
        syms[77 - 8] = XK_NUM_LOCK;
        syms[92 - 8] = XK_ISO_LEVEL5_SHIFT;
        syms[108 - 8] = XK_ISO_LEVEL3_SHIFT;
        syms[133 - 8] = XK_ALT_L;
        let base_map = X11Keymap::from_raw(8, 1, syms);

        // 8 modifier rows, 1 keycode per modifier:
        // [Shift, Lock, Ctrl, Mod1=64(Super), Mod2=77(NumLock), Mod3=92(Level5), Mod4=133(Alt), Mod5=108(AltGr)]
        let mod_kcs = [0, 0, 0, 64, 77, 92, 133, 108];
        let mod_map = ModifierMap::from_raw(1, &mod_kcs, &base_map);
        assert_eq!(mod_map.super_mask, X11_MOD1_MASK);
        assert_eq!(mod_map.num_lock_mask, X11_MOD2_MASK);
        assert_eq!(mod_map.level5_mask, 1 << 5);
        assert_eq!(mod_map.alt_mask, X11_MOD4_MASK);
        assert_eq!(mod_map.mode_switch_mask, X11_MOD5_MASK);

        let map = base_map.with_modifier_map(mod_map);
        assert_eq!(map.parse_modifiers(X11_MOD1_MASK), Modifiers::SUPER);
        assert_eq!(map.parse_modifiers(X11_MOD4_MASK), Modifiers::ALT);
        assert_eq!(map.parse_modifiers(1 << 5), Modifiers::LEVEL5);
        assert_eq!(map.parse_modifiers(X11_MOD5_MASK), Modifiers::ALT_GR);
    }

    #[test]
    fn preedit_tracker_uses_unicode_char_counts_and_tracks_lifecycle() {
        let mut tracker = PreeditTracker::new(true);

        let p1 = tracker.plan_text("ㄱ").expect("start preedit");
        assert_eq!(
            p1,
            PreeditDrawPlan {
                send_start: true,
                send_done: false,
                chg_first: 0,
                chg_length: 0,
                caret: 1,
                feedback_len: 1,
                text: "ㄱ".into(),
            }
        );
        assert!(tracker.is_active());
        assert_eq!(tracker.prev_preedit_chars(), 1);

        let p2 = tracker.plan_text("한글").expect("update preedit");
        assert!(!p2.send_start);
        assert_eq!(p2.chg_length, 1);
        assert_eq!(p2.caret, 2);
        assert_eq!(p2.feedback_len, 2);

        let p3 = tracker.plan_text("").expect("clear preedit");
        assert!(p3.send_done);
        assert_eq!(p3.chg_length, 2);
        assert!(!tracker.is_active());
        assert!(tracker.plan_text("").is_none());
    }

    #[test]
    fn preedit_nothing_and_disabled_callbacks_skip_preedit_plans() {
        let mut tracker = PreeditTracker::new(false);
        assert!(tracker.plan_text("한").is_none());
        assert!(tracker.reset().is_none());

        let mut cb = PreeditTracker::new(true);
        assert!(cb.plan_text("한").is_some());
        cb.disable_callbacks();
        assert!(!cb.supports_callbacks());
        assert!(!cb.is_active());
        assert!(cb.plan_text("글").is_none());
    }
}
