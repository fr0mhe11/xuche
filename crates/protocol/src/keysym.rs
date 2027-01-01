//! XKB keysym constants used across protocol, config, and engine crates.

pub const SPACE: u32 = 0x0020;

pub const BACKSPACE: u32 = 0xff08;
pub const TAB: u32 = 0xff09;
pub const RETURN: u32 = 0xff0d;
pub const ESCAPE: u32 = 0xff1b;
pub const DELETE: u32 = 0xffff;

pub const HANGUL: u32 = 0xff31;
pub const HANGUL_HANJA: u32 = 0xff34;

pub const HOME: u32 = 0xff50;
pub const LEFT: u32 = 0xff51;
pub const UP: u32 = 0xff52;
pub const RIGHT: u32 = 0xff53;
pub const DOWN: u32 = 0xff54;
pub const PAGE_UP: u32 = 0xff55;
pub const PAGE_DOWN: u32 = 0xff56;
pub const END: u32 = 0xff57;
pub const INSERT: u32 = 0xff63;

pub const MODE_SWITCH: u32 = 0xff7e;
pub const KP_ENTER: u32 = 0xff8d;

pub const ISO_LEVEL3_SHIFT: u32 = 0xfe03;
pub const ISO_LEVEL3_LATCH: u32 = 0xfe04;
pub const ISO_LEVEL3_LOCK: u32 = 0xfe05;
pub const ISO_LEVEL5_SHIFT: u32 = 0xfe11;
pub const ISO_LEVEL5_LATCH: u32 = 0xfe12;
pub const ISO_LEVEL5_LOCK: u32 = 0xfe13;

pub const SHIFT_L: u32 = 0xffe1;
pub const SHIFT_R: u32 = 0xffe2;
pub const CONTROL_L: u32 = 0xffe3;
pub const CONTROL_R: u32 = 0xffe4;
pub const CAPS_LOCK: u32 = 0xffe5;
pub const SHIFT_LOCK: u32 = 0xffe6;
pub const META_L: u32 = 0xffe7;
pub const META_R: u32 = 0xffe8;
pub const ALT_L: u32 = 0xffe9;
pub const ALT_R: u32 = 0xffea;
pub const SUPER_L: u32 = 0xffeb;
pub const SUPER_R: u32 = 0xffec;
pub const HYPER_L: u32 = 0xffed;
pub const HYPER_R: u32 = 0xffee;

/// Returns true if `keysym` is a standalone modifier key.
///
/// Modifier-only key presses (e.g. pressing Shift before typing a doubled
/// consonant like `ㄲ`, or pressing AltGr/Level5 before a level-shifted symbol)
/// must not flush an active composition unless explicitly bound as a toggle key
/// (such as `Alt_R`).
pub const fn is_modifier(keysym: u32) -> bool {
    matches!(
        keysym,
        SHIFT_L..=HYPER_R
            | ISO_LEVEL3_SHIFT..=ISO_LEVEL3_LOCK
            | ISO_LEVEL5_SHIFT..=ISO_LEVEL5_LOCK
            | MODE_SWITCH
    )
}
