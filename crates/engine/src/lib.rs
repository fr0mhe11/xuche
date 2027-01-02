//! Pure, deterministic Korean IME engine (2-bulsik & 3-bulsik) with zero OS/IPC dependencies.

pub mod automaton;
pub mod jamo;
pub mod layout;

use config::Config;
use protocol::{keysym, InputMode, KeyResponse, Modifiers};

use crate::automaton::{Composition, CompositionRules};
use crate::layout::KeyAction;

/// Deterministic Hangul input engine for a single input context.
#[derive(Debug, Clone)]
pub struct HangulEngine {
    config: Config,
    mode: InputMode,
    composition: Composition,
    /// Tracks a modifier toggle key pressed while `toggle_modifier_on_release` is
    /// enabled; toggled on matching solo Release and cancelled by any other key,
    /// `Reset`, or `FocusOut`.
    pending_release_toggle: Option<u32>,
    /// Tracks a non-modifier toggle key `(keycode, keysym)` currently held down so
    /// OS auto-repeat `Press` events do not oscillate mode before physical `Release`.
    held_toggle_key: Option<(u32, u32)>,
}

impl HangulEngine {
    pub fn new(config: Config) -> Self {
        let mode = config.initial_mode;
        Self {
            config,
            mode,
            composition: Composition::empty(),
            pending_release_toggle: None,
            held_toggle_key: None,
        }
    }

    pub fn with_mode(config: Config, mode: InputMode) -> Self {
        Self {
            config,
            mode,
            composition: Composition::empty(),
            pending_release_toggle: None,
            held_toggle_key: None,
        }
    }

    const fn rules(&self) -> CompositionRules {
        CompositionRules::for_layout(
            self.config.layout,
            self.config.flexible_compose_order,
            self.config.compose_choseong_ssang,
        )
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn mode(&self) -> InputMode {
        self.mode
    }

    pub fn has_preedit(&self) -> bool {
        !self.composition.is_empty()
    }

    pub fn preedit(&self) -> String {
        self.composition.preedit()
    }

    /// Replaces the active configuration in place without losing current input mode.
    ///
    /// Flushes any active composition if layout or composition rules changed so
    /// half-composed state never carries across incompatible automata.
    pub fn update_config(&mut self, config: Config) -> KeyResponse {
        self.pending_release_toggle = None;
        self.held_toggle_key = None;
        let rules_changed = self.config.layout != config.layout
            || self.config.flexible_compose_order != config.flexible_compose_order
            || self.config.compose_choseong_ssang != config.compose_choseong_ssang;
        self.config = config;
        if rules_changed {
            self.flush()
        } else {
            KeyResponse::bypass()
        }
    }

    /// Sets the input mode, flushing any active preedit if switching away from Hangul.
    pub fn set_mode(&mut self, mode: InputMode) -> KeyResponse {
        self.pending_release_toggle = None;
        self.held_toggle_key = None;
        self.mode = mode;
        if mode == InputMode::Latin {
            self.flush()
        } else {
            KeyResponse::bypass()
        }
    }

    /// Flushes any active preedit (used for `FocusOut` / `Reset`).
    pub fn flush(&mut self) -> KeyResponse {
        self.pending_release_toggle = None;
        self.held_toggle_key = None;
        if let Some(committed) = self.composition.flush() {
            KeyResponse::flush_and_bypass(committed)
        } else {
            KeyResponse::bypass()
        }
    }

    /// Alias for `flush()` matching the `InputRequest::Reset` protocol action.
    pub fn reset(&mut self) -> KeyResponse {
        self.flush()
    }

    /// Clears transient toggle-key hold/release tracking without modifying `mode`
    /// or active preedit (called on `FocusIn` to guard against missed `FocusOut` + `KeyRelease`).
    pub fn clear_transient_key_state(&mut self) {
        self.pending_release_toggle = None;
        self.held_toggle_key = None;
    }

    /// Returns `true` if calling `process_key` with these arguments would toggle `InputMode`.
    pub fn would_toggle(
        &self,
        keycode: u32,
        incoming_keysym: u32,
        modifiers: Modifiers,
        pressed: bool,
    ) -> bool {
        if !pressed {
            return self.config.toggle_modifier_on_release
                && self.pending_release_toggle == Some(incoming_keysym);
        }
        if let Some(held) = self.held_toggle_key {
            if matches_held_key(held, keycode, incoming_keysym) {
                return false;
            }
        }
        if self.config.toggle_modifier_on_release {
            if self.pending_release_toggle == Some(incoming_keysym) {
                return false;
            }
            if keysym::is_modifier(incoming_keysym)
                && self.config.is_toggle_key(incoming_keysym, modifiers)
            {
                return false;
            }
        }
        self.config.is_toggle_key(incoming_keysym, modifiers)
    }

    /// Suppresses a duplicate cross-context toggle without flipping `InputMode` or
    /// flushing this context's preedit:
    /// - `pressed == true`: arms `held_toggle_key` (preventing delayed OS auto-repeat
    ///   toggles) and returns `KeyResponse::handled()` (preventing `Shift+Space` from
    ///   leaking a literal space into the application).
    /// - `pressed == false`: disarms `pending_release_toggle` and returns
    ///   `KeyResponse::bypass()` to preserve Wayland/X11 Press/Release symmetry.
    pub fn suppress_duplicate_toggle(
        &mut self,
        keycode: u32,
        incoming_keysym: u32,
        pressed: bool,
    ) -> KeyResponse {
        if pressed {
            self.pending_release_toggle = None;
            self.held_toggle_key = Some((keycode, incoming_keysym));
            KeyResponse::handled()
        } else {
            self.pending_release_toggle = None;
            if self
                .held_toggle_key
                .is_some_and(|held| matches_held_key(held, keycode, incoming_keysym))
            {
                self.held_toggle_key = None;
            }
            KeyResponse::bypass()
        }
    }

    /// Processes a single key event according to `ARCHITECTURE.md` Section 4.
    pub fn process_key(
        &mut self,
        keycode: u32,
        incoming_keysym: u32,
        modifiers: Modifiers,
        pressed: bool,
    ) -> KeyResponse {
        // 1. Key releases normally bypass without mutating composition state,
        //    except when completing a solo modifier release toggle (still returning
        //    `handled: false` to preserve Wayland/X11 press/release symmetry).
        if !pressed {
            if self
                .held_toggle_key
                .is_some_and(|held| matches_held_key(held, keycode, incoming_keysym))
            {
                self.held_toggle_key = None;
            }
            if self.config.toggle_modifier_on_release
                && self.pending_release_toggle == Some(incoming_keysym)
            {
                self.pending_release_toggle = None;
                let committed = self.composition.flush();
                self.mode = self.mode.toggle();
                return match committed {
                    Some(text) => KeyResponse::flush_and_bypass(text),
                    None => KeyResponse::bypass(),
                };
            }
            return KeyResponse::bypass();
        }

        // 1a. Consume OS auto-repeat Presses of a still-held toggle key without
        //     toggling mode again until physical Release or a different non-modifier Press.
        if let Some(held) = self.held_toggle_key {
            if matches_held_key(held, keycode, incoming_keysym) {
                return KeyResponse::handled();
            }
            if !keysym::is_modifier(incoming_keysym) {
                self.held_toggle_key = None;
            }
        }

        // 1b. When `toggle_modifier_on_release` is active, arm a modifier toggle on
        //     Press (keeping it armed across OS key repeats of the same keysym) and
        //     cancel it whenever any DIFFERENT key is pressed.
        if self.config.toggle_modifier_on_release {
            if self.pending_release_toggle == Some(incoming_keysym) {
                return KeyResponse::bypass();
            }
            if keysym::is_modifier(incoming_keysym)
                && self.config.is_toggle_key(incoming_keysym, modifiers)
            {
                self.pending_release_toggle = Some(incoming_keysym);
                return KeyResponse::bypass();
            }
            self.pending_release_toggle = None;
        }

        // 2. Configured Hangul/Latin toggle keys flush active preedit and toggle mode.
        if self.config.is_toggle_key(incoming_keysym, modifiers) {
            self.held_toggle_key = Some((keycode, incoming_keysym));
            let committed = self.composition.flush();
            self.mode = self.mode.toggle();
            return match committed {
                Some(text) => KeyResponse::flush_and_handle(text),
                None => KeyResponse::handled(),
            };
        }

        // 3. Pure modifier presses (e.g. Shift_L before typing ㄲ) must not break preedit.
        if keysym::is_modifier(incoming_keysym) {
            return KeyResponse::bypass();
        }

        // 4. Latin mode passes every remaining key directly to the application.
        if self.mode == InputMode::Latin {
            return KeyResponse::bypass();
        }

        // 5. Modifier shortcuts (Ctrl+C, Ctrl+V, Alt+F4, Super+..., etc.) always
        //    flush active preedit and bypass to the application.
        if modifiers.has_shortcut() {
            return self.flush();
        }

        // 6. BackSpace decomposes one jamo at a time; empty preedit bypasses.
        if incoming_keysym == keysym::BACKSPACE {
            if self.composition.backspace(self.rules()) {
                return KeyResponse {
                    handled: true,
                    commit: None,
                    preedit: Some(self.composition.preedit()),
                };
            }
            return KeyResponse::bypass();
        }

        // 7. Physical evdev keycode (or synthetic keysym fallback) layout lookup.
        if let Some(action) =
            layout::lookup(self.config.layout, keycode, incoming_keysym, modifiers)
        {
            let had_preedit = !self.composition.is_empty();
            let commit = self.composition.feed(action, self.rules());
            if matches!(action, KeyAction::Literal(_)) {
                return match (had_preedit, commit) {
                    (true, Some(text)) => KeyResponse::flush_and_handle(text),
                    (false, Some(text)) => KeyResponse::commit_only(text),
                    _ => KeyResponse::handled(),
                };
            }
            return KeyResponse {
                handled: true,
                commit,
                preedit: Some(self.composition.preedit()),
            };
        }

        // 8. Non-composable keys (Return, Space, Tab, Escape, arrows, digits, punctuation)
        //    flush any active preedit and bypass to the application.
        self.flush()
    }
}

/// Matches a held `(keycode, keysym)` against an incoming event.
///
/// Prefers hardware `keycode` when both sides report one so releasing `Shift`
/// before a shifted toggle key still matches on physical `Release`; falls back
/// to `keysym` for synthetic `keycode == 0` events.
const fn matches_held_key(held: (u32, u32), keycode: u32, keysym: u32) -> bool {
    if held.0 != 0 && keycode != 0 {
        held.0 == keycode
    } else {
        held.1 == keysym
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hangul_engine() -> HangulEngine {
        HangulEngine::with_mode(Config::default(), InputMode::Hangul)
    }

    fn press(engine: &mut HangulEngine, sym: u32, mods: Modifiers) -> KeyResponse {
        engine.process_key(0, sym, mods, true)
    }

    fn release(engine: &mut HangulEngine, sym: u32, mods: Modifiers) -> KeyResponse {
        engine.process_key(0, sym, mods, false)
    }

    fn type_ascii(engine: &mut HangulEngine, s: &str) -> (String, String) {
        let mut committed = String::new();
        for ch in s.chars() {
            let mods = if ch.is_ascii_uppercase() {
                Modifiers::SHIFT
            } else {
                Modifiers::empty()
            };
            let resp = press(engine, ch as u32, mods);
            assert!(resp.handled, "expected Hangul key '{ch}' to be handled");
            if let Some(c) = resp.commit {
                committed.push_str(&c);
            }
        }
        (committed, engine.preedit())
    }

    fn type_and_flush(engine: &mut HangulEngine, s: &str) -> String {
        let (mut committed, _) = type_ascii(engine, s);
        if let Some(c) = engine.flush().commit {
            committed.push_str(&c);
        }
        committed
    }

    #[test]
    fn basic_cv_composition() {
        let mut eng = hangul_engine();
        let r1 = press(&mut eng, b'r' as u32, Modifiers::empty());
        assert_eq!(
            r1,
            KeyResponse {
                handled: true,
                commit: None,
                preedit: Some("ㄱ".into()),
            }
        );
        let r2 = press(&mut eng, b'k' as u32, Modifiers::empty());
        assert_eq!(
            r2,
            KeyResponse {
                handled: true,
                commit: None,
                preedit: Some("가".into()),
            }
        );
    }

    #[test]
    fn basic_cvc_composition() {
        let mut eng = hangul_engine();
        let (committed, preedit) = type_ascii(&mut eng, "gks");
        assert_eq!(committed, "");
        assert_eq!(preedit, "한");
    }

    #[test]
    fn multi_syllable_word_hangul() {
        let mut eng = hangul_engine();
        assert_eq!(type_and_flush(&mut eng, "gksrmf"), "한글");
    }

    #[test]
    fn full_korean_phrases() {
        let mut eng = hangul_engine();
        assert_eq!(type_and_flush(&mut eng, "dkssudgktpdy"), "안녕하세요");
        assert_eq!(type_and_flush(&mut eng, "eogksalsrnr"), "대한민국");
    }

    #[test]
    fn double_consonants_choseong() {
        let mut eng = hangul_engine();
        assert_eq!(type_and_flush(&mut eng, "RkEkQkTkWk"), "까따빠싸짜");
    }

    #[test]
    fn double_consonants_valid_jongseong() {
        let mut eng = hangul_engine();
        assert_eq!(type_and_flush(&mut eng, "qkR"), "밖");
        assert_eq!(type_and_flush(&mut eng, "RkR"), "깎");
        assert_eq!(type_and_flush(&mut eng, "rkT"), "갔");
        assert_eq!(type_and_flush(&mut eng, "dlT"), "있");
    }

    #[test]
    fn invalid_jongseong_ssang_starts_new_syllable() {
        let mut eng = hangul_engine();
        assert_eq!(type_and_flush(&mut eng, "dkQk"), "아빠");
        assert_eq!(type_and_flush(&mut eng, "djEjs"), "어떤");
        assert_eq!(type_and_flush(&mut eng, "dkWk"), "아짜");
    }

    #[test]
    fn shifted_vowels_yae_and_ye() {
        let mut eng = hangul_engine();
        assert_eq!(type_and_flush(&mut eng, "dOrl"), "얘기");
        assert_eq!(type_and_flush(&mut eng, "dPQms"), "예쁜");
    }

    #[test]
    fn all_seven_compound_vowels() {
        let mut eng = hangul_engine();
        assert_eq!(type_and_flush(&mut eng, "rhk"), "과"); // ㅗ+ㅏ = ㅘ
        assert_eq!(type_and_flush(&mut eng, "dho"), "왜"); // ㅗ+ㅐ = ㅙ
        assert_eq!(type_and_flush(&mut eng, "ehl"), "되"); // ㅗ+ㅣ = ㅚ
        assert_eq!(type_and_flush(&mut eng, "anj"), "뭐"); // ㅜ+ㅓ = ㅝ
        assert_eq!(type_and_flush(&mut eng, "dnp"), "웨"); // ㅜ+ㅔ = ㅞ
        assert_eq!(type_and_flush(&mut eng, "dnl"), "위"); // ㅜ+ㅣ = ㅟ
        assert_eq!(type_and_flush(&mut eng, "dml"), "의"); // ㅡ+ㅣ = ㅢ
    }

    #[test]
    fn non_combining_consecutive_vowels_commit_previous() {
        let mut eng = hangul_engine();
        let (committed, preedit) = type_ascii(&mut eng, "rkk");
        assert_eq!(committed, "가");
        assert_eq!(preedit, "ㅏ");

        eng.flush();
        // ㅘ + ㅣ does NOT form ㅙ in standard 2-bulsik
        let (committed2, preedit2) = type_ascii(&mut eng, "rhkl");
        assert_eq!(committed2, "과");
        assert_eq!(preedit2, "ㅣ");
    }

    #[test]
    fn standalone_vowels_and_compound_standalone_vowel() {
        let mut eng = hangul_engine();
        let (committed, preedit) = type_ascii(&mut eng, "hk");
        assert_eq!(committed, "");
        assert_eq!(preedit, "ㅘ");

        eng.flush();
        assert_eq!(type_and_flush(&mut eng, "bb"), "ㅠㅠ");
    }

    #[test]
    fn standalone_consonants_repeated() {
        let mut eng = hangul_engine();
        assert_eq!(type_and_flush(&mut eng, "zzz"), "ㅋㅋㅋ");
        assert_eq!(type_and_flush(&mut eng, "ggg"), "ㅎㅎㅎ");
    }

    #[test]
    fn all_eleven_compound_jongseong() {
        let cases = [
            ("ahrt", "몫"), // ㄳ
            ("dksw", "앉"), // ㄵ
            ("aksg", "많"), // ㄶ
            ("ekfr", "닭"), // ㄺ
            ("tkfa", "삶"), // ㄻ
            ("qkfq", "밟"), // ㄼ
            ("rhft", "곬"), // ㄽ
            ("gkfx", "핥"), // ㄾ
            ("dmfv", "읊"), // ㄿ
            ("dkfg", "앓"), // ㅀ
            ("djqt", "없"), // ㅄ
        ];

        let mut eng = hangul_engine();
        for (keys, expected) in cases {
            assert_eq!(type_and_flush(&mut eng, keys), expected, "keys={keys}");
        }
    }

    #[test]
    fn double_single_consonants_do_not_merge_into_ssang_jongseong() {
        let mut eng = hangul_engine();
        assert_eq!(type_and_flush(&mut eng, "gkrry"), "학교");
        assert_eq!(type_and_flush(&mut eng, "qkrrk"), "박가");
        assert_eq!(type_and_flush(&mut eng, "dhtthao"), "옷소매");
    }

    #[test]
    fn dokkaebibul_single_jongseong() {
        let mut eng = hangul_engine();
        let (committed, preedit) = type_ascii(&mut eng, "rks");
        assert_eq!(committed, "");
        assert_eq!(preedit, "간");

        let resp = press(&mut eng, b'k' as u32, Modifiers::empty());
        assert_eq!(
            resp,
            KeyResponse {
                handled: true,
                commit: Some("가".into()),
                preedit: Some("나".into()),
            }
        );
    }

    #[test]
    fn dokkaebibul_ssang_jongseong() {
        let mut eng = hangul_engine();
        type_ascii(&mut eng, "qkR"); // 밖
        let resp = press(&mut eng, b'k' as u32, Modifiers::empty());
        assert_eq!(
            resp,
            KeyResponse {
                handled: true,
                commit: Some("바".into()),
                preedit: Some("까".into()),
            }
        );

        eng.flush();
        type_ascii(&mut eng, "rkT"); // 갔
        let resp2 = press(&mut eng, b'j' as u32, Modifiers::empty());
        assert_eq!(
            resp2,
            KeyResponse {
                handled: true,
                commit: Some("가".into()),
                preedit: Some("써".into()),
            }
        );
    }

    #[test]
    fn dokkaebibul_compound_jongseong_dak_plus_a() {
        let mut eng = hangul_engine();
        let (committed, preedit) = type_ascii(&mut eng, "ekfr");
        assert_eq!(committed, "");
        assert_eq!(preedit, "닭");

        let resp = press(&mut eng, b'k' as u32, Modifiers::empty());
        assert_eq!(
            resp,
            KeyResponse {
                handled: true,
                commit: Some("달".into()),
                preedit: Some("가".into()),
            }
        );
    }

    #[test]
    fn dokkaebibul_other_compound_jongseong() {
        let cases = [
            ("djqt", b'j', "업", "서"), // 없 + ㅓ -> 업 + 서
            ("dksw", b'k', "안", "자"), // 앉 + ㅏ -> 안 + 자
            ("tkfa", b'k', "살", "마"), // 삶 + ㅏ -> 살 + 마
            ("dmfv", b'j', "을", "퍼"), // 읊 + ㅓ -> 을 + 퍼
            ("aksg", b'k', "만", "하"), // 많 + ㅏ -> 만 + 하
            ("ahrt", b'l', "목", "시"), // 몫 + ㅣ -> 목 + 시
        ];
        let mut eng = hangul_engine();
        for (setup, vowel, exp_commit, exp_preedit) in cases {
            eng.flush();
            type_ascii(&mut eng, setup);
            let resp = press(&mut eng, vowel as u32, Modifiers::empty());
            assert_eq!(
                resp,
                KeyResponse {
                    handled: true,
                    commit: Some(exp_commit.into()),
                    preedit: Some(exp_preedit.into()),
                },
                "setup={setup}"
            );
        }
    }

    #[test]
    fn dokkaebibul_chained_word() {
        let mut eng = hangul_engine();
        assert_eq!(type_and_flush(&mut eng, "gkfdkqjwlt"), "할아버짓");
        assert_eq!(type_and_flush(&mut eng, "ekfrdl"), "닭이");
        assert_eq!(type_and_flush(&mut eng, "ekfrl"), "달기");
    }

    #[test]
    fn backspace_jamo_decomposition_dak_to_empty_then_bypass() {
        let mut eng = hangul_engine();
        type_ascii(&mut eng, "ekfr");
        assert_eq!(eng.preedit(), "닭");

        for expected in ["달", "다", "ㄷ", ""] {
            let resp = press(&mut eng, keysym::BACKSPACE, Modifiers::empty());
            assert_eq!(
                resp,
                KeyResponse {
                    handled: true,
                    commit: None,
                    preedit: Some(expected.into()),
                }
            );
        }

        let bypass = press(&mut eng, keysym::BACKSPACE, Modifiers::empty());
        assert_eq!(bypass, KeyResponse::bypass());
    }

    #[test]
    fn backspace_decomposes_all_eleven_compound_jongseong() {
        let cases = [
            ("ahrt", "목"), // ㄳ -> ㄱ
            ("dksw", "안"), // ㄵ -> ㄴ
            ("aksg", "만"), // ㄶ -> ㄴ
            ("ekfr", "달"), // ㄺ -> ㄹ
            ("tkfa", "살"), // ㄻ -> ㄹ
            ("qkfq", "발"), // ㄼ -> ㄹ
            ("rhft", "골"), // ㄽ -> ㄹ
            ("gkfx", "할"), // ㄾ -> ㄹ
            ("dmfv", "을"), // ㄿ -> ㄹ
            ("dkfg", "알"), // ㅀ -> ㄹ
            ("djqt", "업"), // ㅄ -> ㅂ
        ];
        let mut eng = hangul_engine();
        for (keys, after_bs) in cases {
            eng.flush();
            type_ascii(&mut eng, keys);
            let resp = press(&mut eng, keysym::BACKSPACE, Modifiers::empty());
            assert_eq!(
                resp,
                KeyResponse {
                    handled: true,
                    commit: None,
                    preedit: Some(after_bs.into()),
                },
                "keys={keys}"
            );
        }
    }

    #[test]
    fn backspace_compound_vowel_and_compound_jongseong_full_chain() {
        let mut eng = hangul_engine();
        type_ascii(&mut eng, "rhkfr"); // ㄱ + ㅗ + ㅏ + ㄹ + ㄱ = 괅
        assert_eq!(eng.preedit(), "괅");

        for expected in ["괄", "과", "고", "ㄱ", ""] {
            let resp = press(&mut eng, keysym::BACKSPACE, Modifiers::empty());
            assert!(resp.handled);
            assert_eq!(resp.commit, None);
            assert_eq!(resp.preedit.as_deref(), Some(expected));
        }

        assert_eq!(
            press(&mut eng, keysym::BACKSPACE, Modifiers::empty()),
            KeyResponse::bypass()
        );
    }

    #[test]
    fn backspace_compound_vowel_and_recompose() {
        let mut eng = hangul_engine();
        type_ascii(&mut eng, "rhk"); // 과
        press(&mut eng, keysym::BACKSPACE, Modifiers::empty()); // 고
        assert_eq!(eng.preedit(), "고");
        let resp = press(&mut eng, b'l' as u32, Modifiers::empty()); // ㅣ -> 괴
        assert_eq!(
            resp,
            KeyResponse {
                handled: true,
                commit: None,
                preedit: Some("괴".into()),
            }
        );
    }

    #[test]
    fn backspace_standalone_compound_vowel() {
        let mut eng = hangul_engine();
        type_ascii(&mut eng, "hk"); // ㅘ
        assert_eq!(
            press(&mut eng, keysym::BACKSPACE, Modifiers::empty()),
            KeyResponse {
                handled: true,
                commit: None,
                preedit: Some("ㅗ".into()),
            }
        );
        assert_eq!(
            press(&mut eng, keysym::BACKSPACE, Modifiers::empty()),
            KeyResponse {
                handled: true,
                commit: None,
                preedit: Some(String::new()),
            }
        );
        assert_eq!(
            press(&mut eng, keysym::BACKSPACE, Modifiers::empty()),
            KeyResponse::bypass()
        );
    }

    #[test]
    fn backspace_on_empty_preedit_bypasses() {
        let mut eng = hangul_engine();
        assert_eq!(
            press(&mut eng, keysym::BACKSPACE, Modifiers::empty()),
            KeyResponse::bypass()
        );
    }

    #[test]
    fn backspace_removes_ssang_jongseong_in_one_step() {
        let mut eng = hangul_engine();
        type_ascii(&mut eng, "qkR"); // 밖
        assert_eq!(
            press(&mut eng, keysym::BACKSPACE, Modifiers::empty()),
            KeyResponse {
                handled: true,
                commit: None,
                preedit: Some("바".into()),
            }
        );
    }

    #[test]
    fn toggle_hangul_key_flushes_preedit_and_switches_mode() {
        let mut eng = hangul_engine();
        type_ascii(&mut eng, "gks"); // 한
        let resp = press(&mut eng, keysym::HANGUL, Modifiers::empty());
        assert_eq!(
            resp,
            KeyResponse {
                handled: true,
                commit: Some("한".into()),
                preedit: Some(String::new()),
            }
        );
        assert_eq!(eng.mode(), InputMode::Latin);
        assert!(!eng.has_preedit());
        assert_eq!(
            release(&mut eng, keysym::HANGUL, Modifiers::empty()),
            KeyResponse::bypass()
        );

        // Toggle back to Hangul when preedit is empty
        let resp2 = press(&mut eng, keysym::HANGUL, Modifiers::empty());
        assert_eq!(resp2, KeyResponse::handled());
        assert_eq!(eng.mode(), InputMode::Hangul);
    }

    #[test]
    fn toggle_alt_r_with_and_without_alt_modifier_bit() {
        let mut eng = hangul_engine();
        type_ascii(&mut eng, "rk"); // 가
        let resp = press(&mut eng, keysym::ALT_R, Modifiers::ALT);
        assert_eq!(resp, KeyResponse::flush_and_handle("가".into()));
        assert_eq!(eng.mode(), InputMode::Latin);
        assert_eq!(
            release(&mut eng, keysym::ALT_R, Modifiers::empty()),
            KeyResponse::bypass()
        );

        let resp2 = press(&mut eng, keysym::ALT_R, Modifiers::empty());
        assert_eq!(resp2, KeyResponse::handled());
        assert_eq!(eng.mode(), InputMode::Hangul);
    }

    #[test]
    fn toggle_shift_space_flushes_and_toggles() {
        let mut eng = hangul_engine();
        type_ascii(&mut eng, "ek"); // 다
        let resp = press(&mut eng, keysym::SPACE, Modifiers::SHIFT);
        assert_eq!(resp, KeyResponse::flush_and_handle("다".into()));
        assert_eq!(eng.mode(), InputMode::Latin);
        assert_eq!(
            release(&mut eng, keysym::SPACE, Modifiers::SHIFT),
            KeyResponse::bypass()
        );

        let resp2 = press(&mut eng, keysym::SPACE, Modifiers::SHIFT);
        assert_eq!(resp2, KeyResponse::handled());
        assert_eq!(eng.mode(), InputMode::Hangul);
    }

    #[test]
    fn held_shift_space_auto_repeat_toggles_only_once_until_release() {
        let mut eng = hangul_engine();
        type_ascii(&mut eng, "gks"); // 한

        // Initial Shift+Space press flushes "한" and switches Hangul -> Latin.
        assert_eq!(
            eng.process_key(57, keysym::SPACE, Modifiers::SHIFT, true),
            KeyResponse::flush_and_handle("한".into())
        );
        assert_eq!(eng.mode(), InputMode::Latin);

        // OS auto-repeat Presses while Space is still held must be consumed without toggling.
        for _ in 0..5 {
            assert_eq!(
                eng.process_key(57, keysym::SPACE, Modifiers::SHIFT, true),
                KeyResponse::handled()
            );
            assert_eq!(eng.mode(), InputMode::Latin);
        }

        // Releasing Shift before Space must not disarm Space suppression or leak a space.
        assert_eq!(
            eng.process_key(42, keysym::SHIFT_L, Modifiers::empty(), false),
            KeyResponse::bypass()
        );
        assert_eq!(
            eng.process_key(57, keysym::SPACE, Modifiers::empty(), true),
            KeyResponse::handled()
        );
        assert_eq!(eng.mode(), InputMode::Latin);

        // Physical Space release disarms suppression so the next Shift+Space toggles back.
        assert_eq!(
            eng.process_key(57, keysym::SPACE, Modifiers::empty(), false),
            KeyResponse::bypass()
        );
        assert_eq!(
            eng.process_key(57, keysym::SPACE, Modifiers::SHIFT, true),
            KeyResponse::handled()
        );
        assert_eq!(eng.mode(), InputMode::Hangul);

        // Another non-modifier key press also disarms suppression and composes normally.
        let r = eng.process_key(19, b'r' as u32, Modifiers::empty(), true);
        assert_eq!(
            r,
            KeyResponse {
                handled: true,
                commit: None,
                preedit: Some("ㄱ".into()),
            }
        );

        // Repeated consonant and BackSpace are never suppressed as toggle keys.
        let r2 = eng.process_key(19, b'r' as u32, Modifiers::empty(), true);
        assert_eq!(
            r2,
            KeyResponse {
                handled: true,
                commit: Some("ㄱ".into()),
                preedit: Some("ㄱ".into()),
            }
        );
        let bs1 = eng.process_key(14, keysym::BACKSPACE, Modifiers::empty(), true);
        assert_eq!(
            bs1,
            KeyResponse {
                handled: true,
                commit: None,
                preedit: Some(String::new()),
            }
        );
        let bs2 = eng.process_key(14, keysym::BACKSPACE, Modifiers::empty(), true);
        assert_eq!(bs2, KeyResponse::bypass());
    }

    #[test]
    fn latin_mode_bypasses_all_normal_keys() {
        let mut eng = HangulEngine::new(Config::default()); // default is Latin
        assert_eq!(eng.mode(), InputMode::Latin);
        assert_eq!(
            press(&mut eng, b'r' as u32, Modifiers::empty()),
            KeyResponse::bypass()
        );
        assert_eq!(
            press(&mut eng, keysym::BACKSPACE, Modifiers::empty()),
            KeyResponse::bypass()
        );
        assert_eq!(
            press(&mut eng, keysym::RETURN, Modifiers::empty()),
            KeyResponse::bypass()
        );
    }

    #[test]
    fn key_release_always_bypasses_without_disturbing_preedit() {
        let mut eng = hangul_engine();
        type_ascii(&mut eng, "rk"); // 가
        assert_eq!(
            release(&mut eng, b'k' as u32, Modifiers::empty()),
            KeyResponse::bypass()
        );
        assert_eq!(
            release(&mut eng, keysym::HANGUL, Modifiers::empty()),
            KeyResponse::bypass()
        );
        assert_eq!(eng.mode(), InputMode::Hangul);
        assert_eq!(eng.preedit(), "가");
    }

    #[test]
    fn standalone_modifier_press_mid_composition_preserves_preedit() {
        let mut eng = hangul_engine();
        assert_eq!(
            press(&mut eng, keysym::SHIFT_L, Modifiers::empty()),
            KeyResponse::bypass()
        );
        press(&mut eng, b'R' as u32, Modifiers::SHIFT); // ㄲ
        press(&mut eng, b'k' as u32, Modifiers::empty()); // 까
        assert_eq!(
            press(&mut eng, keysym::SHIFT_L, Modifiers::SHIFT),
            KeyResponse::bypass()
        );
        assert_eq!(eng.preedit(), "까");
        let resp = press(&mut eng, b'R' as u32, Modifiers::SHIFT); // 깎
        assert_eq!(
            resp,
            KeyResponse {
                handled: true,
                commit: None,
                preedit: Some("깎".into()),
            }
        );
    }

    #[test]
    fn ctrl_shortcuts_flush_and_bypass() {
        let mut eng = hangul_engine();
        for key in *b"cvaz" {
            type_ascii(&mut eng, "gks"); // 한
            let resp = press(&mut eng, key as u32, Modifiers::CTRL);
            assert_eq!(
                resp,
                KeyResponse {
                    handled: false,
                    commit: Some("한".into()),
                    preedit: Some(String::new()),
                },
                "Ctrl+{}",
                key as char
            );
            assert!(!eng.has_preedit());
        }
    }

    #[test]
    fn alt_and_super_shortcuts_flush_and_bypass() {
        let mut eng = hangul_engine();
        type_ascii(&mut eng, "rk"); // 가
        let resp_alt = press(&mut eng, b'f' as u32, Modifiers::ALT);
        assert_eq!(resp_alt, KeyResponse::flush_and_bypass("가".into()));

        type_ascii(&mut eng, "sk"); // 나
        let resp_super = press(&mut eng, b'l' as u32, Modifiers::SUPER);
        assert_eq!(resp_super, KeyResponse::flush_and_bypass("나".into()));

        // Ctrl+Shift+C also flushes and bypasses
        type_ascii(&mut eng, "ek"); // 다
        let resp_cs = press(&mut eng, b'C' as u32, Modifiers::CTRL | Modifiers::SHIFT);
        assert_eq!(resp_cs, KeyResponse::flush_and_bypass("다".into()));
    }

    #[test]
    fn shortcut_on_empty_preedit_is_pure_bypass() {
        let mut eng = hangul_engine();
        assert_eq!(
            press(&mut eng, b'c' as u32, Modifiers::CTRL),
            KeyResponse::bypass()
        );
    }

    #[test]
    fn enter_space_tab_escape_flush_and_bypass() {
        let mut eng = hangul_engine();
        for sym in [
            keysym::RETURN,
            keysym::KP_ENTER,
            keysym::SPACE,
            keysym::TAB,
            keysym::ESCAPE,
        ] {
            type_ascii(&mut eng, "rk"); // 가
            let resp = press(&mut eng, sym, Modifiers::empty());
            assert_eq!(
                resp,
                KeyResponse {
                    handled: false,
                    commit: Some("가".into()),
                    preedit: Some(String::new()),
                },
                "keysym=0x{sym:x}"
            );
            // Second press with empty preedit is pure bypass
            assert_eq!(
                press(&mut eng, sym, Modifiers::empty()),
                KeyResponse::bypass()
            );
        }
    }

    #[test]
    fn navigation_and_arrow_keys_flush_and_bypass() {
        let mut eng = hangul_engine();
        for sym in [
            keysym::LEFT,
            keysym::RIGHT,
            keysym::UP,
            keysym::DOWN,
            keysym::HOME,
            keysym::END,
            keysym::DELETE,
        ] {
            type_ascii(&mut eng, "gks"); // 한
            let resp = press(&mut eng, sym, Modifiers::empty());
            assert_eq!(resp, KeyResponse::flush_and_bypass("한".into()));
            assert!(!eng.has_preedit());
        }
    }

    #[test]
    fn digits_and_punctuation_flush_and_bypass() {
        let mut eng = hangul_engine();
        for ch in ['1', '.', ',', '?', '!'] {
            type_ascii(&mut eng, "rk"); // 가
            let resp = press(&mut eng, ch as u32, Modifiers::empty());
            assert_eq!(resp, KeyResponse::flush_and_bypass("가".into()));
            assert!(!eng.has_preedit());
        }
    }

    #[test]
    fn flush_and_reset_behavior() {
        let mut eng = hangul_engine();
        type_ascii(&mut eng, "ekf"); // 달
        assert_eq!(eng.flush(), KeyResponse::flush_and_bypass("달".into()));
        assert_eq!(eng.flush(), KeyResponse::bypass());

        type_ascii(&mut eng, "rmf"); // 글
        assert_eq!(eng.reset(), KeyResponse::flush_and_bypass("글".into()));
        assert_eq!(eng.reset(), KeyResponse::bypass());
    }

    #[test]
    fn caps_lock_does_not_force_shifted_jamo() {
        let mut eng = hangul_engine();
        // With CapsLock ON and Shift OFF, XKB sends 'R' with CAPS_LOCK; should type ㄱ, not ㄲ
        let r1 = press(&mut eng, b'R' as u32, Modifiers::CAPS_LOCK);
        assert_eq!(r1.preedit.as_deref(), Some("ㄱ"));
        let r2 = press(&mut eng, b'K' as u32, Modifiers::CAPS_LOCK);
        assert_eq!(r2.preedit.as_deref(), Some("가"));

        // With CapsLock ON and Shift ON, XKB sends 'r' with SHIFT|CAPS_LOCK; should type ㄲ
        eng.flush();
        let r3 = press(
            &mut eng,
            b'r' as u32,
            Modifiers::SHIFT | Modifiers::CAPS_LOCK,
        );
        assert_eq!(r3.preedit.as_deref(), Some("ㄲ"));
    }

    #[test]
    fn set_mode_to_latin_flushes_active_preedit() {
        let mut eng = hangul_engine();
        type_ascii(&mut eng, "gks");
        let resp = eng.set_mode(InputMode::Latin);
        assert_eq!(resp, KeyResponse::flush_and_bypass("한".into()));
        assert_eq!(eng.mode(), InputMode::Latin);
        assert!(!eng.has_preedit());
    }

    #[test]
    fn modifier_release_toggle_solo_alt_r_and_os_repeat_keeps_press_release_symmetric() {
        let cfg = Config {
            toggle_modifier_on_release: true,
            ..Config::default()
        };
        let mut eng = HangulEngine::with_mode(cfg, InputMode::Hangul);
        type_ascii(&mut eng, "gks"); // 한

        // Press Alt_R: armed and bypassed (handled=false), mode and preedit unchanged.
        assert_eq!(
            press(&mut eng, keysym::ALT_R, Modifiers::empty()),
            KeyResponse::bypass()
        );
        assert_eq!(eng.mode(), InputMode::Hangul);
        assert_eq!(eng.preedit(), "한");

        // Repeated Alt_R Press (OS key repeat of same keysym) MUST NOT cancel pending toggle.
        assert_eq!(
            press(&mut eng, keysym::ALT_R, Modifiers::ALT),
            KeyResponse::bypass()
        );
        assert_eq!(eng.mode(), InputMode::Hangul);

        // Solo Release Alt_R: flushes preedit, toggles mode, and returns handled=false.
        assert_eq!(
            release(&mut eng, keysym::ALT_R, Modifiers::ALT),
            KeyResponse::flush_and_bypass("한".into())
        );
        assert_eq!(eng.mode(), InputMode::Latin);
        assert!(!eng.has_preedit());

        // Second solo Alt_R press/release toggles back to Hangul (handled=false, no commit).
        assert_eq!(
            press(&mut eng, keysym::ALT_R, Modifiers::empty()),
            KeyResponse::bypass()
        );
        assert_eq!(
            release(&mut eng, keysym::ALT_R, Modifiers::ALT),
            KeyResponse::bypass()
        );
        assert_eq!(eng.mode(), InputMode::Hangul);
    }

    #[test]
    fn modifier_release_toggle_cancels_on_shortcut_or_reset_and_preserves_non_modifier_press() {
        let cfg = Config {
            toggle_modifier_on_release: true,
            toggle_keys: vec![
                config::KeyBinding::new(keysym::HANGUL, Modifiers::empty()),
                config::KeyBinding::new(keysym::ALT_R, Modifiers::empty()),
                config::KeyBinding::new(keysym::ISO_LEVEL3_SHIFT, Modifiers::empty()),
                config::KeyBinding::new(keysym::SPACE, Modifiers::SHIFT),
            ],
            ..Config::default()
        };
        let mut eng = HangulEngine::with_mode(cfg, InputMode::Hangul);
        type_ascii(&mut eng, "rk"); // 가

        // Alt_R + Tab: Tab cancels pending toggle, flushes preedit, and Alt_R release does NOT toggle.
        assert_eq!(
            press(&mut eng, keysym::ALT_R, Modifiers::empty()),
            KeyResponse::bypass()
        );
        assert_eq!(
            press(&mut eng, keysym::TAB, Modifiers::ALT),
            KeyResponse::flush_and_bypass("가".into())
        );
        assert_eq!(
            release(&mut eng, keysym::ALT_R, Modifiers::ALT),
            KeyResponse::bypass()
        );
        assert_eq!(eng.mode(), InputMode::Hangul);

        // Alt_R followed by Reset/FocusOut cancels pending toggle.
        assert_eq!(
            press(&mut eng, keysym::ALT_R, Modifiers::empty()),
            KeyResponse::bypass()
        );
        assert_eq!(eng.flush(), KeyResponse::bypass());
        assert_eq!(
            release(&mut eng, keysym::ALT_R, Modifiers::ALT),
            KeyResponse::bypass()
        );
        assert_eq!(eng.mode(), InputMode::Hangul);

        // ISO_Level3_Shift solo release toggles cleanly (handled=false).
        assert_eq!(
            press(&mut eng, keysym::ISO_LEVEL3_SHIFT, Modifiers::empty()),
            KeyResponse::bypass()
        );
        assert_eq!(
            release(&mut eng, keysym::ISO_LEVEL3_SHIFT, Modifiers::empty()),
            KeyResponse::bypass()
        );
        assert_eq!(eng.mode(), InputMode::Latin);

        // Non-modifier toggles (Shift+Space, Hangul) still fire immediately on Press.
        assert_eq!(
            press(&mut eng, keysym::SPACE, Modifiers::SHIFT),
            KeyResponse::handled()
        );
        assert_eq!(eng.mode(), InputMode::Hangul);
    }

    fn sebeolsik_engine(layout: config::HangulLayout, flexible: bool) -> HangulEngine {
        let cfg = Config {
            layout,
            flexible_compose_order: flexible,
            ..Config::default()
        };
        HangulEngine::with_mode(cfg, InputMode::Hangul)
    }

    fn press_hw(
        engine: &mut HangulEngine,
        keycode: u32,
        keysym: u32,
        mods: Modifiers,
    ) -> KeyResponse {
        engine.process_key(keycode, keysym, mods, true)
    }

    fn type_hw_and_flush(engine: &mut HangulEngine, keys: &[(u32, bool)]) -> String {
        let mut out = String::new();
        for &(kc, shifted) in keys {
            let mods = if shifted {
                Modifiers::SHIFT
            } else {
                Modifiers::empty()
            };
            let resp = press_hw(engine, kc, 0, mods);
            assert!(
                resp.handled,
                "expected evdev keycode {kc} (shift={shifted}) to be handled"
            );
            if let Some(c) = resp.commit {
                out.push_str(&c);
            }
        }
        if let Some(c) = engine.flush().commit {
            out.push_str(&c);
        }
        out
    }

    #[test]
    fn sebeolsik_390_basic_sentences_and_no_dokkaebibul() {
        use protocol::keycode::*;

        let mut eng = sebeolsik_engine(config::HangulLayout::Sebeolsik390, false);
        // 안(j f s) 녕(h e a) 하(m f) 세(n c) 요(j 4)
        let hello = type_hw_and_flush(
            &mut eng,
            &[
                (KEY_J, false),
                (KEY_F, false),
                (KEY_S, false),
                (KEY_H, false),
                (KEY_E, false),
                (KEY_A, false),
                (KEY_M, false),
                (KEY_F, false),
                (KEY_N, false),
                (KEY_C, false),
                (KEY_J, false),
                (KEY_4, false),
            ],
        );
        assert_eq!(hello, "안녕하세요");

        // 한(m f s) + ㅏ(f): 3-bulsik does NOT steal jongseong into next choseong.
        assert_eq!(
            press_hw(&mut eng, KEY_M, 0, Modifiers::empty())
                .preedit
                .as_deref(),
            Some("ㅎ")
        );
        assert_eq!(
            press_hw(&mut eng, KEY_F, 0, Modifiers::empty())
                .preedit
                .as_deref(),
            Some("하")
        );
        assert_eq!(
            press_hw(&mut eng, KEY_S, 0, Modifiers::empty())
                .preedit
                .as_deref(),
            Some("한")
        );
        let r = press_hw(&mut eng, KEY_F, 0, Modifiers::empty());
        assert_eq!(r.commit.as_deref(), Some("한"));
        assert_eq!(r.preedit.as_deref(), Some("ㅏ"));
        assert_eq!(eng.flush().commit.as_deref(), Some("ㅏ"));
    }

    #[test]
    fn sebeolsik_390_doubled_choseong_and_backspace() {
        use protocol::keycode::*;

        let mut eng = sebeolsik_engine(config::HangulLayout::Sebeolsik390, false);
        // 까(k k f) 떠(u u t) 빵(; ; f a) 쌌(n n f 2) 짠(l l f s)
        let text = type_hw_and_flush(
            &mut eng,
            &[
                (KEY_K, false),
                (KEY_K, false),
                (KEY_F, false),
                (KEY_U, false),
                (KEY_U, false),
                (KEY_T, false),
                (KEY_SEMICOLON, false),
                (KEY_SEMICOLON, false),
                (KEY_F, false),
                (KEY_A, false),
                (KEY_N, false),
                (KEY_N, false),
                (KEY_F, false),
                (KEY_2, false),
                (KEY_L, false),
                (KEY_L, false),
                (KEY_F, false),
                (KEY_S, false),
            ],
        );
        assert_eq!(text, "까떠빵쌌짠");

        // BackSpace on 까 decomposes 까 -> ㄲ -> ㄱ -> "" -> bypass.
        press_hw(&mut eng, KEY_K, 0, Modifiers::empty());
        press_hw(&mut eng, KEY_K, 0, Modifiers::empty());
        press_hw(&mut eng, KEY_F, 0, Modifiers::empty());
        assert_eq!(eng.preedit(), "까");

        assert_eq!(
            press(&mut eng, keysym::BACKSPACE, Modifiers::empty()),
            KeyResponse {
                handled: true,
                commit: None,
                preedit: Some("ㄲ".into()),
            }
        );
        assert_eq!(
            press(&mut eng, keysym::BACKSPACE, Modifiers::empty()),
            KeyResponse {
                handled: true,
                commit: None,
                preedit: Some("ㄱ".into()),
            }
        );
        assert_eq!(
            press(&mut eng, keysym::BACKSPACE, Modifiers::empty()),
            KeyResponse {
                handled: true,
                commit: None,
                preedit: Some(String::new()),
            }
        );
        assert_eq!(
            press(&mut eng, keysym::BACKSPACE, Modifiers::empty()),
            KeyResponse::bypass()
        );

        // Regression check: 2-bulsik ㄱ+ㄱ MUST NOT merge into ㄲ (commits ㄱ, preedits ㄱ).
        let mut dub = hangul_engine();
        let r1 = press_hw(&mut dub, KEY_R, b'r' as u32, Modifiers::empty());
        assert_eq!(r1.commit, None);
        assert_eq!(r1.preedit.as_deref(), Some("ㄱ"));
        let r2 = press_hw(&mut dub, KEY_R, b'r' as u32, Modifiers::empty());
        assert_eq!(r2.commit.as_deref(), Some("ㄱ"));
        assert_eq!(r2.preedit.as_deref(), Some("ㄱ"));
    }

    #[test]
    fn sebeolsik_390_compound_vowels_and_jongseong() {
        use protocol::keycode::*;

        let mut eng = sebeolsik_engine(config::HangulLayout::Sebeolsik390, false);
        // 과(k / f) 괘(k v r) 괴(k / d) 궈(k 9 t) 궤(k b c) 귀(k 9 d) 긔(k g d)
        let vowels = type_hw_and_flush(
            &mut eng,
            &[
                (KEY_K, false),
                (KEY_SLASH, false),
                (KEY_F, false),
                (KEY_K, false),
                (KEY_V, false),
                (KEY_R, false),
                (KEY_K, false),
                (KEY_SLASH, false),
                (KEY_D, false),
                (KEY_K, false),
                (KEY_9, false),
                (KEY_T, false),
                (KEY_K, false),
                (KEY_B, false),
                (KEY_C, false),
                (KEY_K, false),
                (KEY_9, false),
                (KEY_D, false),
                (KEY_K, false),
                (KEY_G, false),
                (KEY_D, false),
            ],
        );
        assert_eq!(vowels, "과괘괴궈궤귀긔");

        // Dedicated compound jongseong (닭: u f S-D) and two-key compound jongseong (앉: j f s S-1).
        let finals = type_hw_and_flush(
            &mut eng,
            &[
                (KEY_U, false),
                (KEY_F, false),
                (KEY_D, true),
                (KEY_J, false),
                (KEY_F, false),
                (KEY_S, false),
                (KEY_1, true),
            ],
        );
        assert_eq!(finals, "닭앉");
    }

    #[test]
    fn sebeolsik_390_literal_layer_and_numpad_bypass() {
        use protocol::keycode::*;

        let mut eng = sebeolsik_engine(config::HangulLayout::Sebeolsik390, false);

        // Literal with empty preedit emits commit_only (preedit=None).
        let at = press_hw(&mut eng, KEY_2, b'"' as u32, Modifiers::SHIFT);
        assert_eq!(at, KeyResponse::commit_only("@".into()));

        // Literal while composing flushes preedit + appends literal atomically.
        press_hw(&mut eng, KEY_K, 0, Modifiers::empty());
        press_hw(&mut eng, KEY_F, 0, Modifiers::empty());
        assert_eq!(eng.preedit(), "가");
        let slash = press_hw(&mut eng, KEY_G, b'G' as u32, Modifiers::SHIFT);
        assert_eq!(slash, KeyResponse::flush_and_handle("가/".into()));
        assert!(!eng.has_preedit());

        // Shifted number pad (Shift+J/K/L -> 4/5/6, Shift+N/M/,/. -> 0/1/2/3).
        let digits = type_hw_and_flush(
            &mut eng,
            &[
                (KEY_J, true),
                (KEY_K, true),
                (KEY_L, true),
                (KEY_N, true),
                (KEY_M, true),
                (KEY_COMMA, true),
                (KEY_DOT, true),
            ],
        );
        assert_eq!(digits, "4560123");

        // Numpad keys flush preedit and bypass cleanly.
        press_hw(&mut eng, KEY_K, 0, Modifiers::empty());
        press_hw(&mut eng, KEY_F, 0, Modifiers::empty());
        let kp = press_hw(&mut eng, KEY_KP4, 0xffb4, Modifiers::empty());
        assert_eq!(kp, KeyResponse::flush_and_bypass("가".into()));

        // Unshifted comma/period bypass in 390.
        assert_eq!(
            press_hw(&mut eng, KEY_COMMA, b',' as u32, Modifiers::empty()),
            KeyResponse::bypass()
        );
        assert_eq!(
            press_hw(&mut eng, KEY_DOT, b'.' as u32, Modifiers::empty()),
            KeyResponse::bypass()
        );
    }

    #[test]
    fn sebeolsik_final_layout_specifics() {
        use protocol::keycode::*;

        let mut eng = sebeolsik_engine(config::HangulLayout::SebeolsikFinal, false);
        // 앉(j f S-E) 앏(j f S-D) 앇(j f S-V) 갂(k f S-1) 얘(j S-G)
        let text = type_hw_and_flush(
            &mut eng,
            &[
                (KEY_J, false),
                (KEY_F, false),
                (KEY_E, true),
                (KEY_J, false),
                (KEY_F, false),
                (KEY_D, true),
                (KEY_J, false),
                (KEY_F, false),
                (KEY_V, true),
                (KEY_K, false),
                (KEY_F, false),
                (KEY_1, true),
                (KEY_J, false),
                (KEY_G, true),
            ],
        );
        assert_eq!(text, "앉앏앇갂얘");

        // Final-specific literals: `*`, `※`, `“`, `”`, `·`, `1`, `2`, `3`.
        let symbols = type_hw_and_flush(
            &mut eng,
            &[
                (KEY_GRAVE, false),
                (KEY_GRAVE, true),
                (KEY_7, true),
                (KEY_8, true),
                (KEY_APOSTROPHE, true),
                (KEY_J, true),
                (KEY_K, true),
                (KEY_L, true),
            ],
        );
        assert_eq!(symbols, "*※“”·123");
    }

    #[test]
    fn physical_keycode_invariance_uk_qwerty_and_dvorak() {
        use protocol::keycode::*;

        // 1. UK QWERTY + Sebeolsik 390:
        //    UK sends `"` on Shift+2 and `@` on Shift+' (swapped vs US).
        let mut uk_eng = sebeolsik_engine(config::HangulLayout::Sebeolsik390, false);

        // In Latin mode, UK keys bypass untouched so OS produces UK `"` and `£`.
        uk_eng.set_mode(InputMode::Latin);
        assert_eq!(
            press_hw(&mut uk_eng, KEY_2, b'"' as u32, Modifiers::SHIFT),
            KeyResponse::bypass()
        );
        assert_eq!(
            press_hw(&mut uk_eng, KEY_3, 0x00a3, Modifiers::SHIFT),
            KeyResponse::bypass()
        );

        // In Hangul mode, physical keycodes produce canonical 3-bulsik 390 output regardless of UK keysyms.
        uk_eng.set_mode(InputMode::Hangul);
        assert_eq!(
            press_hw(&mut uk_eng, KEY_2, b'"' as u32, Modifiers::SHIFT),
            KeyResponse::commit_only("@".into())
        );
        assert_eq!(
            press_hw(&mut uk_eng, KEY_APOSTROPHE, b'@' as u32, Modifiers::SHIFT),
            KeyResponse::commit_only("\"".into())
        );
        // Unshifted KEY_APOSTROPHE -> ㅌ, KEY_F -> ㅏ => 타
        press_hw(
            &mut uk_eng,
            KEY_APOSTROPHE,
            b'\'' as u32,
            Modifiers::empty(),
        );
        press_hw(&mut uk_eng, KEY_F, b'f' as u32, Modifiers::empty());
        assert_eq!(uk_eng.flush().commit.as_deref(), Some("타"));

        // UK ISO extra key (KEY_102ND = 86, `\`/`|`) bypasses cleanly.
        assert_eq!(
            press_hw(&mut uk_eng, KEY_102ND, b'\\' as u32, Modifiers::empty()),
            KeyResponse::bypass()
        );

        // 2. Dvorak + Dubeolsik:
        //    Physical KEY_R/KEY_K/KEY_S emit Dvorak keysyms `'p'`/`'t'`/`'o'`, yet compose `간`.
        let mut dvorak_dub = hangul_engine();
        press_hw(&mut dvorak_dub, KEY_R, b'p' as u32, Modifiers::empty());
        press_hw(&mut dvorak_dub, KEY_K, b't' as u32, Modifiers::empty());
        press_hw(&mut dvorak_dub, KEY_S, b'o' as u32, Modifiers::empty());
        assert_eq!(dvorak_dub.flush().commit.as_deref(), Some("간"));

        // CapsLock on hardware KEY_R (even with uppercase keysym) stays unshifted `ㄱ`.
        let caps_r = press_hw(&mut dvorak_dub, KEY_R, b'P' as u32, Modifiers::CAPS_LOCK);
        assert_eq!(caps_r.preedit.as_deref(), Some("ㄱ"));
        dvorak_dub.flush();

        // 3. Dvorak + Sebeolsik 390:
        //    Physical KEY_K/KEY_F/KEY_S emit Dvorak keysyms `'t'`/`'u'`/`'o'`, yet compose `간`.
        let mut dvorak_390 = sebeolsik_engine(config::HangulLayout::Sebeolsik390, false);
        press_hw(&mut dvorak_390, KEY_K, b't' as u32, Modifiers::empty());
        press_hw(&mut dvorak_390, KEY_F, b'u' as u32, Modifiers::empty());
        press_hw(&mut dvorak_390, KEY_S, b'o' as u32, Modifiers::empty());
        assert_eq!(dvorak_390.flush().commit.as_deref(), Some("간"));
    }

    #[test]
    fn sebeolsik_flexible_compose_order_moachigi() {
        use protocol::keycode::*;

        // Strict order (default false): ㅏ + ㄱ does NOT combine; ㄱ + $ㄱ does NOT combine.
        let mut strict = sebeolsik_engine(config::HangulLayout::Sebeolsik390, false);
        press_hw(&mut strict, KEY_F, 0, Modifiers::empty()); // ㅏ
        let r = press_hw(&mut strict, KEY_K, 0, Modifiers::empty()); // ㄱ
        assert_eq!(r.commit.as_deref(), Some("ㅏ"));
        assert_eq!(r.preedit.as_deref(), Some("ㄱ"));
        let r2 = press_hw(&mut strict, KEY_X, 0, Modifiers::empty()); // $ㄱ
        assert_eq!(r2.commit.as_deref(), Some("ㄱ"));
        assert_eq!(r2.preedit.as_deref(), Some("ㄱ"));

        // Flexible order (true): ㅏ + ㄱ -> 가
        let mut flex = sebeolsik_engine(config::HangulLayout::Sebeolsik390, true);
        assert_eq!(
            press_hw(&mut flex, KEY_F, 0, Modifiers::empty())
                .preedit
                .as_deref(),
            Some("ㅏ")
        );
        let r = press_hw(&mut flex, KEY_K, 0, Modifiers::empty());
        assert_eq!(r.commit, None);
        assert_eq!(r.preedit.as_deref(), Some("가"));
        assert_eq!(flex.flush().commit.as_deref(), Some("가"));

        // Flexible order: ㄱ + $ㄱ + ㅏ -> 각
        press_hw(&mut flex, KEY_K, 0, Modifiers::empty()); // ㄱ
        let mid = press_hw(&mut flex, KEY_X, 0, Modifiers::empty()); // $ㄱ
        assert_eq!(mid.commit, None);
        assert_eq!(mid.preedit.as_deref(), Some("ㄱㄱ"));
        let done = press_hw(&mut flex, KEY_F, 0, Modifiers::empty()); // ㅏ
        assert_eq!(done.commit, None);
        assert_eq!(done.preedit.as_deref(), Some("각"));
        assert_eq!(flex.flush().commit.as_deref(), Some("각"));

        // Flexible order: $ㄱ + ㅏ + ㄱ -> 각
        press_hw(&mut flex, KEY_X, 0, Modifiers::empty()); // $ㄱ
        let mid2 = press_hw(&mut flex, KEY_F, 0, Modifiers::empty()); // ㅏ
        assert_eq!(mid2.commit, None);
        assert_eq!(mid2.preedit.as_deref(), Some("ㅏㄱ"));
        let done2 = press_hw(&mut flex, KEY_K, 0, Modifiers::empty()); // ㄱ
        assert_eq!(done2.commit, None);
        assert_eq!(done2.preedit.as_deref(), Some("각"));
        assert_eq!(flex.flush().commit.as_deref(), Some("각"));

        // Flexible order: out-of-order compound vowel ㅏ + ㅗ + ㄱ -> 과
        press_hw(&mut flex, KEY_F, 0, Modifiers::empty()); // ㅏ
        press_hw(&mut flex, KEY_SLASH, 0, Modifiers::empty()); // ㅗ -> ㅘ
        press_hw(&mut flex, KEY_K, 0, Modifiers::empty()); // ㄱ -> 과
        assert_eq!(flex.flush().commit.as_deref(), Some("과"));

        // BackSpace in intermediate (cho + jong) removes jong first.
        press_hw(&mut flex, KEY_K, 0, Modifiers::empty());
        press_hw(&mut flex, KEY_X, 0, Modifiers::empty());
        assert_eq!(flex.preedit(), "ㄱㄱ");
        assert_eq!(
            press(&mut flex, keysym::BACKSPACE, Modifiers::empty())
                .preedit
                .as_deref(),
            Some("ㄱ")
        );
        assert_eq!(
            press(&mut flex, keysym::BACKSPACE, Modifiers::empty())
                .preedit
                .as_deref(),
            Some("")
        );
    }

    #[test]
    fn update_config_switches_layout_flushes_preedit_and_preserves_mode() {
        use protocol::keycode::*;

        let mut eng = hangul_engine();
        assert_eq!(eng.mode(), InputMode::Hangul);
        press_hw(&mut eng, KEY_R, b'r' as u32, Modifiers::empty()); // ㄱ
        press_hw(&mut eng, KEY_K, b'k' as u32, Modifiers::empty()); // 가
        assert_eq!(eng.preedit(), "가");

        // Switching to Sebeolsik 390 flushes `가`, keeps Hangul mode, and applies 390 immediately.
        let new_cfg = Config {
            layout: config::HangulLayout::Sebeolsik390,
            flexible_compose_order: true,
            ..Config::default()
        };
        let resp = eng.update_config(new_cfg);
        assert_eq!(resp, KeyResponse::flush_and_bypass("가".into()));
        assert_eq!(eng.mode(), InputMode::Hangul);
        assert!(!eng.has_preedit());

        // Now `KEY_F (ㅏ)` + `KEY_K (ㄱ)` composes `가` via Sebeolsik 390 + flexible order.
        press_hw(&mut eng, KEY_F, 0, Modifiers::empty());
        press_hw(&mut eng, KEY_K, 0, Modifiers::empty());
        assert_eq!(eng.flush().commit.as_deref(), Some("가"));
    }

    #[test]
    fn dubeolsik_compose_choseong_ssang_opt_in_and_backspace() {
        use protocol::keycode::*;

        let mut eng = HangulEngine::with_mode(
            Config {
                compose_choseong_ssang: true,
                ..Config::default()
            },
            InputMode::Hangul,
        );

        // All 5 ssang pairs at syllable start + vowel: 까, 따, 빠, 싸, 짜
        for (kc, expected_ssang, expected_syl) in [
            (KEY_R, "ㄲ", "까"),
            (KEY_E, "ㄸ", "따"),
            (KEY_Q, "ㅃ", "빠"),
            (KEY_T, "ㅆ", "싸"),
            (KEY_W, "ㅉ", "짜"),
        ] {
            let r1 = press_hw(&mut eng, kc, 0, Modifiers::empty());
            assert_eq!(r1.commit, None);
            let r2 = press_hw(&mut eng, kc, 0, Modifiers::empty());
            assert_eq!(r2.commit, None);
            assert_eq!(r2.preedit.as_deref(), Some(expected_ssang));
            let r3 = press_hw(&mut eng, KEY_K, 0, Modifiers::empty()); // ㅏ
            assert_eq!(r3.commit, None);
            assert_eq!(r3.preedit.as_deref(), Some(expected_syl));
            assert_eq!(eng.flush().commit.as_deref(), Some(expected_syl));
        }

        // Triple tap: ㄱ + ㄱ + ㄱ -> commits ㄲ, preedit ㄱ
        press_hw(&mut eng, KEY_R, 0, Modifiers::empty());
        press_hw(&mut eng, KEY_R, 0, Modifiers::empty());
        let r3 = press_hw(&mut eng, KEY_R, 0, Modifiers::empty());
        assert_eq!(r3.commit.as_deref(), Some("ㄲ"));
        assert_eq!(r3.preedit.as_deref(), Some("ㄱ"));
        eng.flush();

        // BackSpace decomposes 까 -> ㄲ -> ㄱ -> ""
        press_hw(&mut eng, KEY_R, 0, Modifiers::empty());
        press_hw(&mut eng, KEY_R, 0, Modifiers::empty());
        press_hw(&mut eng, KEY_K, 0, Modifiers::empty());
        assert_eq!(eng.preedit(), "까");
        assert_eq!(
            press(&mut eng, keysym::BACKSPACE, Modifiers::empty())
                .preedit
                .as_deref(),
            Some("ㄲ")
        );
        assert_eq!(
            press(&mut eng, keysym::BACKSPACE, Modifiers::empty())
                .preedit
                .as_deref(),
            Some("ㄱ")
        );
        assert_eq!(
            press(&mut eng, keysym::BACKSPACE, Modifiers::empty())
                .preedit
                .as_deref(),
            Some("")
        );

        // `학교` (ㅎ+ㅏ+ㄱ + ㄱ+ㅛ) stays unbroken: jongseong ㄱ + next ㄱ does NOT merge
        let mut out = String::new();
        for kc in [KEY_G, KEY_K, KEY_R, KEY_R, KEY_Y] {
            let r = press_hw(&mut eng, kc, 0, Modifiers::empty());
            if let Some(c) = r.commit {
                out.push_str(&c);
            }
        }
        if let Some(c) = eng.flush().commit {
            out.push_str(&c);
        }
        assert_eq!(out, "학교");

        // `안까` (ㅇ+ㅏ+ㄴ + ㄱ+ㄱ+ㅏ): after non-combinable jongseong ㄴ, ㄱ+ㄱ forms ㄲ
        let mut out2 = String::new();
        for kc in [KEY_D, KEY_K, KEY_S, KEY_R, KEY_R, KEY_K] {
            let r = press_hw(&mut eng, kc, 0, Modifiers::empty());
            if let Some(c) = r.commit {
                out2.push_str(&c);
            }
        }
        if let Some(c) = eng.flush().commit {
            out2.push_str(&c);
        }
        assert_eq!(out2, "안까");

        // Non-ssang consonants (ㅋ+ㅋ) still commit & repeat normally.
        press_hw(&mut eng, KEY_Z, 0, Modifiers::empty());
        let kk = press_hw(&mut eng, KEY_Z, 0, Modifiers::empty());
        assert_eq!(kk.commit.as_deref(), Some("ㅋ"));
        assert_eq!(kk.preedit.as_deref(), Some("ㅋ"));
        eng.flush();

        // Standalone compound consonants without a vowel: ㅂ+ㅅ -> ㅄ, ㄱ+ㅅ -> ㄳ, ㄹ+ㄱ -> ㄺ, ㄴ+ㅎ -> ㄶ
        for (k1, k2, expected) in [
            (KEY_Q, KEY_T, "ㅄ"),
            (KEY_R, KEY_T, "ㄳ"),
            (KEY_F, KEY_R, "ㄺ"),
            (KEY_S, KEY_G, "ㄶ"),
            (KEY_S, KEY_W, "ㄵ"),
            (KEY_F, KEY_A, "ㄻ"),
            (KEY_F, KEY_Q, "ㄼ"),
            (KEY_F, KEY_T, "ㄽ"),
            (KEY_F, KEY_X, "ㄾ"),
            (KEY_F, KEY_V, "ㄿ"),
            (KEY_F, KEY_G, "ㅀ"),
        ] {
            let r1 = press_hw(&mut eng, k1, 0, Modifiers::empty());
            assert_eq!(r1.commit, None);
            let r2 = press_hw(&mut eng, k2, 0, Modifiers::empty());
            assert_eq!(r2.commit, None);
            assert_eq!(r2.preedit.as_deref(), Some(expected));
            assert_eq!(eng.flush().commit.as_deref(), Some(expected));
        }

        // Standalone compound + vowel (도깨비불): ㅂ + ㅅ + ㅏ -> commit ㅂ, preedit 사
        press_hw(&mut eng, KEY_Q, 0, Modifiers::empty());
        press_hw(&mut eng, KEY_T, 0, Modifiers::empty());
        let v = press_hw(&mut eng, KEY_K, 0, Modifiers::empty());
        assert_eq!(v.commit.as_deref(), Some("ㅂ"));
        assert_eq!(v.preedit.as_deref(), Some("사"));
        assert_eq!(eng.flush().commit.as_deref(), Some("사"));

        // Standalone compound + consonant: ㅂ + ㅅ + ㄱ -> commit ㅄ, preedit ㄱ
        press_hw(&mut eng, KEY_Q, 0, Modifiers::empty());
        press_hw(&mut eng, KEY_T, 0, Modifiers::empty());
        let c3 = press_hw(&mut eng, KEY_R, 0, Modifiers::empty());
        assert_eq!(c3.commit.as_deref(), Some("ㅄ"));
        assert_eq!(c3.preedit.as_deref(), Some("ㄱ"));
        eng.flush();

        // Standalone compound + BackSpace restores choseong so vowel/ssang still compose:
        // ㅂ + ㅅ -> ㅄ -> BackSpace -> ㅂ -> ㅏ -> 바
        press_hw(&mut eng, KEY_Q, 0, Modifiers::empty());
        press_hw(&mut eng, KEY_T, 0, Modifiers::empty());
        assert_eq!(eng.preedit(), "ㅄ");
        assert_eq!(
            press(&mut eng, keysym::BACKSPACE, Modifiers::empty())
                .preedit
                .as_deref(),
            Some("ㅂ")
        );
        let ba = press_hw(&mut eng, KEY_K, 0, Modifiers::empty());
        assert_eq!(ba.commit, None);
        assert_eq!(ba.preedit.as_deref(), Some("바"));
        eng.flush();

        // Toggling off via update_config restores standard ㄱ + ㄱ -> ㄱㄱ and ㅂ + ㅅ -> ㅂㅅ.
        press_hw(&mut eng, KEY_R, 0, Modifiers::empty());
        let flush_resp = eng.update_config(Config::default());
        assert_eq!(flush_resp, KeyResponse::flush_and_bypass("ㄱ".into()));
        press_hw(&mut eng, KEY_R, 0, Modifiers::empty());
        let gg = press_hw(&mut eng, KEY_R, 0, Modifiers::empty());
        assert_eq!(gg.commit.as_deref(), Some("ㄱ"));
        assert_eq!(gg.preedit.as_deref(), Some("ㄱ"));
        eng.flush();

        press_hw(&mut eng, KEY_Q, 0, Modifiers::empty());
        let bs = press_hw(&mut eng, KEY_T, 0, Modifiers::empty());
        assert_eq!(bs.commit.as_deref(), Some("ㅂ"));
        assert_eq!(bs.preedit.as_deref(), Some("ㅅ"));
    }

    #[test]
    fn altgr_and_level5_flush_active_hangul_and_bypass_physical_lookup() {
        use protocol::keycode::*;

        // 1. Default Dubeolsik: composing "한", pressing AltGr alone keeps preedit,
        //    then AltGr+e (é) flushes "한" and bypasses instead of typing ㄷ.
        let mut eng = hangul_engine();
        for (kc, sym) in [(KEY_G, b'g'), (KEY_K, b'k'), (KEY_S, b's')] {
            eng.process_key(kc, sym as u32, Modifiers::empty(), true);
        }
        assert_eq!(eng.preedit(), "한");

        assert_eq!(
            eng.process_key(100, keysym::ISO_LEVEL3_SHIFT, Modifiers::empty(), true),
            KeyResponse::bypass()
        );
        assert_eq!(eng.preedit(), "한");

        assert_eq!(
            eng.process_key(KEY_E, 0x00e9, Modifiers::ALT_GR, true),
            KeyResponse::flush_and_bypass("한".into())
        );
        assert!(!eng.has_preedit());
        assert_eq!(eng.mode(), InputMode::Hangul);

        // 2. Sebeolsik 390: physical KEY_4 normally maps to ㅛ, but AltGr+4 (€) must flush & bypass.
        let cfg_390 = Config {
            layout: config::HangulLayout::Sebeolsik390,
            ..Config::default()
        };
        let mut eng_390 = HangulEngine::with_mode(cfg_390, InputMode::Hangul);
        eng_390.process_key(KEY_K, b'k' as u32, Modifiers::empty(), true);
        eng_390.process_key(KEY_F, b'f' as u32, Modifiers::empty(), true);
        assert_eq!(eng_390.preedit(), "가");

        assert_eq!(
            eng_390.process_key(KEY_4, 0x20ac, Modifiers::ALT_GR, true),
            KeyResponse::flush_and_bypass("가".into())
        );
        assert!(!eng_390.has_preedit());

        // 3. Level5 modifier press preserves preedit; Level5+key flushes & bypasses.
        eng_390.process_key(KEY_K, b'k' as u32, Modifiers::empty(), true);
        assert_eq!(
            eng_390.process_key(0, keysym::ISO_LEVEL5_SHIFT, Modifiers::empty(), true),
            KeyResponse::bypass()
        );
        assert_eq!(eng_390.preedit(), "ㄱ");
        assert_eq!(
            eng_390.process_key(KEY_K, 0x2192, Modifiers::LEVEL5, true),
            KeyResponse::flush_and_bypass("ㄱ".into())
        );
    }

    #[test]
    fn altgr_toggle_on_release_toggles_on_solo_tap_but_bypasses_chords() {
        use protocol::keycode::*;

        let cfg = Config::from_toml_str(
            r#"
toggle_keys = ["Hangul", "AltGr", "Shift+Space"]
toggle_modifier_on_release = true
"#,
        )
        .expect("parse AltGr release-toggle config");
        let mut eng = HangulEngine::with_mode(cfg, InputMode::Hangul);

        // 1. Chord AltGr+e while composing "한": cancels pending toggle, flushes "한", stays Hangul.
        for (kc, sym) in [(KEY_G, b'g'), (KEY_K, b'k'), (KEY_S, b's')] {
            eng.process_key(kc, sym as u32, Modifiers::empty(), true);
        }
        assert_eq!(
            eng.process_key(100, keysym::ISO_LEVEL3_SHIFT, Modifiers::ALT_GR, true),
            KeyResponse::bypass()
        );
        assert_eq!(
            eng.process_key(KEY_E, 0x00e9, Modifiers::ALT_GR, true),
            KeyResponse::flush_and_bypass("한".into())
        );
        assert_eq!(
            eng.process_key(KEY_E, 0x00e9, Modifiers::ALT_GR, false),
            KeyResponse::bypass()
        );
        assert_eq!(
            eng.process_key(100, keysym::ISO_LEVEL3_SHIFT, Modifiers::empty(), false),
            KeyResponse::bypass()
        );
        assert_eq!(eng.mode(), InputMode::Hangul);

        // 2. Solo AltGr press+release flushes preedit and toggles Hangul -> Latin.
        eng.process_key(KEY_R, b'r' as u32, Modifiers::empty(), true);
        assert_eq!(
            eng.process_key(100, keysym::ISO_LEVEL3_SHIFT, Modifiers::ALT_GR, true),
            KeyResponse::bypass()
        );
        assert_eq!(
            eng.process_key(100, keysym::ISO_LEVEL3_SHIFT, Modifiers::empty(), false),
            KeyResponse::flush_and_bypass("ㄱ".into())
        );
        assert_eq!(eng.mode(), InputMode::Latin);
    }

    #[test]
    fn would_toggle_and_suppress_duplicate_toggle_press_and_release() {
        // 1. Press toggle (Shift+Space): would_toggle is true, suppress arms held_toggle_key
        //    and returns handled() so Space never leaks and OS auto-repeat stays suppressed.
        let mut eng = HangulEngine::with_mode(Config::default(), InputMode::Latin);
        assert!(eng.would_toggle(57, keysym::SPACE, Modifiers::SHIFT, true));
        assert_eq!(
            eng.suppress_duplicate_toggle(57, keysym::SPACE, true),
            KeyResponse::handled()
        );
        assert_eq!(eng.mode(), InputMode::Latin);
        assert!(!eng.would_toggle(57, keysym::SPACE, Modifiers::SHIFT, true));
        assert_eq!(
            eng.process_key(57, keysym::SPACE, Modifiers::SHIFT, true),
            KeyResponse::handled()
        );
        assert_eq!(eng.mode(), InputMode::Latin);

        // Physical Release disarms held_toggle_key so the next Shift+Space toggles normally.
        assert_eq!(
            eng.process_key(57, keysym::SPACE, Modifiers::SHIFT, false),
            KeyResponse::bypass()
        );
        assert!(eng.would_toggle(57, keysym::SPACE, Modifiers::SHIFT, true));
        assert_eq!(
            eng.process_key(57, keysym::SPACE, Modifiers::SHIFT, true),
            KeyResponse::handled()
        );
        assert_eq!(eng.mode(), InputMode::Hangul);

        // 2. Release toggle (toggle_modifier_on_release = true): arm on Press, suppress on Release
        //    preserves mode and active preedit while returning bypass() for Press/Release symmetry.
        let cfg = Config {
            toggle_modifier_on_release: true,
            ..Config::default()
        };
        let mut rel_eng = HangulEngine::with_mode(cfg, InputMode::Hangul);
        type_ascii(&mut rel_eng, "rk"); // 가
        assert!(!rel_eng.would_toggle(100, keysym::ALT_R, Modifiers::ALT, true));
        assert_eq!(
            rel_eng.process_key(100, keysym::ALT_R, Modifiers::ALT, true),
            KeyResponse::bypass()
        );
        assert!(rel_eng.would_toggle(100, keysym::ALT_R, Modifiers::empty(), false));
        assert_eq!(
            rel_eng.suppress_duplicate_toggle(100, keysym::ALT_R, false),
            KeyResponse::bypass()
        );
        assert_eq!(rel_eng.mode(), InputMode::Hangul);
        assert_eq!(rel_eng.preedit(), "가");
        assert!(!rel_eng.would_toggle(100, keysym::ALT_R, Modifiers::empty(), false));
    }

    #[test]
    fn suppress_duplicate_toggle_clears_held_state_on_reset_flush_and_focus_in_without_release() {
        // Case A: reset() without KeyRelease clears held_toggle_key.
        let mut eng = HangulEngine::with_mode(Config::default(), InputMode::Latin);
        assert_eq!(
            eng.suppress_duplicate_toggle(122, keysym::HANGUL, true),
            KeyResponse::handled()
        );
        assert!(!eng.would_toggle(122, keysym::HANGUL, Modifiers::empty(), true));
        let _ = eng.reset();
        assert!(eng.would_toggle(122, keysym::HANGUL, Modifiers::empty(), true));
        assert_eq!(
            eng.process_key(122, keysym::HANGUL, Modifiers::empty(), true),
            KeyResponse::handled()
        );
        assert_eq!(eng.mode(), InputMode::Hangul);

        // Case B: flush() (FocusOut) without KeyRelease clears held_toggle_key.
        let mut eng_b = HangulEngine::with_mode(Config::default(), InputMode::Latin);
        assert_eq!(
            eng_b.suppress_duplicate_toggle(57, keysym::SPACE, true),
            KeyResponse::handled()
        );
        let _ = eng_b.flush();
        assert!(eng_b.would_toggle(57, keysym::SPACE, Modifiers::SHIFT, true));
        assert_eq!(
            eng_b.process_key(57, keysym::SPACE, Modifiers::SHIFT, true),
            KeyResponse::handled()
        );
        assert_eq!(eng_b.mode(), InputMode::Hangul);

        // Case C: clear_transient_key_state() (FocusIn after missed FocusOut + KeyRelease)
        // clears both held_toggle_key and pending_release_toggle without disturbing preedit/mode.
        let cfg = Config {
            toggle_modifier_on_release: true,
            ..Config::default()
        };
        let mut eng_c = HangulEngine::with_mode(cfg, InputMode::Hangul);
        type_ascii(&mut eng_c, "rk"); // 가
        assert_eq!(
            eng_c.suppress_duplicate_toggle(122, keysym::HANGUL, true),
            KeyResponse::handled()
        );
        assert_eq!(
            eng_c.process_key(100, keysym::ALT_R, Modifiers::ALT, true),
            KeyResponse::bypass()
        );
        assert!(eng_c.would_toggle(100, keysym::ALT_R, Modifiers::empty(), false));
        eng_c.clear_transient_key_state();
        assert_eq!(eng_c.mode(), InputMode::Hangul);
        assert_eq!(eng_c.preedit(), "가");
        assert!(!eng_c.would_toggle(100, keysym::ALT_R, Modifiers::empty(), false));
        assert!(eng_c.would_toggle(122, keysym::HANGUL, Modifiers::empty(), true));
    }
}
