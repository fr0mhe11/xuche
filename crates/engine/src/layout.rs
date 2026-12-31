//! Physical Linux evdev keycode to Hangul layout mapping tables.
//!
//! Hardware key events (`keycode != 0`) are resolved strictly by physical
//! `(evdev_keycode, Shift)` so Hangul layouts remain invariant regardless of the
//! OS/XKB Latin layout (US QWERTY, UK QWERTY, Dvorak, Colemak, QWERTZ) or
//! CapsLock state. Synthetic callers (`keycode == 0`, e.g. unit tests or OSKs)
//! fall back to normalizing US-QWERTY ASCII `keysym`s into evdev keycodes.

use config::HangulLayout;
use protocol::keycode::*;
use protocol::Modifiers;

use crate::jamo::{Choseong, Jongseong, Jungseong};

/// Semantic input action produced by a Hangul layout table lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyAction {
    /// 2-bulsik consonant that can act as choseong or jongseong (`ㄸ/ㅃ/ㅉ` have `jong: None`).
    ChoOrJong {
        cho: Choseong,
        jong: Option<Jongseong>,
    },
    /// 3-bulsik dedicated choseong.
    Choseong(Choseong),
    /// Vowel with a flag indicating whether it may initiate compound vowel composition.
    Jungseong { jung: Jungseong, composable: bool },
    /// 3-bulsik dedicated jongseong.
    Jongseong(Jongseong),
    /// Layout-defined literal character (e.g. 3-bulsik shifted number/punctuation layer).
    Literal(char),
}

const fn cho_or_jong(cho: Choseong, jong: Jongseong) -> KeyAction {
    KeyAction::ChoOrJong {
        cho,
        jong: Some(jong),
    }
}

const fn cho_only_2(cho: Choseong) -> KeyAction {
    KeyAction::ChoOrJong { cho, jong: None }
}

const fn cho(cho: Choseong) -> KeyAction {
    KeyAction::Choseong(cho)
}

const fn jung(jung: Jungseong) -> KeyAction {
    KeyAction::Jungseong {
        jung,
        composable: true,
    }
}

const fn jung_non_compose(jung: Jungseong) -> KeyAction {
    KeyAction::Jungseong {
        jung,
        composable: false,
    }
}

const fn jong(jong: Jongseong) -> KeyAction {
    KeyAction::Jongseong(jong)
}

const fn lit(ch: char) -> KeyAction {
    KeyAction::Literal(ch)
}

/// Resolves a key event to a [`KeyAction`] for the active [`HangulLayout`].
pub fn lookup(
    layout: HangulLayout,
    keycode: u32,
    keysym: u32,
    modifiers: Modifiers,
) -> Option<KeyAction> {
    let (evdev_code, shifted) = resolve_physical_key(keycode, keysym, modifiers)?;
    match layout {
        HangulLayout::Dubeolsik => lookup_dubeolsik(evdev_code, shifted),
        HangulLayout::Sebeolsik390 => lookup_sebeolsik_390(evdev_code, shifted),
        HangulLayout::SebeolsikFinal => lookup_sebeolsik_final(evdev_code, shifted),
    }
}

/// Resolves `(evdev_keycode, shifted)` from hardware `keycode` when available,
/// falling back to US-QWERTY ASCII `keysym` for synthetic `keycode == 0` events.
const fn resolve_physical_key(
    keycode: u32,
    keysym: u32,
    modifiers: Modifiers,
) -> Option<(u32, bool)> {
    if keycode != 0 {
        return Some((keycode, modifiers.contains(Modifiers::SHIFT)));
    }
    if keysym > u8::MAX as u32 {
        return None;
    }
    let ascii = keysym as u8;
    us_qwerty_ascii_to_evdev(ascii, modifiers)
}

/// Converts a US-QWERTY ASCII keysym + modifiers into `(evdev_keycode, shifted)`.
const fn us_qwerty_ascii_to_evdev(ascii: u8, modifiers: Modifiers) -> Option<(u32, bool)> {
    if ascii.is_ascii_alphabetic() {
        let shifted = if modifiers.contains(Modifiers::SHIFT) {
            true
        } else if modifiers.contains(Modifiers::CAPS_LOCK) {
            false
        } else {
            ascii.is_ascii_uppercase()
        };
        let code = match ascii.to_ascii_lowercase() {
            b'q' => KEY_Q,
            b'w' => KEY_W,
            b'e' => KEY_E,
            b'r' => KEY_R,
            b't' => KEY_T,
            b'y' => KEY_Y,
            b'u' => KEY_U,
            b'i' => KEY_I,
            b'o' => KEY_O,
            b'p' => KEY_P,
            b'a' => KEY_A,
            b's' => KEY_S,
            b'd' => KEY_D,
            b'f' => KEY_F,
            b'g' => KEY_G,
            b'h' => KEY_H,
            b'j' => KEY_J,
            b'k' => KEY_K,
            b'l' => KEY_L,
            b'z' => KEY_Z,
            b'x' => KEY_X,
            b'c' => KEY_C,
            b'v' => KEY_V,
            b'b' => KEY_B,
            b'n' => KEY_N,
            b'm' => KEY_M,
            _ => return None,
        };
        return Some((code, shifted));
    }

    let shift_mod = modifiers.contains(Modifiers::SHIFT);
    let pair = match ascii {
        b'1' => (KEY_1, shift_mod),
        b'!' => (KEY_1, true),
        b'2' => (KEY_2, shift_mod),
        b'@' => (KEY_2, true),
        b'3' => (KEY_3, shift_mod),
        b'#' => (KEY_3, true),
        b'4' => (KEY_4, shift_mod),
        b'$' => (KEY_4, true),
        b'5' => (KEY_5, shift_mod),
        b'%' => (KEY_5, true),
        b'6' => (KEY_6, shift_mod),
        b'^' => (KEY_6, true),
        b'7' => (KEY_7, shift_mod),
        b'&' => (KEY_7, true),
        b'8' => (KEY_8, shift_mod),
        b'*' => (KEY_8, true),
        b'9' => (KEY_9, shift_mod),
        b'(' => (KEY_9, true),
        b'0' => (KEY_0, shift_mod),
        b')' => (KEY_0, true),
        b'-' => (KEY_MINUS, shift_mod),
        b'_' => (KEY_MINUS, true),
        b'=' => (KEY_EQUAL, shift_mod),
        b'+' => (KEY_EQUAL, true),
        b'`' => (KEY_GRAVE, shift_mod),
        b'~' => (KEY_GRAVE, true),
        b'[' => (KEY_LEFTBRACE, shift_mod),
        b'{' => (KEY_LEFTBRACE, true),
        b']' => (KEY_RIGHTBRACE, shift_mod),
        b'}' => (KEY_RIGHTBRACE, true),
        b'\\' => (KEY_BACKSLASH, shift_mod),
        b'|' => (KEY_BACKSLASH, true),
        b';' => (KEY_SEMICOLON, shift_mod),
        b':' => (KEY_SEMICOLON, true),
        b'\'' => (KEY_APOSTROPHE, shift_mod),
        b'"' => (KEY_APOSTROPHE, true),
        b',' => (KEY_COMMA, shift_mod),
        b'<' => (KEY_COMMA, true),
        b'.' => (KEY_DOT, shift_mod),
        b'>' => (KEY_DOT, true),
        b'/' => (KEY_SLASH, shift_mod),
        b'?' => (KEY_SLASH, true),
        _ => return None,
    };
    Some(pair)
}

/// Standard Korean 2-bulsik (두벌식 표준) layout.
const fn lookup_dubeolsik(code: u32, shifted: bool) -> Option<KeyAction> {
    let action = match (code, shifted) {
        (KEY_Q, false) => cho_or_jong(Choseong::Bieup, Jongseong::Bieup),
        (KEY_Q, true) => cho_only_2(Choseong::SsangBieup),
        (KEY_W, false) => cho_or_jong(Choseong::Jieut, Jongseong::Jieut),
        (KEY_W, true) => cho_only_2(Choseong::SsangJieut),
        (KEY_E, false) => cho_or_jong(Choseong::Digeut, Jongseong::Digeut),
        (KEY_E, true) => cho_only_2(Choseong::SsangDigeut),
        (KEY_R, false) => cho_or_jong(Choseong::Giyeok, Jongseong::Giyeok),
        (KEY_R, true) => cho_or_jong(Choseong::SsangGiyeok, Jongseong::SsangGiyeok),
        (KEY_T, false) => cho_or_jong(Choseong::Siot, Jongseong::Siot),
        (KEY_T, true) => cho_or_jong(Choseong::SsangSiot, Jongseong::SsangSiot),
        (KEY_Y, _) => jung(Jungseong::Yo),
        (KEY_U, _) => jung(Jungseong::Yeo),
        (KEY_I, _) => jung(Jungseong::Ya),
        (KEY_O, false) => jung(Jungseong::Ae),
        (KEY_O, true) => jung(Jungseong::Yae),
        (KEY_P, false) => jung(Jungseong::E),
        (KEY_P, true) => jung(Jungseong::Ye),

        (KEY_A, _) => cho_or_jong(Choseong::Mieum, Jongseong::Mieum),
        (KEY_S, _) => cho_or_jong(Choseong::Nieun, Jongseong::Nieun),
        (KEY_D, _) => cho_or_jong(Choseong::Ieung, Jongseong::Ieung),
        (KEY_F, _) => cho_or_jong(Choseong::Rieul, Jongseong::Rieul),
        (KEY_G, _) => cho_or_jong(Choseong::Hieuh, Jongseong::Hieuh),
        (KEY_H, _) => jung(Jungseong::O),
        (KEY_J, _) => jung(Jungseong::Eo),
        (KEY_K, _) => jung(Jungseong::A),
        (KEY_L, _) => jung(Jungseong::I),

        (KEY_Z, _) => cho_or_jong(Choseong::Kieuk, Jongseong::Kieuk),
        (KEY_X, _) => cho_or_jong(Choseong::Tieut, Jongseong::Tieut),
        (KEY_C, _) => cho_or_jong(Choseong::Chieut, Jongseong::Chieut),
        (KEY_V, _) => cho_or_jong(Choseong::Pieup, Jongseong::Pieup),
        (KEY_B, _) => jung(Jungseong::Yu),
        (KEY_N, _) => jung(Jungseong::U),
        (KEY_M, _) => jung(Jungseong::Eu),
        _ => return None,
    };
    Some(action)
}

/// Kong Byeong-woo 3-bulsik 390 (세벌식 390) layout.
const fn lookup_sebeolsik_390(code: u32, shifted: bool) -> Option<KeyAction> {
    let action = match (code, shifted) {
        // Jongseong (21 keys)
        (KEY_1, false) => jong(Jongseong::Hieuh),
        (KEY_1, true) => jong(Jongseong::Jieut),
        (KEY_2, false) => jong(Jongseong::SsangSiot),
        (KEY_3, false) => jong(Jongseong::Bieup),
        (KEY_Q, false) => jong(Jongseong::Siot),
        (KEY_Q, true) => jong(Jongseong::Pieup),
        (KEY_W, false) => jong(Jongseong::Rieul),
        (KEY_W, true) => jong(Jongseong::Tieut),
        (KEY_E, true) => jong(Jongseong::Kieuk),
        (KEY_A, false) => jong(Jongseong::Ieung),
        (KEY_A, true) => jong(Jongseong::Digeut),
        (KEY_S, false) => jong(Jongseong::Nieun),
        (KEY_S, true) => jong(Jongseong::NieunHieuh),
        (KEY_D, true) => jong(Jongseong::RieulGiyeok),
        (KEY_F, true) => jong(Jongseong::SsangGiyeok),
        (KEY_Z, false) => jong(Jongseong::Mieum),
        (KEY_Z, true) => jong(Jongseong::Chieut),
        (KEY_X, false) => jong(Jongseong::Giyeok),
        (KEY_X, true) => jong(Jongseong::BieupSiot),
        (KEY_C, true) => jong(Jongseong::RieulMieum),
        (KEY_V, true) => jong(Jongseong::RieulHieuh),

        // Jungseong (17 keys)
        (KEY_4, false) => jung_non_compose(Jungseong::Yo),
        (KEY_5, false) => jung_non_compose(Jungseong::Yu),
        (KEY_6, false) => jung(Jungseong::Ya),
        (KEY_7, false) => jung(Jungseong::Ye),
        (KEY_8, false) => jung(Jungseong::Yi),
        (KEY_9, false) => jung(Jungseong::U),
        (KEY_SLASH, false) => jung(Jungseong::O),
        (KEY_E, false) => jung(Jungseong::Yeo),
        (KEY_R, false) => jung_non_compose(Jungseong::Ae),
        (KEY_R, true) => jung(Jungseong::Yae),
        (KEY_T, false) => jung(Jungseong::Eo),
        (KEY_D, false) => jung(Jungseong::I),
        (KEY_F, false) => jung(Jungseong::A),
        (KEY_G, false) => jung(Jungseong::Eu),
        (KEY_C, false) => jung(Jungseong::E),
        (KEY_V, false) => jung(Jungseong::O),
        (KEY_B, false) => jung(Jungseong::U),

        // Choseong (14 keys)
        (KEY_0, false) => cho(Choseong::Kieuk),
        (KEY_Y, false) => cho(Choseong::Rieul),
        (KEY_U, false) => cho(Choseong::Digeut),
        (KEY_I, false) => cho(Choseong::Mieum),
        (KEY_O, false) => cho(Choseong::Chieut),
        (KEY_P, false) => cho(Choseong::Pieup),
        (KEY_H, false) => cho(Choseong::Nieun),
        (KEY_J, false) => cho(Choseong::Ieung),
        (KEY_K, false) => cho(Choseong::Giyeok),
        (KEY_L, false) => cho(Choseong::Jieut),
        (KEY_SEMICOLON, false) => cho(Choseong::Bieup),
        (KEY_APOSTROPHE, false) => cho(Choseong::Tieut),
        (KEY_N, false) => cho(Choseong::Siot),
        (KEY_M, false) => cho(Choseong::Hieuh),

        // Literal symbol & shifted-numpad layer (40 keys)
        (KEY_GRAVE, false) => lit('`'),
        (KEY_GRAVE, true) => lit('~'),
        (KEY_2, true) => lit('@'),
        (KEY_3, true) => lit('#'),
        (KEY_4, true) => lit('$'),
        (KEY_5, true) => lit('%'),
        (KEY_6, true) => lit('^'),
        (KEY_7, true) => lit('&'),
        (KEY_8, true) => lit('*'),
        (KEY_9, true) => lit('('),
        (KEY_0, true) => lit(')'),
        (KEY_MINUS, false) => lit('-'),
        (KEY_MINUS, true) => lit('_'),
        (KEY_EQUAL, false) => lit('='),
        (KEY_EQUAL, true) => lit('+'),
        (KEY_BACKSLASH, false) => lit('\\'),
        (KEY_BACKSLASH, true) => lit('|'),
        (KEY_T, true) => lit(';'),
        (KEY_Y, true) => lit('<'),
        (KEY_U, true) => lit('7'),
        (KEY_I, true) => lit('8'),
        (KEY_O, true) => lit('9'),
        (KEY_P, true) => lit('>'),
        (KEY_LEFTBRACE, false) => lit('['),
        (KEY_LEFTBRACE, true) => lit('{'),
        (KEY_RIGHTBRACE, false) => lit(']'),
        (KEY_RIGHTBRACE, true) => lit('}'),
        (KEY_G, true) => lit('/'),
        (KEY_H, true) => lit('\''),
        (KEY_J, true) => lit('4'),
        (KEY_K, true) => lit('5'),
        (KEY_L, true) => lit('6'),
        (KEY_SEMICOLON, true) => lit(':'),
        (KEY_APOSTROPHE, true) => lit('"'),
        (KEY_B, true) => lit('!'),
        (KEY_N, true) => lit('0'),
        (KEY_M, true) => lit('1'),
        (KEY_COMMA, true) => lit('2'),
        (KEY_DOT, true) => lit('3'),
        (KEY_SLASH, true) => lit('?'),

        _ => return None,
    };
    Some(action)
}

/// Kong Byeong-woo 3-bulsik Final (세벌식 최종 / 3-91) layout.
const fn lookup_sebeolsik_final(code: u32, shifted: bool) -> Option<KeyAction> {
    let action = match (code, shifted) {
        // Jongseong (27 keys)
        (KEY_1, false) => jong(Jongseong::Hieuh),
        (KEY_1, true) => jong(Jongseong::SsangGiyeok),
        (KEY_2, false) => jong(Jongseong::SsangSiot),
        (KEY_2, true) => jong(Jongseong::RieulGiyeok),
        (KEY_3, false) => jong(Jongseong::Bieup),
        (KEY_3, true) => jong(Jongseong::Jieut),
        (KEY_4, true) => jong(Jongseong::RieulPieup),
        (KEY_5, true) => jong(Jongseong::RieulTieut),
        (KEY_Q, false) => jong(Jongseong::Siot),
        (KEY_Q, true) => jong(Jongseong::Pieup),
        (KEY_W, false) => jong(Jongseong::Rieul),
        (KEY_W, true) => jong(Jongseong::Tieut),
        (KEY_E, true) => jong(Jongseong::NieunJieut),
        (KEY_R, true) => jong(Jongseong::RieulHieuh),
        (KEY_T, true) => jong(Jongseong::RieulSiot),
        (KEY_A, false) => jong(Jongseong::Ieung),
        (KEY_A, true) => jong(Jongseong::Digeut),
        (KEY_S, false) => jong(Jongseong::Nieun),
        (KEY_S, true) => jong(Jongseong::NieunHieuh),
        (KEY_D, true) => jong(Jongseong::RieulBieup),
        (KEY_F, true) => jong(Jongseong::RieulMieum),
        (KEY_Z, false) => jong(Jongseong::Mieum),
        (KEY_Z, true) => jong(Jongseong::Chieut),
        (KEY_X, false) => jong(Jongseong::Giyeok),
        (KEY_X, true) => jong(Jongseong::BieupSiot),
        (KEY_C, true) => jong(Jongseong::Kieuk),
        (KEY_V, true) => jong(Jongseong::GiyeokSiot),

        // Jungseong (17 keys)
        (KEY_4, false) => jung_non_compose(Jungseong::Yo),
        (KEY_5, false) => jung_non_compose(Jungseong::Yu),
        (KEY_6, false) => jung(Jungseong::Ya),
        (KEY_7, false) => jung(Jungseong::Ye),
        (KEY_8, false) => jung(Jungseong::Yi),
        (KEY_9, false) => jung(Jungseong::U),
        (KEY_SLASH, false) => jung(Jungseong::O),
        (KEY_E, false) => jung(Jungseong::Yeo),
        (KEY_R, false) => jung_non_compose(Jungseong::Ae),
        (KEY_T, false) => jung(Jungseong::Eo),
        (KEY_D, false) => jung(Jungseong::I),
        (KEY_F, false) => jung(Jungseong::A),
        (KEY_G, false) => jung(Jungseong::Eu),
        (KEY_G, true) => jung(Jungseong::Yae),
        (KEY_C, false) => jung(Jungseong::E),
        (KEY_V, false) => jung(Jungseong::O),
        (KEY_B, false) => jung(Jungseong::U),

        // Choseong (14 keys)
        (KEY_0, false) => cho(Choseong::Kieuk),
        (KEY_Y, false) => cho(Choseong::Rieul),
        (KEY_U, false) => cho(Choseong::Digeut),
        (KEY_I, false) => cho(Choseong::Mieum),
        (KEY_O, false) => cho(Choseong::Chieut),
        (KEY_P, false) => cho(Choseong::Pieup),
        (KEY_H, false) => cho(Choseong::Nieun),
        (KEY_J, false) => cho(Choseong::Ieung),
        (KEY_K, false) => cho(Choseong::Giyeok),
        (KEY_L, false) => cho(Choseong::Jieut),
        (KEY_SEMICOLON, false) => cho(Choseong::Bieup),
        (KEY_APOSTROPHE, false) => cho(Choseong::Tieut),
        (KEY_N, false) => cho(Choseong::Siot),
        (KEY_M, false) => cho(Choseong::Hieuh),

        // Literal symbol & shifted-number layer (34 keys)
        (KEY_GRAVE, false) => lit('*'),
        (KEY_GRAVE, true) => lit('※'),
        (KEY_6, true) => lit('='),
        (KEY_7, true) => lit('“'),
        (KEY_8, true) => lit('”'),
        (KEY_9, true) => lit('\''),
        (KEY_0, true) => lit('~'),
        (KEY_MINUS, false) => lit(')'),
        (KEY_MINUS, true) => lit(';'),
        (KEY_EQUAL, false) => lit('>'),
        (KEY_EQUAL, true) => lit('+'),
        (KEY_BACKSLASH, false) => lit(':'),
        (KEY_BACKSLASH, true) => lit('\\'),
        (KEY_LEFTBRACE, false) => lit('('),
        (KEY_LEFTBRACE, true) => lit('%'),
        (KEY_RIGHTBRACE, false) => lit('<'),
        (KEY_RIGHTBRACE, true) => lit('/'),
        (KEY_APOSTROPHE, true) => lit('·'),
        (KEY_B, true) => lit('?'),
        (KEY_N, true) => lit('-'),
        (KEY_M, true) => lit('"'),
        (KEY_COMMA, true) => lit(','),
        (KEY_DOT, true) => lit('.'),
        (KEY_SLASH, true) => lit('!'),
        (KEY_Y, true) => lit('5'),
        (KEY_U, true) => lit('6'),
        (KEY_I, true) => lit('7'),
        (KEY_O, true) => lit('8'),
        (KEY_P, true) => lit('9'),
        (KEY_H, true) => lit('0'),
        (KEY_J, true) => lit('1'),
        (KEY_K, true) => lit('2'),
        (KEY_L, true) => lit('3'),
        (KEY_SEMICOLON, true) => lit('4'),

        _ => return None,
    };
    Some(action)
}
