//! X11 modifier/keymap translation and XIM `PreeditDraw`/commit action planning.

use protocol::{KeyResponse, Modifiers};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::ConnectionExt;

// Standard X11 KeyButMask bits.
pub const X11_SHIFT_MASK: u16 = 1 << 0;
pub const X11_LOCK_MASK: u16 = 1 << 1;
pub const X11_CONTROL_MASK: u16 = 1 << 2;
pub const X11_MOD1_MASK: u16 = 1 << 3; // Alt
pub const X11_MOD4_MASK: u16 = 1 << 6; // Super

/// X11 keycodes match XKB keycodes (evdev + 8); normalize back to evdev range.
pub const fn normalize_x11_keycode(x11_keycode: u8) -> u32 {
    (x11_keycode as u32).saturating_sub(8)
}

/// Converts an X11 `KeyPressEvent::state` bitmask into `protocol::Modifiers`.
pub const fn parse_x11_modifiers(state: u16) -> Modifiers {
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
    if state & X11_MOD1_MASK != 0 {
        mods = mods.union(Modifiers::ALT);
    }
    if state & X11_MOD4_MASK != 0 {
        mods = mods.union(Modifiers::SUPER);
    }
    mods
}

/// Cached X11 core keyboard mapping obtained via `GetKeyboardMapping`.
#[derive(Debug, Clone, Default)]
pub struct X11Keymap {
    min_keycode: u8,
    keysyms_per_keycode: u8,
    keysyms: Vec<u32>,
}

impl X11Keymap {
    pub fn from_raw(min_keycode: u8, keysyms_per_keycode: u8, keysyms: Vec<u32>) -> Self {
        Self {
            min_keycode,
            keysyms_per_keycode,
            keysyms,
        }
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

        Ok(Self::from_raw(
            min_kc,
            reply.keysyms_per_keycode,
            reply.keysyms,
        ))
    }

    /// Resolves an X11 keysym for `(x11_keycode, modifiers)`.
    ///
    /// When `SHIFT` is held, checks column 1 and falls back to column 0 if column 1
    /// is `0` (`NoSymbol`).
    pub fn lookup_keysym(&self, x11_keycode: u8, modifiers: Modifiers) -> u32 {
        if x11_keycode < self.min_keycode || self.keysyms_per_keycode == 0 {
            return 0;
        }
        let per_kc = usize::from(self.keysyms_per_keycode);
        let row = usize::from(x11_keycode - self.min_keycode).saturating_mul(per_kc);
        let base = self.keysyms.get(row).copied().unwrap_or(0);

        if modifiers.contains(Modifiers::SHIFT) && per_kc > 1 {
            let shifted = self.keysyms.get(row + 1).copied().unwrap_or(0);
            if shifted != 0 {
                return shifted;
            }
        }
        base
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

/// Ordered XIM server actions generated from a daemon `KeyResponse`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum XimAction {
    DrawPreedit(PreeditDrawPlan),
    Commit(String),
}

/// Tracks per-IC preedit character count and `preedit_started` lifecycle.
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

    #[cfg(test)]
    pub const fn prev_preedit_chars(&self) -> usize {
        self.prev_preedit_chars
    }

    #[cfg(test)]
    pub const fn preedit_started(&self) -> bool {
        self.preedit_started
    }

    /// Converts an atomic `KeyResponse` into ordered XIM actions.
    ///
    /// - For `PREEDIT_NOTHING` clients (`supports_callbacks == false`), only
    ///   `Commit` actions are emitted.
    /// - For `PREEDIT_CALLBACKS` clients, any active preedit is cleared before
    ///   committing text, and subsequent preedit updates use Unicode char counts
    ///   for `chg_length`, `caret`, and underline `feedback_len`.
    pub fn plan_response(&mut self, resp: &KeyResponse) -> Vec<XimAction> {
        let mut actions = Vec::new();
        let commit_text = resp.commit.as_deref().filter(|s| !s.is_empty());

        if !self.supports_callbacks {
            if let Some(text) = commit_text {
                actions.push(XimAction::Commit(text.to_string()));
            }
            return actions;
        }

        if let Some(text) = commit_text {
            if let Some(clear_plan) = self.plan_clear() {
                actions.push(XimAction::DrawPreedit(clear_plan));
            }
            actions.push(XimAction::Commit(text.to_string()));

            if let Some(preedit) = resp.preedit.as_deref() {
                if !preedit.is_empty() {
                    actions.push(XimAction::DrawPreedit(self.plan_non_empty(preedit)));
                }
            }
            return actions;
        }

        if let Some(preedit) = resp.preedit.as_deref() {
            if preedit.is_empty() {
                if let Some(clear_plan) = self.plan_clear() {
                    actions.push(XimAction::DrawPreedit(clear_plan));
                }
            } else {
                actions.push(XimAction::DrawPreedit(self.plan_non_empty(preedit)));
            }
        }

        actions
    }

    /// Resets local preedit tracking (used on `ResetIC`), returning a clear plan
    /// if a `PREEDIT_CALLBACKS` session was active.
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

    #[test]
    fn x11_modifiers_and_keycode_normalization() {
        assert_eq!(parse_x11_modifiers(0), Modifiers::empty());
        assert_eq!(parse_x11_modifiers(X11_SHIFT_MASK), Modifiers::SHIFT);
        assert_eq!(parse_x11_modifiers(X11_LOCK_MASK), Modifiers::CAPS_LOCK);
        assert_eq!(parse_x11_modifiers(X11_CONTROL_MASK), Modifiers::CTRL);
        assert_eq!(parse_x11_modifiers(X11_MOD1_MASK), Modifiers::ALT);
        assert_eq!(parse_x11_modifiers(X11_MOD4_MASK), Modifiers::SUPER);
        assert_eq!(
            parse_x11_modifiers(
                X11_SHIFT_MASK | X11_LOCK_MASK | X11_CONTROL_MASK | X11_MOD1_MASK | X11_MOD4_MASK
            ),
            Modifiers::SHIFT
                | Modifiers::CAPS_LOCK
                | Modifiers::CTRL
                | Modifiers::ALT
                | Modifiers::SUPER
        );

        // X11/XKB keycode 27 (KEY_R) -> normalized evdev 19; low keycodes saturate at 0.
        assert_eq!(normalize_x11_keycode(27), 19);
        assert_eq!(normalize_x11_keycode(8), 0);
        assert_eq!(normalize_x11_keycode(3), 0);
    }

    #[test]
    fn keymap_shifted_falls_back_to_col0_when_no_symbol() {
        // min_keycode = 20, keysyms_per_keycode = 2:
        // kc 20: ['r', 'R']
        // kc 21: [Hangul, 0 (NoSymbol)]
        // kc 22: [BackSpace, 0 (NoSymbol)]
        let map = X11Keymap::from_raw(
            20,
            2,
            vec![
                b'r' as u32,
                b'R' as u32,
                keysym::HANGUL,
                0,
                keysym::BACKSPACE,
                0,
            ],
        );

        assert_eq!(map.lookup_keysym(20, Modifiers::empty()), b'r' as u32);
        assert_eq!(map.lookup_keysym(20, Modifiers::SHIFT), b'R' as u32);
        // Shifted column is 0 (NoSymbol) -> falls back to column 0.
        assert_eq!(map.lookup_keysym(21, Modifiers::SHIFT), keysym::HANGUL);
        assert_eq!(map.lookup_keysym(22, Modifiers::SHIFT), keysym::BACKSPACE);
        assert_eq!(map.lookup_keysym(10, Modifiers::empty()), 0);
    }

    #[test]
    fn preedit_draw_uses_unicode_char_count_and_tracks_prev_length() {
        let mut tracker = PreeditTracker::new(true);

        // Start preedit with "ㄱ" (3 UTF-8 bytes, 1 Unicode char).
        let a1 = tracker.plan_response(&KeyResponse {
            handled: true,
            commit: None,
            preedit: Some("ㄱ".into()),
        });
        assert_eq!(
            a1,
            vec![XimAction::DrawPreedit(PreeditDrawPlan {
                send_start: true,
                send_done: false,
                chg_first: 0,
                chg_length: 0,
                caret: 1,
                feedback_len: 1,
                text: "ㄱ".into(),
            })]
        );
        assert!(tracker.preedit_started());
        assert_eq!(tracker.prev_preedit_chars(), 1);

        // Replace with 2-char preedit "한글" (6 UTF-8 bytes, 2 Unicode chars).
        let a2 = tracker.plan_response(&KeyResponse {
            handled: true,
            commit: None,
            preedit: Some("한글".into()),
        });
        assert_eq!(
            a2,
            vec![XimAction::DrawPreedit(PreeditDrawPlan {
                send_start: false,
                send_done: false,
                chg_first: 0,
                chg_length: 1,
                caret: 2,
                feedback_len: 2,
                text: "한글".into(),
            })]
        );
        assert_eq!(tracker.prev_preedit_chars(), 2);

        // Clear preedit (BackSpace to empty) -> replaces 2 chars and sends PreeditDone.
        let a3 = tracker.plan_response(&KeyResponse {
            handled: true,
            commit: None,
            preedit: Some(String::new()),
        });
        assert_eq!(
            a3,
            vec![XimAction::DrawPreedit(PreeditDrawPlan {
                send_start: false,
                send_done: true,
                chg_first: 0,
                chg_length: 2,
                caret: 0,
                feedback_len: 0,
                text: String::new(),
            })]
        );
        assert!(!tracker.preedit_started());
        assert_eq!(tracker.prev_preedit_chars(), 0);
    }

    #[test]
    fn dokkaebibul_clears_old_preedit_commits_then_starts_new_preedit() {
        let mut tracker = PreeditTracker::new(true);
        let _ = tracker.plan_response(&KeyResponse {
            handled: true,
            commit: None,
            preedit: Some("닭".into()),
        });

        let actions = tracker.plan_response(&KeyResponse {
            handled: true,
            commit: Some("달".into()),
            preedit: Some("가".into()),
        });
        assert_eq!(
            actions,
            vec![
                XimAction::DrawPreedit(PreeditDrawPlan {
                    send_start: false,
                    send_done: true,
                    chg_first: 0,
                    chg_length: 1,
                    caret: 0,
                    feedback_len: 0,
                    text: String::new(),
                }),
                XimAction::Commit("달".into()),
                XimAction::DrawPreedit(PreeditDrawPlan {
                    send_start: true,
                    send_done: false,
                    chg_first: 0,
                    chg_length: 0,
                    caret: 1,
                    feedback_len: 1,
                    text: "가".into(),
                }),
            ]
        );
        assert!(tracker.preedit_started());
        assert_eq!(tracker.prev_preedit_chars(), 1);
    }

    #[test]
    fn preedit_nothing_style_emits_commit_only_and_skips_preedit_callbacks() {
        let mut tracker = PreeditTracker::new(false);
        assert!(!tracker.supports_callbacks());

        let preedit_only = tracker.plan_response(&KeyResponse {
            handled: true,
            commit: None,
            preedit: Some("한".into()),
        });
        assert!(preedit_only.is_empty());

        let commit_and_preedit = tracker.plan_response(&KeyResponse {
            handled: true,
            commit: Some("달".into()),
            preedit: Some("가".into()),
        });
        assert_eq!(commit_and_preedit, vec![XimAction::Commit("달".into())]);
        assert!(!tracker.preedit_started());
        assert_eq!(tracker.prev_preedit_chars(), 0);
    }

    #[test]
    fn reset_clears_tracker_state() {
        let mut tracker = PreeditTracker::new(true);
        let _ = tracker.plan_response(&KeyResponse {
            handled: true,
            commit: None,
            preedit: Some("한".into()),
        });

        let plan = tracker.reset().expect("active preedit should emit clear plan");
        assert!(plan.send_done);
        assert_eq!(plan.chg_length, 1);
        assert!(!tracker.preedit_started());
        assert_eq!(tracker.prev_preedit_chars(), 0);
        assert!(tracker.reset().is_none());
    }
}
