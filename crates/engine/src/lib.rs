//! Pure, deterministic Korean 2-bulsik IME engine with zero OS/IPC dependencies.

pub mod automaton;
pub mod dubeolsik;
pub mod jamo;

use config::Config;
use protocol::{keysym, InputMode, KeyResponse, Modifiers};

use crate::automaton::Composition;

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
            composition: Composition::Empty,
            pending_release_toggle: None,
            held_toggle_key: None,
        }
    }

    pub fn with_mode(config: Config, mode: InputMode) -> Self {
        Self {
            config,
            mode,
            composition: Composition::Empty,
            pending_release_toggle: None,
            held_toggle_key: None,
        }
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
            if self.composition.backspace() {
                return KeyResponse {
                    handled: true,
                    commit: None,
                    preedit: Some(self.composition.preedit()),
                };
            }
            return KeyResponse::bypass();
        }

        // 7. Standard 2-bulsik Hangul jamo lookup.
        if let Some(jamo_input) = dubeolsik::lookup(incoming_keysym, modifiers) {
            let commit = self.composition.feed(jamo_input);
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
        let r3 = press(&mut eng, b'r' as u32, Modifiers::SHIFT | Modifiers::CAPS_LOCK);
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
}
