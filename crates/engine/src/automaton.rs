//! Pure 2-bulsik Hangul syllable state machine.

use crate::dubeolsik::JamoInput;
use crate::jamo::{compose_syllable, Choseong, JongSplit, Jongseong, Jungseong};

/// Active in-progress Hangul syllable.
///
/// Using an explicit enum makes invalid 2-bulsik states (such as a lone
/// jongseong without choseong+jungseong) unrepresentable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Composition {
    #[default]
    Empty,
    Cho(Choseong),
    Jung(Jungseong),
    ChoJung(Choseong, Jungseong),
    ChoJungJong(Choseong, Jungseong, Jongseong),
}

impl Composition {
    pub const fn is_empty(self) -> bool {
        matches!(self, Self::Empty)
    }

    pub fn current_char(self) -> Option<char> {
        match self {
            Self::Empty => None,
            Self::Cho(c) => Some(c.compat_jamo()),
            Self::Jung(v) => Some(v.compat_jamo()),
            Self::ChoJung(c, v) => Some(compose_syllable(c, v, None)),
            Self::ChoJungJong(c, v, j) => Some(compose_syllable(c, v, Some(j))),
        }
    }

    pub fn preedit(self) -> String {
        self.current_char().map_or_else(String::new, |c| c.to_string())
    }

    /// Commits and clears any active composition, returning the committed text.
    pub fn flush(&mut self) -> Option<String> {
        let out = self.current_char().map(|c| c.to_string());
        *self = Self::Empty;
        out
    }

    /// Feeds one 2-bulsik jamo and returns any newly committed syllable/jamo.
    pub fn feed(&mut self, input: JamoInput) -> Option<String> {
        match input {
            JamoInput::Consonant { cho, jong } => self.feed_consonant(cho, jong),
            JamoInput::Vowel(jung) => self.feed_vowel(jung),
        }
    }

    fn feed_consonant(&mut self, cho_in: Choseong, jong_in: Option<Jongseong>) -> Option<String> {
        match *self {
            Self::Empty => {
                *self = Self::Cho(cho_in);
                None
            }
            Self::Cho(c) => {
                *self = Self::Cho(cho_in);
                Some(c.compat_jamo().to_string())
            }
            Self::Jung(v) => {
                *self = Self::Cho(cho_in);
                Some(v.compat_jamo().to_string())
            }
            Self::ChoJung(c, v) => {
                if let Some(j) = jong_in {
                    *self = Self::ChoJungJong(c, v, j);
                    None
                } else {
                    // Consonants like ㄸ/ㅃ/ㅉ cannot be jongseong; commit and start next syllable.
                    *self = Self::Cho(cho_in);
                    Some(compose_syllable(c, v, None).to_string())
                }
            }
            Self::ChoJungJong(c, v, j) => {
                if let Some(combined) = jong_in.and_then(|j2| j.try_combine(j2)) {
                    *self = Self::ChoJungJong(c, v, combined);
                    None
                } else {
                    *self = Self::Cho(cho_in);
                    Some(compose_syllable(c, v, Some(j)).to_string())
                }
            }
        }
    }

    fn feed_vowel(&mut self, jung_in: Jungseong) -> Option<String> {
        match *self {
            Self::Empty => {
                *self = Self::Jung(jung_in);
                None
            }
            Self::Cho(c) => {
                *self = Self::ChoJung(c, jung_in);
                None
            }
            Self::Jung(v) => {
                if let Some(combined) = v.try_combine(jung_in) {
                    *self = Self::Jung(combined);
                    None
                } else {
                    *self = Self::Jung(jung_in);
                    Some(v.compat_jamo().to_string())
                }
            }
            Self::ChoJung(c, v) => {
                if let Some(combined) = v.try_combine(jung_in) {
                    *self = Self::ChoJung(c, combined);
                    None
                } else {
                    *self = Self::Jung(jung_in);
                    Some(compose_syllable(c, v, None).to_string())
                }
            }
            Self::ChoJungJong(c, v, j) => {
                // 도깨비불 현상: move trailing consonant to the new syllable's choseong.
                match j.split_for_vowel() {
                    JongSplit::Single(next_cho) => {
                        *self = Self::ChoJung(next_cho, jung_in);
                        Some(compose_syllable(c, v, None).to_string())
                    }
                    JongSplit::Compound(rem_jong, next_cho) => {
                        *self = Self::ChoJung(next_cho, jung_in);
                        Some(compose_syllable(c, v, Some(rem_jong)).to_string())
                    }
                }
            }
        }
    }

    /// Decomposes the active syllable by one jamo. Returns `false` if empty.
    pub fn backspace(&mut self) -> bool {
        match *self {
            Self::Empty => false,
            Self::Cho(_) => {
                *self = Self::Empty;
                true
            }
            Self::Jung(v) => {
                *self = v.decompose_backspace().map_or(Self::Empty, Self::Jung);
                true
            }
            Self::ChoJung(c, v) => {
                *self = v
                    .decompose_backspace()
                    .map_or(Self::Cho(c), |prev_v| Self::ChoJung(c, prev_v));
                true
            }
            Self::ChoJungJong(c, v, j) => {
                *self = j
                    .decompose_backspace()
                    .map_or(Self::ChoJung(c, v), |prev_j| {
                        Self::ChoJungJong(c, v, prev_j)
                    });
                true
            }
        }
    }
}
