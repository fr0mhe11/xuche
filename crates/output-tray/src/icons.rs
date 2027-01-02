//! Embedded network-byte-order ARGB32 tray icons for `Latin` and `Hangul` modes.
//!
//! Generated offline from `icon/en_icon.png` and `icon/ko_icon.png` (white pixel
//! glyphs on opaque black background, legible on both light and dark panels) so
//! `xuche-tray` needs zero runtime image decoding or external asset lookups.

use protocol::InputMode;

/// SNI `IconPixmap` entry: `(width, height, argb32_big_endian_bytes)`.
pub type IconPixmap = (i32, i32, Vec<u8>);

const EN_32_ARGB32: &[u8] = include_bytes!("../assets/en_32.argb32");
const EN_64_ARGB32: &[u8] = include_bytes!("../assets/en_64.argb32");
const KO_32_ARGB32: &[u8] = include_bytes!("../assets/ko_32.argb32");
const KO_64_ARGB32: &[u8] = include_bytes!("../assets/ko_64.argb32");

pub fn pixmaps_for_mode(mode: InputMode) -> Vec<IconPixmap> {
    match mode {
        InputMode::Latin => vec![
            (32, 32, EN_32_ARGB32.to_vec()),
            (64, 64, EN_64_ARGB32.to_vec()),
        ],
        InputMode::Hangul => vec![
            (32, 32, KO_32_ARGB32.to_vec()),
            (64, 64, KO_64_ARGB32.to_vec()),
        ],
    }
}

pub const fn tooltip_description(mode: InputMode) -> &'static str {
    match mode {
        InputMode::Latin => "English (Latin)",
        InputMode::Hangul => "한글 (Hangul)",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_valid_argb32(w: i32, h: i32, bytes: &[u8]) {
        assert_eq!(bytes.len(), (w * h * 4) as usize);
        let mut has_dark = false;
        let mut has_bright = false;
        let (pixels, remainder) = bytes.as_chunks::<4>();
        assert!(remainder.is_empty());
        for px in pixels {
            // Network-byte-order ARGB32: [A, R, G, B].
            assert_eq!(px[0], 0xFF, "icon pixels must be opaque");
            if px[1] < 16 && px[2] < 16 && px[3] < 16 {
                has_dark = true;
            }
            if px[1] > 200 && px[2] > 200 && px[3] > 200 {
                has_bright = true;
            }
        }
        assert!(has_dark, "expected dark background pixels");
        assert!(has_bright, "expected bright glyph pixels");
    }

    #[test]
    fn embedded_pixmaps_have_valid_argb32_dimensions_and_contrast() {
        let latin = pixmaps_for_mode(InputMode::Latin);
        let hangul = pixmaps_for_mode(InputMode::Hangul);

        assert_eq!(latin.len(), 2);
        assert_eq!(hangul.len(), 2);

        for (w, h, bytes) in &latin {
            assert_valid_argb32(*w, *h, bytes);
        }
        for (w, h, bytes) in &hangul {
            assert_valid_argb32(*w, *h, bytes);
        }
        assert_ne!(latin[0].2, hangul[0].2);
        assert_ne!(latin[1].2, hangul[1].2);
    }

    #[test]
    fn tooltip_descriptions_match_modes() {
        assert_eq!(tooltip_description(InputMode::Latin), "English (Latin)");
        assert_eq!(tooltip_description(InputMode::Hangul), "한글 (Hangul)");
    }
}
