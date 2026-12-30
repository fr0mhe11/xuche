//! Standard Korean 2-bulsik (두벌식) XKB keysym to jamo mapping.

use protocol::Modifiers;

use crate::jamo::{Choseong, Jongseong, Jungseong};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JamoInput {
    Consonant {
        cho: Choseong,
        /// `None` for `ㄸ`, `ㅃ`, `ㅉ` which cannot appear in jongseong position.
        jong: Option<Jongseong>,
    },
    Vowel(Jungseong),
}

const fn consonant(cho: Choseong, jong: Jongseong) -> JamoInput {
    JamoInput::Consonant {
        cho,
        jong: Some(jong),
    }
}

const fn cho_only(cho: Choseong) -> JamoInput {
    JamoInput::Consonant { cho, jong: None }
}

/// Maps an XKB keysym + modifiers to a 2-bulsik Hangul jamo, if applicable.
///
/// Only ASCII letter keysyms (`A..=Z`, `a..=z`) map to Hangul jamo.
/// Shift selects doubled consonants (`ㅃ/ㅉ/ㄸ/ㄲ/ㅆ`) and shifted vowels (`ㅒ/ㅖ`).
/// When CapsLock is active without Shift, XKB sends uppercase Latin keysyms,
/// which are normalized back to unshifted jamo so CapsLock does not break typing.
pub fn lookup(keysym: u32, modifiers: Modifiers) -> Option<JamoInput> {
    let ascii = u8::try_from(keysym).ok()?;
    if !ascii.is_ascii_alphabetic() {
        return None;
    }

    let shifted = if modifiers.contains(Modifiers::SHIFT) {
        true
    } else if modifiers.contains(Modifiers::CAPS_LOCK) {
        false
    } else {
        ascii.is_ascii_uppercase()
    };

    let lower = ascii.to_ascii_lowercase();
    let jamo = match (lower, shifted) {
        (b'q', false) => consonant(Choseong::Bieup, Jongseong::Bieup),
        (b'q', true) => cho_only(Choseong::SsangBieup),
        (b'w', false) => consonant(Choseong::Jieut, Jongseong::Jieut),
        (b'w', true) => cho_only(Choseong::SsangJieut),
        (b'e', false) => consonant(Choseong::Digeut, Jongseong::Digeut),
        (b'e', true) => cho_only(Choseong::SsangDigeut),
        (b'r', false) => consonant(Choseong::Giyeok, Jongseong::Giyeok),
        (b'r', true) => consonant(Choseong::SsangGiyeok, Jongseong::SsangGiyeok),
        (b't', false) => consonant(Choseong::Siot, Jongseong::Siot),
        (b't', true) => consonant(Choseong::SsangSiot, Jongseong::SsangSiot),

        (b'y', _) => JamoInput::Vowel(Jungseong::Yo),
        (b'u', _) => JamoInput::Vowel(Jungseong::Yeo),
        (b'i', _) => JamoInput::Vowel(Jungseong::Ya),
        (b'o', false) => JamoInput::Vowel(Jungseong::Ae),
        (b'o', true) => JamoInput::Vowel(Jungseong::Yae),
        (b'p', false) => JamoInput::Vowel(Jungseong::E),
        (b'p', true) => JamoInput::Vowel(Jungseong::Ye),

        (b'a', _) => consonant(Choseong::Mieum, Jongseong::Mieum),
        (b's', _) => consonant(Choseong::Nieun, Jongseong::Nieun),
        (b'd', _) => consonant(Choseong::Ieung, Jongseong::Ieung),
        (b'f', _) => consonant(Choseong::Rieul, Jongseong::Rieul),
        (b'g', _) => consonant(Choseong::Hieuh, Jongseong::Hieuh),

        (b'h', _) => JamoInput::Vowel(Jungseong::O),
        (b'j', _) => JamoInput::Vowel(Jungseong::Eo),
        (b'k', _) => JamoInput::Vowel(Jungseong::A),
        (b'l', _) => JamoInput::Vowel(Jungseong::I),

        (b'z', _) => consonant(Choseong::Kieuk, Jongseong::Kieuk),
        (b'x', _) => consonant(Choseong::Tieut, Jongseong::Tieut),
        (b'c', _) => consonant(Choseong::Chieut, Jongseong::Chieut),
        (b'v', _) => consonant(Choseong::Pieup, Jongseong::Pieup),

        (b'b', _) => JamoInput::Vowel(Jungseong::Yu),
        (b'n', _) => JamoInput::Vowel(Jungseong::U),
        (b'm', _) => JamoInput::Vowel(Jungseong::Eu),
        _ => return None,
    };

    Some(jamo)
}
