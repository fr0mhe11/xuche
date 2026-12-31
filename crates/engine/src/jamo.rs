//! Hangul jamo enums and Unicode syllable composition/decomposition rules.

const HANGUL_SYLLABLE_BASE: u32 = 0xAC00;
const JUNG_COUNT: u32 = 21;
const JONG_COUNT: u32 = 28; // 0 = none, 1..=27 = Jongseong + 1

/// Unicode Hangul Choseong (leading consonants, 19 entries in U+1100 order).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum Choseong {
    Giyeok = 0,
    SsangGiyeok = 1,
    Nieun = 2,
    Digeut = 3,
    SsangDigeut = 4,
    Rieul = 5,
    Mieum = 6,
    Bieup = 7,
    SsangBieup = 8,
    Siot = 9,
    SsangSiot = 10,
    Ieung = 11,
    Jieut = 12,
    SsangJieut = 13,
    Chieut = 14,
    Kieuk = 15,
    Tieut = 16,
    Pieup = 17,
    Hieuh = 18,
}

impl Choseong {
    /// Hangul Compatibility Jamo (U+3131..U+314E) for standalone display/commit.
    pub const fn compat_jamo(self) -> char {
        match self {
            Self::Giyeok => 'ㄱ',
            Self::SsangGiyeok => 'ㄲ',
            Self::Nieun => 'ㄴ',
            Self::Digeut => 'ㄷ',
            Self::SsangDigeut => 'ㄸ',
            Self::Rieul => 'ㄹ',
            Self::Mieum => 'ㅁ',
            Self::Bieup => 'ㅂ',
            Self::SsangBieup => 'ㅃ',
            Self::Siot => 'ㅅ',
            Self::SsangSiot => 'ㅆ',
            Self::Ieung => 'ㅇ',
            Self::Jieut => 'ㅈ',
            Self::SsangJieut => 'ㅉ',
            Self::Chieut => 'ㅊ',
            Self::Kieuk => 'ㅋ',
            Self::Tieut => 'ㅌ',
            Self::Pieup => 'ㅍ',
            Self::Hieuh => 'ㅎ',
        }
    }

    /// 3-bulsik doubled choseong composition (`ㄱ+ㄱ -> ㄲ`, etc.).
    pub const fn try_combine_ssang(self, next: Self) -> Option<Self> {
        match (self, next) {
            (Self::Giyeok, Self::Giyeok) => Some(Self::SsangGiyeok),
            (Self::Digeut, Self::Digeut) => Some(Self::SsangDigeut),
            (Self::Bieup, Self::Bieup) => Some(Self::SsangBieup),
            (Self::Siot, Self::Siot) => Some(Self::SsangSiot),
            (Self::Jieut, Self::Jieut) => Some(Self::SsangJieut),
            _ => None,
        }
    }

    /// Reverses 3-bulsik doubled choseong composition by one jamo on BackSpace.
    pub const fn decompose_ssang(self) -> Option<Self> {
        match self {
            Self::SsangGiyeok => Some(Self::Giyeok),
            Self::SsangDigeut => Some(Self::Digeut),
            Self::SsangBieup => Some(Self::Bieup),
            Self::SsangSiot => Some(Self::Siot),
            Self::SsangJieut => Some(Self::Jieut),
            _ => None,
        }
    }

    /// Maps a single choseong to its corresponding single jongseong (`None` for ㄸ/ㅃ/ㅉ).
    pub const fn to_jongseong(self) -> Option<Jongseong> {
        match self {
            Self::Giyeok => Some(Jongseong::Giyeok),
            Self::SsangGiyeok => Some(Jongseong::SsangGiyeok),
            Self::Nieun => Some(Jongseong::Nieun),
            Self::Digeut => Some(Jongseong::Digeut),
            Self::Rieul => Some(Jongseong::Rieul),
            Self::Mieum => Some(Jongseong::Mieum),
            Self::Bieup => Some(Jongseong::Bieup),
            Self::Siot => Some(Jongseong::Siot),
            Self::SsangSiot => Some(Jongseong::SsangSiot),
            Self::Ieung => Some(Jongseong::Ieung),
            Self::Jieut => Some(Jongseong::Jieut),
            Self::Chieut => Some(Jongseong::Chieut),
            Self::Kieuk => Some(Jongseong::Kieuk),
            Self::Tieut => Some(Jongseong::Tieut),
            Self::Pieup => Some(Jongseong::Pieup),
            Self::Hieuh => Some(Jongseong::Hieuh),
            Self::SsangDigeut | Self::SsangBieup | Self::SsangJieut => None,
        }
    }
}

/// Unicode Hangul Jungseong (vowels, 21 entries in U+1161 order).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum Jungseong {
    A = 0,
    Ae = 1,
    Ya = 2,
    Yae = 3,
    Eo = 4,
    E = 5,
    Yeo = 6,
    Ye = 7,
    O = 8,
    Wa = 9,
    Wae = 10,
    Oe = 11,
    Yo = 12,
    U = 13,
    Weo = 14,
    We = 15,
    Wi = 16,
    Yu = 17,
    Eu = 18,
    Yi = 19,
    I = 20,
}

impl Jungseong {
    /// Hangul Compatibility Jamo (U+314F..U+3163) for standalone display/commit.
    pub const fn compat_jamo(self) -> char {
        match self {
            Self::A => 'ㅏ',
            Self::Ae => 'ㅐ',
            Self::Ya => 'ㅑ',
            Self::Yae => 'ㅒ',
            Self::Eo => 'ㅓ',
            Self::E => 'ㅔ',
            Self::Yeo => 'ㅕ',
            Self::Ye => 'ㅖ',
            Self::O => 'ㅗ',
            Self::Wa => 'ㅘ',
            Self::Wae => 'ㅙ',
            Self::Oe => 'ㅚ',
            Self::Yo => 'ㅛ',
            Self::U => 'ㅜ',
            Self::Weo => 'ㅝ',
            Self::We => 'ㅞ',
            Self::Wi => 'ㅟ',
            Self::Yu => 'ㅠ',
            Self::Eu => 'ㅡ',
            Self::Yi => 'ㅢ',
            Self::I => 'ㅣ',
        }
    }

    /// Standard 2-bulsik compound vowel combinations.
    pub const fn try_combine(self, next: Self) -> Option<Self> {
        match (self, next) {
            (Self::O, Self::A) => Some(Self::Wa),
            (Self::O, Self::Ae) => Some(Self::Wae),
            (Self::O, Self::I) => Some(Self::Oe),
            (Self::U, Self::Eo) => Some(Self::Weo),
            (Self::U, Self::E) => Some(Self::We),
            (Self::U, Self::I) => Some(Self::Wi),
            (Self::Eu, Self::I) => Some(Self::Yi),
            _ => None,
        }
    }

    /// Reverses compound vowel composition by one jamo on BackSpace.
    pub const fn decompose_backspace(self) -> Option<Self> {
        match self {
            Self::Wa | Self::Wae | Self::Oe => Some(Self::O),
            Self::Weo | Self::We | Self::Wi => Some(Self::U),
            Self::Yi => Some(Self::Eu),
            _ => None,
        }
    }
}

/// Unicode Hangul Jongseong (trailing consonants, 27 entries in U+11A8 order).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum Jongseong {
    Giyeok = 0,
    SsangGiyeok = 1,
    GiyeokSiot = 2,
    Nieun = 3,
    NieunJieut = 4,
    NieunHieuh = 5,
    Digeut = 6,
    Rieul = 7,
    RieulGiyeok = 8,
    RieulMieum = 9,
    RieulBieup = 10,
    RieulSiot = 11,
    RieulTieut = 12,
    RieulPieup = 13,
    RieulHieuh = 14,
    Mieum = 15,
    Bieup = 16,
    BieupSiot = 17,
    Siot = 18,
    SsangSiot = 19,
    Ieung = 20,
    Jieut = 21,
    Chieut = 22,
    Kieuk = 23,
    Tieut = 24,
    Pieup = 25,
    Hieuh = 26,
}

/// How a jongseong splits when followed by a vowel (도깨비불 현상).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JongSplit {
    /// Entire jongseong moves to the next syllable's choseong (`간` + `ㅏ` -> `가` + `나`).
    Single(Choseong),
    /// First consonant stays as jongseong; second moves to next choseong (`닭` + `ㅏ` -> `달` + `가`).
    Compound(Jongseong, Choseong),
}

impl Jongseong {
    /// Hangul Compatibility Jamo (`U+3131..U+314E`) for standalone display/commit.
    pub const fn compat_jamo(self) -> char {
        match self {
            Self::Giyeok => 'ㄱ',
            Self::SsangGiyeok => 'ㄲ',
            Self::GiyeokSiot => 'ㄳ',
            Self::Nieun => 'ㄴ',
            Self::NieunJieut => 'ㄵ',
            Self::NieunHieuh => 'ㄶ',
            Self::Digeut => 'ㄷ',
            Self::Rieul => 'ㄹ',
            Self::RieulGiyeok => 'ㄺ',
            Self::RieulMieum => 'ㄻ',
            Self::RieulBieup => 'ㄼ',
            Self::RieulSiot => 'ㄽ',
            Self::RieulTieut => 'ㄾ',
            Self::RieulPieup => 'ㄿ',
            Self::RieulHieuh => 'ㅀ',
            Self::Mieum => 'ㅁ',
            Self::Bieup => 'ㅂ',
            Self::BieupSiot => 'ㅄ',
            Self::Siot => 'ㅅ',
            Self::SsangSiot => 'ㅆ',
            Self::Ieung => 'ㅇ',
            Self::Jieut => 'ㅈ',
            Self::Chieut => 'ㅊ',
            Self::Kieuk => 'ㅋ',
            Self::Tieut => 'ㅌ',
            Self::Pieup => 'ㅍ',
            Self::Hieuh => 'ㅎ',
        }
    }

    /// Standard 2-bulsik compound jongseong (겹받침, 11 pairs).
    ///
    /// Note: `ㄱ+ㄱ` and `ㅅ+ㅅ` intentionally do NOT merge into `ㄲ`/`ㅆ` in
    /// standard 2-bulsik so sequences like `학교` (`학+교`) and `옷소매` compose
    /// cleanly; `ㄲ`/`ㅆ` are entered via Shift+R / Shift+T.
    pub const fn try_combine(self, next: Self) -> Option<Self> {
        match (self, next) {
            (Self::Giyeok, Self::Siot) => Some(Self::GiyeokSiot),
            (Self::Nieun, Self::Jieut) => Some(Self::NieunJieut),
            (Self::Nieun, Self::Hieuh) => Some(Self::NieunHieuh),
            (Self::Rieul, Self::Giyeok) => Some(Self::RieulGiyeok),
            (Self::Rieul, Self::Mieum) => Some(Self::RieulMieum),
            (Self::Rieul, Self::Bieup) => Some(Self::RieulBieup),
            (Self::Rieul, Self::Siot) => Some(Self::RieulSiot),
            (Self::Rieul, Self::Tieut) => Some(Self::RieulTieut),
            (Self::Rieul, Self::Pieup) => Some(Self::RieulPieup),
            (Self::Rieul, Self::Hieuh) => Some(Self::RieulHieuh),
            (Self::Bieup, Self::Siot) => Some(Self::BieupSiot),
            _ => None,
        }
    }

    /// Reverses all 11 compound jongseong by one jamo on BackSpace.
    pub const fn decompose_backspace(self) -> Option<Self> {
        match self {
            Self::GiyeokSiot => Some(Self::Giyeok),
            Self::NieunJieut | Self::NieunHieuh => Some(Self::Nieun),
            Self::RieulGiyeok
            | Self::RieulMieum
            | Self::RieulBieup
            | Self::RieulSiot
            | Self::RieulTieut
            | Self::RieulPieup
            | Self::RieulHieuh => Some(Self::Rieul),
            Self::BieupSiot => Some(Self::Bieup),
            _ => None,
        }
    }

    /// Splits a jongseong when a vowel arrives (도깨비불).
    pub const fn split_for_vowel(self) -> JongSplit {
        match self {
            Self::Giyeok => JongSplit::Single(Choseong::Giyeok),
            Self::SsangGiyeok => JongSplit::Single(Choseong::SsangGiyeok),
            Self::GiyeokSiot => JongSplit::Compound(Self::Giyeok, Choseong::Siot),
            Self::Nieun => JongSplit::Single(Choseong::Nieun),
            Self::NieunJieut => JongSplit::Compound(Self::Nieun, Choseong::Jieut),
            Self::NieunHieuh => JongSplit::Compound(Self::Nieun, Choseong::Hieuh),
            Self::Digeut => JongSplit::Single(Choseong::Digeut),
            Self::Rieul => JongSplit::Single(Choseong::Rieul),
            Self::RieulGiyeok => JongSplit::Compound(Self::Rieul, Choseong::Giyeok),
            Self::RieulMieum => JongSplit::Compound(Self::Rieul, Choseong::Mieum),
            Self::RieulBieup => JongSplit::Compound(Self::Rieul, Choseong::Bieup),
            Self::RieulSiot => JongSplit::Compound(Self::Rieul, Choseong::Siot),
            Self::RieulTieut => JongSplit::Compound(Self::Rieul, Choseong::Tieut),
            Self::RieulPieup => JongSplit::Compound(Self::Rieul, Choseong::Pieup),
            Self::RieulHieuh => JongSplit::Compound(Self::Rieul, Choseong::Hieuh),
            Self::Mieum => JongSplit::Single(Choseong::Mieum),
            Self::Bieup => JongSplit::Single(Choseong::Bieup),
            Self::BieupSiot => JongSplit::Compound(Self::Bieup, Choseong::Siot),
            Self::Siot => JongSplit::Single(Choseong::Siot),
            Self::SsangSiot => JongSplit::Single(Choseong::SsangSiot),
            Self::Ieung => JongSplit::Single(Choseong::Ieung),
            Self::Jieut => JongSplit::Single(Choseong::Jieut),
            Self::Chieut => JongSplit::Single(Choseong::Chieut),
            Self::Kieuk => JongSplit::Single(Choseong::Kieuk),
            Self::Tieut => JongSplit::Single(Choseong::Tieut),
            Self::Pieup => JongSplit::Single(Choseong::Pieup),
            Self::Hieuh => JongSplit::Single(Choseong::Hieuh),
        }
    }
}

/// Composes a precomposed Unicode Hangul syllable (`U+AC00..=U+D7A3`).
pub fn compose_syllable(cho: Choseong, jung: Jungseong, jong: Option<Jongseong>) -> char {
    let jong_idx = jong.map_or(0, |j| j as u32 + 1);
    let code = HANGUL_SYLLABLE_BASE
        + (cho as u32) * (JUNG_COUNT * JONG_COUNT)
        + (jung as u32) * JONG_COUNT
        + jong_idx;
    // All combinations of valid Choseong (0..19), Jungseong (0..21), and
    // jong_idx (0..28) lie strictly inside U+AC00..=U+D7A3.
    char::from_u32(code).unwrap_or('\u{FFFD}')
}
