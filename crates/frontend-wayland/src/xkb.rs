//! Wayland keymap loading and XKB keycode -> `(keysym, Modifiers)` translation.

use std::os::fd::OwnedFd;

use protocol::Modifiers;
use xkbcommon::xkb;

/// Evdev/Wayland keycodes are 8 less than XKB keycodes.
///
/// This offset MUST ONLY be applied when querying `xkbcommon`; bypass key
/// forwarding over Wayland (`context.key` / `virtual_keyboard.key`) MUST use
/// the original un-offset Wayland keycode.
pub const WAYLAND_XKB_KEYCODE_OFFSET: u32 = 8;

/// Converts a Wayland/evdev keycode to an XKB keycode (`keycode + 8`).
pub const fn wayland_to_xkb_keycode(wayland_keycode: u32) -> u32 {
    wayland_keycode.saturating_add(WAYLAND_XKB_KEYCODE_OFFSET)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TranslatedKey {
    /// Original Wayland keycode (WITHOUT `+ 8`).
    pub keycode: u32,
    pub keysym: u32,
    pub modifiers: Modifiers,
    pub pressed: bool,
}

pub struct XkbHandler {
    context: xkb::Context,
    state: Option<xkb::State>,
}

impl XkbHandler {
    /// Initializes an XKB handler with a default RMLVO keymap fallback until
    /// the compositor sends a `keymap` event.
    pub fn new() -> Self {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let state = xkb::Keymap::new_from_names(
            &context,
            "",
            "",
            "",
            "",
            None,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .map(|keymap| xkb::State::new(&keymap));

        Self { context, state }
    }

    #[cfg(test)]
    pub fn from_rmlvo(layout: &str, variant: &str) -> Option<Self> {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_names(
            &context,
            "",
            "",
            layout,
            variant,
            None,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )?;
        let state = xkb::State::new(&keymap);
        Some(Self {
            context,
            state: Some(state),
        })
    }

    #[cfg(test)]
    pub fn from_keymap_str(keymap_str: &str) -> Option<Self> {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_string(
            &context,
            keymap_str.to_string(),
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )?;
        let state = xkb::State::new(&keymap);
        Some(Self {
            context,
            state: Some(state),
        })
    }

    /// Loads an `XkbV1` keymap from a Wayland compositor `OwnedFd`.
    pub fn load_keymap_from_fd(&mut self, fd: OwnedFd, size: u32) -> Result<(), String> {
        if size == 0 {
            return Err("ignoring zero-sized Wayland keymap".to_string());
        }

        // SAFETY: `fd` is an open, compositor-supplied read-only keymap fd of
        // `size` bytes for `KEYMAP_FORMAT_TEXT_V1`; `xkbcommon` maps it with
        // `MAP_PRIVATE` during compilation and does not retain the mapping.
        let keymap = unsafe {
            xkb::Keymap::new_from_fd(
                &self.context,
                fd,
                size as usize,
                xkb::KEYMAP_FORMAT_TEXT_V1,
                xkb::KEYMAP_COMPILE_NO_FLAGS,
            )
        }
        .map_err(|err| format!("failed to map keymap fd: {err}"))?
        .ok_or_else(|| "xkbcommon rejected compositor keymap".to_string())?;

        self.state = Some(xkb::State::new(&keymap));
        Ok(())
    }

    /// Updates active XKB modifier masks from a Wayland `modifiers` event.
    pub fn update_mask(&mut self, depressed: u32, latched: u32, locked: u32, group: u32) {
        if let Some(ref mut state) = self.state {
            state.update_mask(depressed, latched, locked, 0, 0, group);
        }
    }

    /// Extracts `protocol::Modifiers` from the current XKB state.
    pub fn modifiers(&self) -> Modifiers {
        let Some(ref state) = self.state else {
            return Modifiers::empty();
        };

        let mut mods = Modifiers::empty();
        if state.mod_name_is_active(xkb::MOD_NAME_SHIFT, xkb::STATE_MODS_EFFECTIVE) {
            mods |= Modifiers::SHIFT;
        }
        if state.mod_name_is_active(xkb::MOD_NAME_CTRL, xkb::STATE_MODS_EFFECTIVE) {
            mods |= Modifiers::CTRL;
        }
        if state.mod_name_is_active(xkb::MOD_NAME_ALT, xkb::STATE_MODS_EFFECTIVE) {
            mods |= Modifiers::ALT;
        }
        if state.mod_name_is_active(xkb::MOD_NAME_LOGO, xkb::STATE_MODS_EFFECTIVE) {
            mods |= Modifiers::SUPER;
        }
        if state.mod_name_is_active(xkb::MOD_NAME_CAPS, xkb::STATE_MODS_EFFECTIVE) {
            mods |= Modifiers::CAPS_LOCK;
        }
        // AltGr (ISO_Level3_Shift) maps to virtual `LevelThree` / real `Mod5`.
        if state.mod_name_is_active("LevelThree", xkb::STATE_MODS_EFFECTIVE)
            || state.mod_name_is_active("Mod5", xkb::STATE_MODS_EFFECTIVE)
        {
            mods |= Modifiers::ALT_GR;
        }
        // Query ONLY virtual `LevelFive` (never raw `Mod3`), because some XKB
        // keymaps bind `ScrollLock` to `Mod3`, which would permanently bypass Hangul.
        if state.mod_name_is_active("LevelFive", xkb::STATE_MODS_EFFECTIVE) {
            mods |= Modifiers::LEVEL5;
        }
        mods
    }

    /// Returns whether the XKB keymap marks this key as repeatable.
    ///
    /// Modifiers, locks, and non-repeating keys (e.g. `Hangul` / `Alt_R` on
    /// Korean layouts) return `false` so they never start a repeat timer.
    pub fn key_repeats(&self, wayland_keycode: u32) -> bool {
        let Some(ref state) = self.state else {
            return true;
        };
        let xkb_keycode = xkb::Keycode::new(wayland_to_xkb_keycode(wayland_keycode));
        state.get_keymap().key_repeats(xkb_keycode)
    }

    /// Translates a Wayland key event into `(original_keycode, keysym, Modifiers, pressed)`.
    pub fn translate_key(&self, wayland_keycode: u32, pressed: bool) -> Option<TranslatedKey> {
        let state = self.state.as_ref()?;
        let xkb_keycode = xkb::Keycode::new(wayland_to_xkb_keycode(wayland_keycode));
        let keysym = state.key_get_one_sym(xkb_keycode).raw();
        Some(TranslatedKey {
            keycode: wayland_keycode,
            keysym,
            modifiers: self.modifiers(),
            pressed,
        })
    }

    #[cfg(test)]
    fn mod_bit(&self, mod_name: &str) -> Option<u32> {
        let state = self.state.as_ref()?;
        let idx = state.get_keymap().mod_get_index(mod_name);
        if idx == xkb::MOD_INVALID {
            None
        } else {
            Some(1u32 << idx)
        }
    }
}

#[cfg(test)]
mod tests {
    use protocol::keysym;

    use super::*;

    // Minimal self-contained XKB keymap (no reliance on host /usr/share/X11/xkb).
    const TEST_KEYMAP: &str = r#"
xkb_keymap {
    xkb_keycodes "test" {
        minimum = 8;
        maximum = 255;
        <BKSP> = 22;
        <RTRN> = 36;
        <AD04> = 27;
        <AC01> = 38;
        <AC08> = 45;
        <SPCE> = 65;
        <LFSH> = 50;
        <LCTL> = 37;
        <LALT> = 64;
        <RALT> = 108;
        <LWIN> = 133;
        <CAPS> = 66;
        <HNGL> = 130;
    };
    xkb_types "test" {
        virtual_modifiers Alt, Super;
        type "ONE_LEVEL" {
            modifiers = none;
            level_name[Level1] = "Any";
        };
        type "ALPHABETIC" {
            modifiers = Shift + Lock;
            map[Shift] = Level2;
            map[Lock] = Level2;
            level_name[Level1] = "Base";
            level_name[Level2] = "Caps";
        };
    };
    xkb_compatibility "test" {
        virtual_modifiers Alt, Super;
    };
    xkb_symbols "test" {
        key <BKSP> { [ BackSpace ] };
        key <RTRN> { [ Return ] };
        key <AD04> { type="ALPHABETIC", [ r, R ] };
        key <AC01> { type="ALPHABETIC", [ a, A ] };
        key <AC08> { type="ALPHABETIC", [ k, K ] };
        key <SPCE> { [ space ] };
        key <LFSH> { [ Shift_L ] };
        key <LCTL> { [ Control_L ] };
        key <LALT> { [ Alt_L ] };
        key <RALT> { [ Alt_R ] };
        key <LWIN> { [ Super_L ] };
        key <CAPS> { [ Caps_Lock ] };
        key <HNGL> { repeat = No, [ Hangul ] };

        modifier_map Shift   { <LFSH> };
        modifier_map Lock    { <CAPS> };
        modifier_map Control { <LCTL> };
        modifier_map Mod1    { <LALT>, <RALT> };
        modifier_map Mod4    { <LWIN> };
    };
};
"#;

    fn test_handler() -> XkbHandler {
        XkbHandler::from_keymap_str(TEST_KEYMAP).expect("compile minimal test XKB keymap")
    }

    #[test]
    fn wayland_keycode_offset_is_plus_eight() {
        // Evdev KEY_BACKSPACE = 14 -> XKB <BKSP> = 22
        assert_eq!(wayland_to_xkb_keycode(14), 22);
        // Evdev KEY_R = 19 -> XKB <AD04> = 27
        assert_eq!(wayland_to_xkb_keycode(19), 27);
        // Evdev KEY_A = 30 -> XKB <AC01> = 38
        assert_eq!(wayland_to_xkb_keycode(30), 38);
    }

    #[test]
    fn translates_basic_letters_and_special_keys_preserving_original_keycode() {
        let handler = test_handler();

        let r_key = handler.translate_key(19, true).expect("KEY_R");
        assert_eq!(
            r_key,
            TranslatedKey {
                keycode: 19,
                keysym: b'r' as u32,
                modifiers: Modifiers::empty(),
                pressed: true,
            }
        );

        let k_key = handler.translate_key(37, true).expect("KEY_K");
        assert_eq!(k_key.keycode, 37);
        assert_eq!(k_key.keysym, b'k' as u32);

        let bksp = handler.translate_key(14, true).expect("KEY_BACKSPACE");
        assert_eq!(bksp.keycode, 14);
        assert_eq!(bksp.keysym, keysym::BACKSPACE);

        let ret = handler.translate_key(28, true).expect("KEY_ENTER");
        assert_eq!(ret.keysym, keysym::RETURN);

        let space = handler.translate_key(57, true).expect("KEY_SPACE");
        assert_eq!(space.keysym, keysym::SPACE);

        let hangul = handler.translate_key(122, true).expect("KEY_HANGEUL");
        assert_eq!(hangul.keysym, keysym::HANGUL);

        let alt_r = handler.translate_key(100, true).expect("KEY_RIGHTALT");
        assert_eq!(alt_r.keysym, keysym::ALT_R);
    }

    #[test]
    fn shift_modifier_produces_uppercase_keysym_and_shift_flag() {
        let mut handler = test_handler();
        let shift = handler.mod_bit(xkb::MOD_NAME_SHIFT).expect("Shift bit");
        handler.update_mask(shift, 0, 0, 0);

        let shifted_r = handler.translate_key(19, true).expect("Shift+R");
        assert_eq!(shifted_r.keycode, 19);
        assert_eq!(shifted_r.keysym, b'R' as u32);
        assert_eq!(shifted_r.modifiers, Modifiers::SHIFT);

        let shift_space = handler.translate_key(57, true).expect("Shift+Space");
        assert_eq!(shift_space.keysym, keysym::SPACE);
        assert_eq!(shift_space.modifiers, Modifiers::SHIFT);
    }

    #[test]
    fn ctrl_alt_super_and_caps_lock_modifier_mapping() {
        let mut handler = test_handler();
        let ctrl = handler.mod_bit(xkb::MOD_NAME_CTRL).expect("Ctrl bit");
        let alt = handler.mod_bit(xkb::MOD_NAME_ALT).expect("Alt bit");
        let logo = handler.mod_bit(xkb::MOD_NAME_LOGO).expect("Super bit");
        let caps = handler.mod_bit(xkb::MOD_NAME_CAPS).expect("Caps bit");

        handler.update_mask(ctrl, 0, 0, 0);
        assert_eq!(handler.modifiers(), Modifiers::CTRL);

        handler.update_mask(ctrl | alt | logo, 0, caps, 0);
        assert_eq!(
            handler.modifiers(),
            Modifiers::CTRL | Modifiers::ALT | Modifiers::SUPER | Modifiers::CAPS_LOCK
        );

        // CapsLock alone yields CAPS_LOCK flag and uppercase keysym for alphabetic keys.
        handler.update_mask(0, 0, caps, 0);
        let caps_r = handler.translate_key(19, true).expect("CapsLock+R");
        assert_eq!(caps_r.modifiers, Modifiers::CAPS_LOCK);
        assert_eq!(caps_r.keysym, b'R' as u32);
    }

    #[test]
    fn release_event_preserves_pressed_false() {
        let handler = test_handler();
        let rel = handler.translate_key(30, false).expect("KEY_A release");
        assert_eq!(rel.keycode, 30);
        assert_eq!(rel.keysym, b'a' as u32);
        assert!(!rel.pressed);
    }

    #[test]
    fn zero_size_keymap_fd_is_rejected_without_breaking_state() {
        let mut handler = test_handler();
        let dev_null = std::fs::File::open("/dev/null").expect("open /dev/null");
        let res = handler.load_keymap_from_fd(OwnedFd::from(dev_null), 0);
        assert!(res.is_err());
        // Existing XKB state remains intact after rejecting empty keymap.
        assert_eq!(
            handler.translate_key(19, true).map(|k| k.keysym),
            Some(b'r' as u32)
        );
    }

    #[test]
    fn key_repeats_distinguishes_typing_keys_from_non_repeating_keys() {
        let handler = test_handler();
        assert!(handler.key_repeats(19)); // KEY_R
        assert!(handler.key_repeats(14)); // KEY_BACKSPACE
        assert!(!handler.key_repeats(122)); // KEY_HANGEUL (repeat = No)
    }

    async fn with_test_daemon<F, Fut>(name: &str, cfg: config::Config, f: F)
    where
        F: FnOnce(client_sdk::InputClient) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(1);

        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "xuche-wayland-xkb-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp socket dir");

        let running = daemon::start_server(&dir, cfg).expect("start daemon");
        let mut client =
            client_sdk::InputClient::with_socket_dir(&dir, protocol::ProtocolKind::Wayland);
        assert!(client.connect().is_ok());
        assert!(client.focus_in());

        f(client).await;

        running.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn send_translated(
        xkb: &XkbHandler,
        client: &mut client_sdk::InputClient,
        wayland_keycode: u32,
    ) -> (TranslatedKey, protocol::KeyResponse) {
        let translated = xkb
            .translate_key(wayland_keycode, true)
            .expect("translate Wayland keycode");
        let resp = client.key_event(
            translated.keycode,
            translated.keysym,
            translated.modifiers,
            translated.pressed,
        );
        (translated, resp)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn real_xkb_uk_qwerty_with_sebeolsik_390_e2e() {
        use protocol::keycode::*;

        let Some(mut xkb) = XkbHandler::from_rmlvo("gb", "") else {
            // Skip gracefully only if host lacks xkeyboard-config data.
            return;
        };
        let shift = xkb.mod_bit(xkb::MOD_NAME_SHIFT).expect("Shift bit");

        let cfg = config::Config {
            layout: config::HangulLayout::Sebeolsik390,
            initial_mode: protocol::InputMode::Latin,
            ..config::Config::default()
        };

        with_test_daemon("uk-390", cfg, |mut client| async move {
            // 1. Verify real system `gb` keymap produces UK symbols (`"` on Shift+2, `£` on Shift+3, `@` on Shift+')
            //    and Latin mode bypasses them intact to the app.
            xkb.update_mask(shift, 0, 0, 0);
            let (t2, r2) = send_translated(&xkb, &mut client, KEY_2);
            assert_eq!(t2.keycode, KEY_2);
            assert_eq!(t2.keysym, b'"' as u32);
            assert_eq!(r2, protocol::KeyResponse::bypass());

            let (t3, r3) = send_translated(&xkb, &mut client, KEY_3);
            assert_eq!(t3.keysym, 0x00a3); // £
            assert_eq!(r3, protocol::KeyResponse::bypass());

            let (t_apos, r_apos) = send_translated(&xkb, &mut client, KEY_APOSTROPHE);
            assert_eq!(t_apos.keysym, b'@' as u32);
            assert_eq!(r_apos, protocol::KeyResponse::bypass());

            // 2. Switch to Hangul mode (Shift+Space) and verify physical 3-bulsik 390 ignores UK symbol swaps.
            let (_, toggle) = send_translated(&xkb, &mut client, KEY_SPACE);
            assert_eq!(toggle, protocol::KeyResponse::handled());

            // Physical Shift+2 (UK `"`) -> 3-bulsik 390 `@`; physical Shift+' (UK `@`) -> 3-bulsik 390 `"`.
            let (_, r_at) = send_translated(&xkb, &mut client, KEY_2);
            assert_eq!(r_at, protocol::KeyResponse::commit_only("@".into()));
            let (_, r_quote) = send_translated(&xkb, &mut client, KEY_APOSTROPHE);
            assert_eq!(r_quote, protocol::KeyResponse::commit_only("\"".into()));

            // Unshifted: `k f s` -> `간`, then UK ISO KEY_102ND (`\`) flushes & bypasses cleanly.
            xkb.update_mask(0, 0, 0, 0);
            assert_eq!(
                send_translated(&xkb, &mut client, KEY_K)
                    .1
                    .preedit
                    .as_deref(),
                Some("ㄱ")
            );
            assert_eq!(
                send_translated(&xkb, &mut client, KEY_F)
                    .1
                    .preedit
                    .as_deref(),
                Some("가")
            );
            assert_eq!(
                send_translated(&xkb, &mut client, KEY_S)
                    .1
                    .preedit
                    .as_deref(),
                Some("간")
            );
            let (t_iso, r_iso) = send_translated(&xkb, &mut client, KEY_102ND);
            assert_eq!(t_iso.keysym, b'\\' as u32);
            assert_eq!(r_iso, protocol::KeyResponse::flush_and_bypass("간".into()));
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn real_xkb_dvorak_and_qwertz_with_hangul_layouts_e2e() {
        use protocol::keycode::*;

        // 1. US Dvorak + Dubeolsik (`KEY_R`='p', `KEY_K`='t', `KEY_S`='o' -> `간`)
        if let Some(xkb) = XkbHandler::from_rmlvo("us", "dvorak") {
            let cfg_dub = config::Config {
                layout: config::HangulLayout::Dubeolsik,
                initial_mode: protocol::InputMode::Hangul,
                ..config::Config::default()
            };
            with_test_daemon("dvorak-dub", cfg_dub, |mut client| async move {
                let (tr, rr) = send_translated(&xkb, &mut client, KEY_R);
                assert_eq!(tr.keysym, b'p' as u32);
                assert_eq!(rr.preedit.as_deref(), Some("ㄱ"));

                let (tk, rk) = send_translated(&xkb, &mut client, KEY_K);
                assert_eq!(tk.keysym, b't' as u32);
                assert_eq!(rk.preedit.as_deref(), Some("가"));

                let (ts, rs) = send_translated(&xkb, &mut client, KEY_S);
                assert_eq!(ts.keysym, b'o' as u32);
                assert_eq!(rs.preedit.as_deref(), Some("간"));
            })
            .await;
        }

        // 2. US Dvorak + Sebeolsik 390 (`KEY_K`='t', `KEY_F`='u', `KEY_S`='o' -> `간`)
        if let Some(xkb) = XkbHandler::from_rmlvo("us", "dvorak") {
            let cfg_390 = config::Config {
                layout: config::HangulLayout::Sebeolsik390,
                initial_mode: protocol::InputMode::Hangul,
                ..config::Config::default()
            };
            with_test_daemon("dvorak-390", cfg_390, |mut client| async move {
                let (tk, rk) = send_translated(&xkb, &mut client, KEY_K);
                assert_eq!(tk.keysym, b't' as u32);
                assert_eq!(rk.preedit.as_deref(), Some("ㄱ"));

                let (tf, rf) = send_translated(&xkb, &mut client, KEY_F);
                assert_eq!(tf.keysym, b'u' as u32);
                assert_eq!(rf.preedit.as_deref(), Some("가"));

                let (ts, rs) = send_translated(&xkb, &mut client, KEY_S);
                assert_eq!(ts.keysym, b'o' as u32);
                assert_eq!(rs.preedit.as_deref(), Some("간"));
            })
            .await;
        }

        // 3. German QWERTZ (`KEY_Y`='z', `KEY_Z`='y') + Dubeolsik (`KEY_Y` -> `ㅛ`, `KEY_Z` -> `ㅋ`)
        if let Some(xkb) = XkbHandler::from_rmlvo("de", "") {
            let cfg_de = config::Config {
                layout: config::HangulLayout::Dubeolsik,
                initial_mode: protocol::InputMode::Hangul,
                ..config::Config::default()
            };
            with_test_daemon("de-dub", cfg_de, |mut client| async move {
                let (tz, rz) = send_translated(&xkb, &mut client, KEY_Z);
                assert_eq!(tz.keysym, b'y' as u32);
                assert_eq!(rz.preedit.as_deref(), Some("ㅋ"));

                let (ty, ry) = send_translated(&xkb, &mut client, KEY_Y);
                assert_eq!(ty.keysym, b'z' as u32);
                assert_eq!(ry.preedit.as_deref(), Some("쿄"));
            })
            .await;
        }
    }

    #[test]
    fn mod3_scroll_lock_does_not_trigger_level5_while_level5_and_altgr_map_cleanly() {
        const SCROLL_MOD3_KEYMAP: &str = r#"
xkb_keymap {
    xkb_keycodes "scroll_mod3" {
        minimum = 8;
        maximum = 255;
        <SCLK> = 78;
        <RALT> = 108;
    };
    xkb_types "scroll_mod3" {
        virtual_modifiers LevelThree, LevelFive;
        type "ONE_LEVEL" {
            modifiers = none;
            level_name[Level1] = "Any";
        };
    };
    xkb_compatibility "scroll_mod3" {
        virtual_modifiers LevelThree, LevelFive;
    };
    xkb_symbols "scroll_mod3" {
        key <SCLK> { [ Scroll_Lock ] };
        key <RALT> { [ ISO_Level3_Shift ] };
        modifier_map Mod3 { <SCLK> };
        modifier_map Mod5 { <RALT> };
    };
};
"#;
        let mut handler =
            XkbHandler::from_keymap_str(SCROLL_MOD3_KEYMAP).expect("compile scroll_mod3 keymap");
        let mod3 = handler.mod_bit("Mod3").expect("Mod3 bit");
        let mod5 = handler.mod_bit("Mod5").expect("Mod5 bit");

        // ScrollLock bound to Mod3 without LevelFive must NOT set LEVEL5.
        handler.update_mask(0, 0, mod3, 0);
        assert_eq!(handler.modifiers(), Modifiers::empty());

        // Mod5 sets ALT_GR cleanly.
        handler.update_mask(mod5, 0, 0, 0);
        assert_eq!(handler.modifiers(), Modifiers::ALT_GR);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn real_xkb_uk_extd_us_intl_colemak_and_dvp_altgr_e2e() {
        use protocol::keycode::*;

        // 1. UK (`gb`) & UK Extended (`gb(extd)`): AltGr+4 (€) and AltGr letter chord
        //    (`gb`: AltGr+a -> æ; `gb(extd)`: AltGr+e -> é) across Dubeolsik & Sebeolsik 390
        //    (where physical KEY_4 normally maps to ㅛ).
        for (variant, letter_key, expected_sym) in
            [("", KEY_A, 0x00e6u32), ("extd", KEY_E, 0x00e9u32)]
        {
            let Some(mut xkb) = XkbHandler::from_rmlvo("gb", variant) else {
                continue;
            };
            let altgr = xkb
                .mod_bit("Mod5")
                .or_else(|| xkb.mod_bit("LevelThree"))
                .expect("AltGr modifier bit");

            // Dubeolsik: composing "한", AltGr+letter flushes "한" and bypasses instead of Hangul jamo.
            let cfg_dub = config::Config {
                layout: config::HangulLayout::Dubeolsik,
                initial_mode: protocol::InputMode::Hangul,
                ..config::Config::default()
            };
            with_test_daemon(
                &format!("gb-{variant}-dub"),
                cfg_dub,
                |mut client| async move {
                    assert_eq!(
                        send_translated(&xkb, &mut client, KEY_G)
                            .1
                            .preedit
                            .as_deref(),
                        Some("ㅎ")
                    );
                    assert_eq!(
                        send_translated(&xkb, &mut client, KEY_K)
                            .1
                            .preedit
                            .as_deref(),
                        Some("하")
                    );
                    assert_eq!(
                        send_translated(&xkb, &mut client, KEY_S)
                            .1
                            .preedit
                            .as_deref(),
                        Some("한")
                    );

                    xkb.update_mask(altgr, 0, 0, 0);
                    let (tl, rl) = send_translated(&xkb, &mut client, letter_key);
                    assert!(tl.modifiers.contains(Modifiers::ALT_GR));
                    assert_eq!(tl.keysym, expected_sym);
                    assert_eq!(rl, protocol::KeyResponse::flush_and_bypass("한".into()));

                    let (t4, r4) = send_translated(&xkb, &mut client, KEY_4);
                    assert_eq!(t4.keysym, 0x20ac); // €
                    assert_eq!(r4, protocol::KeyResponse::bypass());
                },
            )
            .await;

            // Sebeolsik 390: physical KEY_4 is ㅛ, but AltGr+4 (€) must flush & bypass cleanly.
            let Some(mut xkb_390) = XkbHandler::from_rmlvo("gb", variant) else {
                continue;
            };
            let cfg_390 = config::Config {
                layout: config::HangulLayout::Sebeolsik390,
                initial_mode: protocol::InputMode::Hangul,
                ..config::Config::default()
            };
            with_test_daemon(
                &format!("gb-{variant}-390"),
                cfg_390,
                |mut client| async move {
                    assert_eq!(
                        send_translated(&xkb_390, &mut client, KEY_K)
                            .1
                            .preedit
                            .as_deref(),
                        Some("ㄱ")
                    );
                    assert_eq!(
                        send_translated(&xkb_390, &mut client, KEY_F)
                            .1
                            .preedit
                            .as_deref(),
                        Some("가")
                    );

                    xkb_390.update_mask(altgr, 0, 0, 0);
                    let (t4, r4) = send_translated(&xkb_390, &mut client, KEY_4);
                    assert!(t4.modifiers.contains(Modifiers::ALT_GR));
                    assert_eq!(t4.keysym, 0x20ac); // €
                    assert_eq!(r4, protocol::KeyResponse::flush_and_bypass("가".into()));
                },
            )
            .await;
        }

        // 2. US International (`us(intl)`): AltGr+e (é) & AltGr+5 (€) flush & bypass in Hangul mode.
        if let Some(mut xkb) = XkbHandler::from_rmlvo("us", "intl") {
            let altgr = xkb
                .mod_bit("Mod5")
                .or_else(|| xkb.mod_bit("LevelThree"))
                .expect("AltGr modifier bit");
            let cfg = config::Config {
                layout: config::HangulLayout::Dubeolsik,
                initial_mode: protocol::InputMode::Hangul,
                ..config::Config::default()
            };
            with_test_daemon("us-intl-altgr", cfg, |mut client| async move {
                assert_eq!(
                    send_translated(&xkb, &mut client, KEY_R)
                        .1
                        .preedit
                        .as_deref(),
                    Some("ㄱ")
                );
                assert_eq!(
                    send_translated(&xkb, &mut client, KEY_K)
                        .1
                        .preedit
                        .as_deref(),
                    Some("가")
                );

                xkb.update_mask(altgr, 0, 0, 0);
                let (te, re) = send_translated(&xkb, &mut client, KEY_E);
                assert!(te.modifiers.contains(Modifiers::ALT_GR));
                assert_eq!(te.keysym, 0x00e9); // é
                assert_eq!(re, protocol::KeyResponse::flush_and_bypass("가".into()));

                let (t5, r5) = send_translated(&xkb, &mut client, KEY_5);
                assert_eq!(t5.keysym, 0x20ac); // €
                assert_eq!(r5, protocol::KeyResponse::bypass());
            })
            .await;
        }

        // 3. US Colemak (`us(colemak)`): physical Hangul composition, CapsLock -> BackSpace
        //    jamo decomposition, and AltGr bypass.
        if let Some(mut xkb) = XkbHandler::from_rmlvo("us", "colemak") {
            let altgr = xkb
                .mod_bit("Mod5")
                .or_else(|| xkb.mod_bit("LevelThree"))
                .expect("AltGr modifier bit");
            let cfg = config::Config {
                layout: config::HangulLayout::Dubeolsik,
                initial_mode: protocol::InputMode::Hangul,
                ..config::Config::default()
            };
            with_test_daemon("us-colemak", cfg, |mut client| async move {
                // Physical KEY_R ('p'), KEY_K ('n'), KEY_S ('r') -> "간"
                assert_eq!(
                    send_translated(&xkb, &mut client, KEY_R)
                        .1
                        .preedit
                        .as_deref(),
                    Some("ㄱ")
                );
                assert_eq!(
                    send_translated(&xkb, &mut client, KEY_K)
                        .1
                        .preedit
                        .as_deref(),
                    Some("가")
                );
                assert_eq!(
                    send_translated(&xkb, &mut client, KEY_S)
                        .1
                        .preedit
                        .as_deref(),
                    Some("간")
                );

                // Colemak maps physical CapsLock (evdev 58) to BackSpace (0xff08): 간 -> 가
                const KEY_CAPSLOCK: u32 = 58;
                let (tbs, rbs) = send_translated(&xkb, &mut client, KEY_CAPSLOCK);
                assert_eq!(tbs.keysym, keysym::BACKSPACE);
                assert_eq!(rbs.preedit.as_deref(), Some("가"));

                // AltGr+a (á) flushes "가" and bypasses cleanly.
                xkb.update_mask(altgr, 0, 0, 0);
                let (ta, ra) = send_translated(&xkb, &mut client, KEY_A);
                assert!(ta.modifiers.contains(Modifiers::ALT_GR));
                assert_eq!(ta.keysym, 0x00e1); // á
                assert_eq!(ra, protocol::KeyResponse::flush_and_bypass("가".into()));
            })
            .await;
        }

        // 4. US Programmer Dvorak (`us(dvp)`): unshifted number row is symbols in Latin & Dubeolsik,
        //    and physical Sebeolsik 390 still composes Hangul regardless of DVP symbol swaps.
        if let Some(xkb) = XkbHandler::from_rmlvo("us", "dvp") {
            let cfg_dub = config::Config {
                layout: config::HangulLayout::Dubeolsik,
                initial_mode: protocol::InputMode::Hangul,
                ..config::Config::default()
            };
            with_test_daemon("us-dvp-dub", cfg_dub, |mut client| async move {
                assert_eq!(
                    send_translated(&xkb, &mut client, KEY_R)
                        .1
                        .preedit
                        .as_deref(),
                    Some("ㄱ")
                );
                assert_eq!(
                    send_translated(&xkb, &mut client, KEY_K)
                        .1
                        .preedit
                        .as_deref(),
                    Some("가")
                );
                // Physical KEY_1 on DVP emits '&', which Dubeolsik does not consume -> flush & bypass.
                let (t1, r1) = send_translated(&xkb, &mut client, KEY_1);
                assert_eq!(t1.keysym, b'&' as u32);
                assert_eq!(r1, protocol::KeyResponse::flush_and_bypass("가".into()));
            })
            .await;
        }
    }
}
