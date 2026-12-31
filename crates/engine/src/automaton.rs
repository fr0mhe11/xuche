//! Unified pure Hangul syllable state machine supporting 2-bulsik and 3-bulsik layouts.

use config::HangulLayout;

use crate::jamo::{compose_syllable, Choseong, JongSplit, Jongseong, Jungseong};
use crate::layout::KeyAction;

/// Layout-specific composition rules governing the Hangul automaton.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompositionRules {
    /// 2-bulsik 도깨비불: move trailing jongseong to the next syllable's choseong when a vowel arrives.
    pub treat_jong_as_cho: bool,
    /// Doubled choseong composition (`ㄱ + ㄱ -> ㄲ`, etc.) and `ㄲ -> ㄱ` BackSpace
    /// decomposition. Always `true` on 3-bulsik; defaults to `false` on 2-bulsik
    /// (standard `ㄱ + ㄱ -> ㄱㄱ`) and can be opted in via `Config::compose_choseong_ssang`.
    pub compose_cho_ssang: bool,
    /// 3-bulsik out-of-order syllable composition (모아치기: `ㅏ + ㄱ -> 가`, `ㄱ + $ㄱ + ㅏ -> 각`).
    pub flexible_order: bool,
}

impl CompositionRules {
    pub const fn for_layout(
        layout: HangulLayout,
        flexible_compose_order: bool,
        compose_choseong_ssang: bool,
    ) -> Self {
        match layout {
            HangulLayout::Dubeolsik => Self {
                treat_jong_as_cho: true,
                compose_cho_ssang: compose_choseong_ssang,
                flexible_order: false,
            },
            HangulLayout::Sebeolsik390 | HangulLayout::SebeolsikFinal => Self {
                treat_jong_as_cho: false,
                compose_cho_ssang: true,
                flexible_order: flexible_compose_order,
            },
        }
    }
}

/// Active in-progress Hangul syllable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Composition {
    cho: Option<Choseong>,
    jung: Option<Jungseong>,
    jung_composable: bool,
    jong: Option<Jongseong>,
}

impl Composition {
    pub const fn empty() -> Self {
        Self {
            cho: None,
            jung: None,
            jung_composable: false,
            jong: None,
        }
    }

    pub const fn is_empty(self) -> bool {
        self.cho.is_none() && self.jung.is_none() && self.jong.is_none()
    }

    pub fn preedit(self) -> String {
        match (self.cho, self.jung, self.jong) {
            (None, None, None) => String::new(),
            (Some(c), None, None) => c.compat_jamo().to_string(),
            (None, Some(v), None) => v.compat_jamo().to_string(),
            (None, None, Some(j)) => j.compat_jamo().to_string(),
            (Some(c), Some(v), jong) => compose_syllable(c, v, jong).to_string(),
            // Reachable only in 3-bulsik `flexible_order` (모아치기) intermediate states.
            // Compatibility jamo avoid tofu boxes on fonts lacking U+115F/U+1160 fillers.
            (Some(c), None, Some(j)) => {
                let mut s = String::with_capacity(6);
                s.push(c.compat_jamo());
                s.push(j.compat_jamo());
                s
            }
            (None, Some(v), Some(j)) => {
                let mut s = String::with_capacity(6);
                s.push(v.compat_jamo());
                s.push(j.compat_jamo());
                s
            }
        }
    }

    /// Commits and clears any active composition, returning the committed text.
    pub fn flush(&mut self) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        let out = self.preedit();
        *self = Self::empty();
        Some(out)
    }

    /// Feeds one layout action and returns any newly committed text.
    pub fn feed(&mut self, action: KeyAction, rules: CompositionRules) -> Option<String> {
        match action {
            KeyAction::ChoOrJong { cho, jong } => self.feed_cho_or_jong(cho, jong, rules),
            KeyAction::Choseong(cho) => self.feed_cho(cho, rules),
            KeyAction::Jungseong { jung, composable } => self.feed_jung(jung, composable, rules),
            KeyAction::Jongseong(jong) => self.feed_jong(jong, rules),
            KeyAction::Literal(ch) => {
                let mut out = self.flush().unwrap_or_default();
                out.push(ch);
                Some(out)
            }
        }
    }

    /// Handles 2-bulsik dual-role consonants (`ChoOrJong`).
    fn feed_cho_or_jong(
        &mut self,
        cho_in: Choseong,
        jong_in: Option<Jongseong>,
        rules: CompositionRules,
    ) -> Option<String> {
        match (self.cho, self.jung, self.jong) {
            (Some(_), Some(_), None) => {
                if let Some(j) = jong_in {
                    self.jong = Some(j);
                    None
                } else {
                    // Consonants like ㄸ/ㅃ/ㅉ cannot be jongseong; commit and start next syllable.
                    let committed = self.flush();
                    self.cho = Some(cho_in);
                    committed
                }
            }
            (Some(_), Some(_), Some(prev_j)) => {
                if let Some(combined) = jong_in.and_then(|j2| prev_j.try_combine(j2)) {
                    self.jong = Some(combined);
                    None
                } else {
                    let committed = self.flush();
                    self.cho = Some(cho_in);
                    committed
                }
            }
            // Standalone 2-bulsik doubled (`ㄱ+ㄱ -> ㄲ`) and compound (`ㅂ+ㅅ -> ㅄ`, `ㄱ+ㅅ -> ㄳ`, ...)
            // consonants when `compose_cho_ssang` is enabled.
            (Some(prev_cho), None, None) if rules.compose_cho_ssang => {
                if let Some(ssang) = prev_cho.try_combine_ssang(cho_in) {
                    self.cho = Some(ssang);
                    None
                } else if let Some(combined_jong) = prev_cho
                    .to_jongseong()
                    .zip(jong_in)
                    .and_then(|(j1, j2)| j1.try_combine(j2))
                {
                    self.cho = None;
                    self.jong = Some(combined_jong);
                    None
                } else {
                    let committed = self.flush();
                    self.cho = Some(cho_in);
                    committed
                }
            }
            _ => self.feed_cho(cho_in, rules),
        }
    }

    /// Handles a choseong input.
    fn feed_cho(&mut self, cho_in: Choseong, rules: CompositionRules) -> Option<String> {
        if let Some(prev_cho) = self.cho {
            if rules.compose_cho_ssang && self.jung.is_none() && self.jong.is_none() {
                if let Some(ssang) = prev_cho.try_combine_ssang(cho_in) {
                    self.cho = Some(ssang);
                    return None;
                }
            }
            let committed = self.flush();
            self.cho = Some(cho_in);
            return committed;
        }

        if self.is_empty() || rules.flexible_order {
            self.cho = Some(cho_in);
            None
        } else {
            let committed = self.flush();
            self.cho = Some(cho_in);
            committed
        }
    }

    /// Handles a jungseong (vowel) input.
    fn feed_jung(
        &mut self,
        jung_in: Jungseong,
        composable_in: bool,
        rules: CompositionRules,
    ) -> Option<String> {
        // 2-bulsik 도깨비불: split trailing jongseong (or standalone compound jamo `ㅄ+ㅏ -> ㅂ사`)
        // into the next syllable's choseong.
        if rules.treat_jong_as_cho {
            if let Some(j) = self.jong {
                if let (Some(c), Some(v)) = (self.cho, self.jung) {
                    let (committed, next_cho) = match j.split_for_vowel() {
                        JongSplit::Single(next_cho) => (compose_syllable(c, v, None), next_cho),
                        JongSplit::Compound(rem_jong, next_cho) => {
                            (compose_syllable(c, v, Some(rem_jong)), next_cho)
                        }
                    };
                    *self = Self {
                        cho: Some(next_cho),
                        jung: Some(jung_in),
                        jung_composable: composable_in,
                        jong: None,
                    };
                    return Some(committed.to_string());
                } else if self.cho.is_none() && self.jung.is_none() {
                    let (committed, next_cho) = match j.split_for_vowel() {
                        JongSplit::Single(next_cho) => (None, next_cho),
                        JongSplit::Compound(rem_jong, next_cho) => {
                            (Some(rem_jong.compat_jamo().to_string()), next_cho)
                        }
                    };
                    *self = Self {
                        cho: Some(next_cho),
                        jung: Some(jung_in),
                        jung_composable: composable_in,
                        jong: None,
                    };
                    return committed;
                }
            }
        }

        if let Some(prev_jung) = self.jung {
            // In 3-bulsik, once a jongseong is already attached to a full syllable,
            // a new vowel starts a fresh syllable instead of mutating the completed one.
            let can_try_compound = self.jong.is_none() || rules.flexible_order;
            if can_try_compound {
                let combined = if rules.flexible_order {
                    if self.jung_composable || composable_in {
                        prev_jung
                            .try_combine(jung_in)
                            .or_else(|| jung_in.try_combine(prev_jung))
                    } else {
                        None
                    }
                } else if self.jung_composable {
                    prev_jung.try_combine(jung_in)
                } else {
                    None
                };

                if let Some(merged) = combined {
                    self.jung = Some(merged);
                    self.jung_composable = false;
                    return None;
                }
            }

            let committed = self.flush();
            self.jung = Some(jung_in);
            self.jung_composable = composable_in;
            return committed;
        }

        if self.jong.is_some() && !rules.flexible_order {
            let committed = self.flush();
            self.jung = Some(jung_in);
            self.jung_composable = composable_in;
            return committed;
        }

        self.jung = Some(jung_in);
        self.jung_composable = composable_in;
        None
    }

    /// Handles a dedicated 3-bulsik jongseong input.
    fn feed_jong(&mut self, jong_in: Jongseong, rules: CompositionRules) -> Option<String> {
        if let Some(prev_jong) = self.jong {
            if let Some(combined) = prev_jong.try_combine(jong_in) {
                self.jong = Some(combined);
                return None;
            }
            let committed = self.flush();
            self.jong = Some(jong_in);
            return committed;
        }

        if !self.is_empty() && !(self.cho.is_some() && self.jung.is_some()) && !rules.flexible_order
        {
            let committed = self.flush();
            self.jong = Some(jong_in);
            return committed;
        }

        self.jong = Some(jong_in);
        None
    }

    /// Decomposes the active syllable by one jamo. Returns `false` if empty.
    pub fn backspace(&mut self, rules: CompositionRules) -> bool {
        if let Some(j) = self.jong {
            let remaining = j.decompose_backspace();
            if self.cho.is_none() && self.jung.is_none() && rules.treat_jong_as_cho {
                // Restoring a standalone 2-bulsik compound consonant (`ㅄ -> ㅂ`) puts `ㅂ`
                // back in `cho` so subsequent vowels (`바`) or consonants (`ㅄ`/`ㅃ`) compose.
                self.jong = None;
                self.cho = remaining.and_then(|rem| match rem.split_for_vowel() {
                    JongSplit::Single(cho) => Some(cho),
                    JongSplit::Compound(_, _) => None,
                });
            } else {
                self.jong = remaining;
            }
            true
        } else if let Some(v) = self.jung {
            if let Some(prev_v) = v.decompose_backspace() {
                self.jung = Some(prev_v);
                self.jung_composable = true;
            } else {
                self.jung = None;
                self.jung_composable = false;
            }
            true
        } else if let Some(c) = self.cho {
            self.cho = if rules.compose_cho_ssang {
                c.decompose_ssang()
            } else {
                None
            };
            true
        } else {
            false
        }
    }
}
