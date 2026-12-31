//! wlroots/Hyprland/Sway `zwp_input_method_v2` + `zwp_virtual_keyboard_v1` backend.

use std::os::fd::{AsFd, OwnedFd};

use client_sdk::InputClient;
use protocol::KeyResponse;
use wayland_client::protocol::wl_keyboard::KeymapFormat;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{QueueHandle, WEnum};
use wayland_protocols::wp::text_input::zv3::client::zwp_text_input_v3::{
    ContentHint, ContentPurpose,
};
use wayland_protocols_misc::zwp_input_method_v2::client::zwp_input_method_keyboard_grab_v2::ZwpInputMethodKeyboardGrabV2;
use wayland_protocols_misc::zwp_input_method_v2::client::zwp_input_method_manager_v2::ZwpInputMethodManagerV2;
use wayland_protocols_misc::zwp_input_method_v2::client::zwp_input_method_v2::ZwpInputMethodV2;
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1;
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1;

use crate::log::{log_info, log_warn};
use crate::xkb::XkbHandler;
use crate::AppState;

/// Raw `zwp_text_input_v3::ContentHint::HiddenText` bit (`0x40`).
const CONTENT_HINT_HIDDEN_TEXT_BIT: u32 = 0x40;

/// Returns `true` when v2 `content_type` marks a password, PIN, or hidden-text
/// field that MUST bypass IME composition immediately.
///
/// `ContentHint::SensitiveData` alone (e.g. incognito/private tabs) and
/// `ContentPurpose::Terminal` are intentionally NOT blocked.
pub fn is_sensitive_content_v2(
    hint: WEnum<ContentHint>,
    purpose: WEnum<ContentPurpose>,
) -> bool {
    let sensitive_purpose = matches!(
        purpose,
        WEnum::Value(ContentPurpose::Password | ContentPurpose::Pin)
    );
    let hidden_text = match hint {
        WEnum::Value(h) => h.contains(ContentHint::HiddenText),
        WEnum::Unknown(raw) => (raw & CONTENT_HINT_HIDDEN_TEXT_BIT) != 0,
    };
    sensitive_purpose || hidden_text
}

/// Tracks double-buffered `activate`/`deactivate`/`content_type` events before `done`.
#[derive(Debug, Default, Clone, Copy)]
struct PendingState {
    saw_activate: bool,
    saw_deactivate: bool,
    last_is_activate: bool,
    content_type_sensitive: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DoneTransition {
    should_deactivate: bool,
    should_activate: bool,
    next_sensitive: bool,
}

impl PendingState {
    fn activate(&mut self) {
        self.saw_activate = true;
        self.last_is_activate = true;
    }

    fn deactivate(&mut self) {
        self.saw_deactivate = true;
        self.last_is_activate = false;
    }

    fn set_content_type(&mut self, sensitive: bool) {
        self.content_type_sensitive = Some(sensitive);
    }

    /// Resolves state transitions upon `done` and resets pending flags.
    ///
    /// Per `zwp_input_method_v2`, `Deactivate` resets content type back to normal
    /// (`false`) so switching from a password field to a normal input field
    /// immediately restores Hangul even if the next client omits `content_type`.
    fn take(&mut self, currently_active: bool, currently_sensitive: bool) -> DoneTransition {
        let should_deactivate = currently_active && (self.saw_deactivate || self.saw_activate);
        let should_activate = self.saw_activate && self.last_is_activate;
        let next_active = if should_activate {
            true
        } else if should_deactivate {
            false
        } else {
            currently_active
        };

        let next_sensitive = if !next_active {
            false
        } else if should_deactivate || should_activate {
            // New activation defaults to normal unless content_type arrived in the same batch.
            self.content_type_sensitive.unwrap_or(false)
        } else {
            self.content_type_sensitive.unwrap_or(currently_sensitive)
        };

        *self = Self::default();
        DoneTransition {
            should_deactivate,
            should_activate,
            next_sensitive,
        }
    }
}

pub struct V2State {
    im: ZwpInputMethodV2,
    _grab: ZwpInputMethodKeyboardGrabV2,
    vk: ZwpVirtualKeyboardV1,
    pending: PendingState,
    active: bool,
    sensitive_content: bool,
    serial: u32,
    keymap_sent: bool,
    last_preedit: String,
}

impl V2State {
    pub fn new(
        seat: &WlSeat,
        im_manager: &ZwpInputMethodManagerV2,
        vk_manager: &ZwpVirtualKeyboardManagerV1,
        qh: &QueueHandle<AppState>,
    ) -> Self {
        let im = im_manager.get_input_method(seat, qh, ());
        let grab = im.grab_keyboard(qh, ());
        let vk = vk_manager.create_virtual_keyboard(seat, qh, ());

        Self {
            im,
            _grab: grab,
            vk,
            pending: PendingState::default(),
            active: false,
            sensitive_content: false,
            serial: 0,
            keymap_sent: false,
            last_preedit: String::new(),
        }
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn is_sensitive(&self) -> bool {
        self.sensitive_content
    }

    pub fn on_activate(&mut self) {
        self.pending.activate();
    }

    pub fn on_deactivate(&mut self) {
        self.pending.deactivate();
    }

    pub fn on_content_type(&mut self, hint: WEnum<ContentHint>, purpose: WEnum<ContentPurpose>) {
        self.pending
            .set_content_type(is_sensitive_content_v2(hint, purpose));
    }

    /// Applies pending `activate`/`deactivate`/`content_type` transitions and increments
    /// the `done` serial.
    ///
    /// Returns `true` if key repeat must be cancelled (on deactivate or transition
    /// into a password/PIN field).
    pub fn on_done(&mut self, client: &mut InputClient) -> bool {
        self.serial = self.serial.wrapping_add(1);
        let was_sensitive = self.sensitive_content;
        let tr = self.pending.take(self.active, was_sensitive);

        if tr.should_deactivate {
            let _ = client.focus_out();
            self.last_preedit.clear();
            self.active = false;
            self.sensitive_content = false;
            log_info!("v2: done -> deactivate (serial={})", self.serial);
        }

        if tr.should_activate {
            self.last_preedit.clear();
            let _ = client.focus_in();
            self.active = true;
            log_info!("v2: done -> activate (serial={})", self.serial);
        }

        let became_sensitive_in_place =
            self.active && !tr.should_activate && !was_sensitive && tr.next_sensitive;
        self.sensitive_content = tr.next_sensitive;
        if became_sensitive_in_place {
            let flush = client.reset();
            self.apply_response(&flush);
        }

        tr.should_deactivate || became_sensitive_in_place
    }

    /// Duplicates the compositor keymap fd so both `zwp_virtual_keyboard_v1`
    /// and `xkbcommon` receive valid fds without closing each other's descriptor.
    pub fn on_keymap(
        &mut self,
        format: WEnum<KeymapFormat>,
        fd: OwnedFd,
        size: u32,
        xkb: &mut XkbHandler,
    ) {
        if !matches!(format, WEnum::Value(KeymapFormat::XkbV1)) || size == 0 {
            log_warn!("v2: ignoring empty/unsupported keymap (format={format:?}, size={size})");
            return;
        }

        match fd.try_clone() {
            Ok(vk_fd) => {
                self.vk.keymap(u32::from(format), vk_fd.as_fd(), size);
                self.keymap_sent = true;
            }
            Err(err) => {
                log_warn!("v2: failed to clone keymap fd for virtual keyboard: {err}");
            }
        }

        if let Err(err) = xkb.load_keymap_from_fd(fd, size) {
            log_warn!("v2: xkb keymap load failed: {err}");
        }
    }

    /// Applies an atomic `KeyResponse` and commits once with `self.serial`.
    ///
    /// Under v2 double-buffered semantics, a bare `commit` with no state changes
    /// can wipe selected text in Chromium/Firefox, so `commit` is sent ONLY when
    /// `commit_string` or `preedit` actually changed.
    pub fn apply_response(&mut self, resp: &KeyResponse) {
        let has_commit = resp.commit.as_deref().is_some_and(|c| !c.is_empty());
        let preedit_update = resp.preedit.as_deref();

        let preedit_changed = match preedit_update {
            Some(new_p) => new_p != self.last_preedit,
            None => false,
        };

        if !has_commit && !preedit_changed {
            return;
        }

        match preedit_update {
            Some(text) if !text.is_empty() => {
                // v2 cursor_begin / cursor_end are UTF-8 byte offsets.
                self.im
                    .set_preedit_string(text.to_string(), 0, text.len() as i32);
                self.last_preedit.clear();
                self.last_preedit.push_str(text);
            }
            Some(_) => {
                if !self.last_preedit.is_empty() {
                    self.im.set_preedit_string(String::new(), -1, -1);
                    self.last_preedit.clear();
                }
            }
            None => {
                // A commit resets pending preedit in v2, so re-stage any surviving preedit.
                if !self.last_preedit.is_empty() {
                    self.im.set_preedit_string(
                        self.last_preedit.clone(),
                        0,
                        self.last_preedit.len() as i32,
                    );
                }
            }
        }

        if let Some(ref commit) = resp.commit {
            if !commit.is_empty() {
                self.im.commit_string(commit.clone());
            }
        }

        self.im.commit(self.serial);
    }

    /// Clears any locally tracked preedit on the client (used on Fail-Open daemon disconnect).
    pub fn clear_stale_preedit(&mut self) {
        if self.last_preedit.is_empty() {
            return;
        }
        self.im.set_preedit_string(String::new(), -1, -1);
        self.im.commit(self.serial);
        self.last_preedit.clear();
    }

    /// Forwards a bypassed key via `zwp_virtual_keyboard_v1` using the ORIGINAL
    /// Wayland keycode (without `+ 8`).
    pub fn forward_key(&self, time: u32, wayland_keycode: u32, raw_state: u32) {
        if self.keymap_sent {
            self.vk.key(time, wayland_keycode, raw_state);
        }
    }

    pub fn forward_modifiers(
        &self,
        mods_depressed: u32,
        mods_latched: u32,
        mods_locked: u32,
        group: u32,
    ) {
        if self.keymap_sent {
            self.vk
                .modifiers(mods_depressed, mods_latched, mods_locked, group);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitive_content_v2_detects_password_pin_and_hidden_text_only() {
        // Normal, Terminal, and SensitiveData-only allow Hangul.
        assert!(!is_sensitive_content_v2(
            WEnum::Value(ContentHint::None),
            WEnum::Value(ContentPurpose::Normal)
        ));
        assert!(!is_sensitive_content_v2(
            WEnum::Value(ContentHint::SensitiveData),
            WEnum::Value(ContentPurpose::Normal)
        ));
        assert!(!is_sensitive_content_v2(
            WEnum::Value(ContentHint::None),
            WEnum::Value(ContentPurpose::Terminal)
        ));

        // Password, Pin, and HiddenText MUST bypass.
        assert!(is_sensitive_content_v2(
            WEnum::Value(ContentHint::None),
            WEnum::Value(ContentPurpose::Password)
        ));
        assert!(is_sensitive_content_v2(
            WEnum::Value(ContentHint::None),
            WEnum::Value(ContentPurpose::Pin)
        ));
        assert!(is_sensitive_content_v2(
            WEnum::Value(ContentHint::HiddenText | ContentHint::SensitiveData),
            WEnum::Value(ContentPurpose::Normal)
        ));
        assert!(is_sensitive_content_v2(
            WEnum::Unknown(CONTENT_HINT_HIDDEN_TEXT_BIT),
            WEnum::Value(ContentPurpose::Normal)
        ));
    }

    #[test]
    fn pending_state_resets_sensitive_on_deactivate_and_restores_hangul() {
        let mut pending = PendingState::default();

        // 1. Focus password field: Activate + ContentType(Password) + Done
        pending.activate();
        pending.set_content_type(true);
        let tr1 = pending.take(false, false);
        assert_eq!(
            tr1,
            DoneTransition {
                should_deactivate: false,
                should_activate: true,
                next_sensitive: true,
            }
        );

        // 2. Switch directly to normal input field (Deactivate + Activate + Done, no ContentType)
        pending.deactivate();
        pending.activate();
        let tr2 = pending.take(true, true);
        assert_eq!(
            tr2,
            DoneTransition {
                should_deactivate: true,
                should_activate: true,
                next_sensitive: false,
            }
        );

        // 3. Deactivate alone from password field MUST clear sensitive_content
        pending.deactivate();
        let tr3 = pending.take(true, true);
        assert_eq!(
            tr3,
            DoneTransition {
                should_deactivate: true,
                should_activate: false,
                next_sensitive: false,
            }
        );

        // 4. Mid-session ContentType toggle (Normal -> Password -> Normal) without Activate/Deactivate
        pending.set_content_type(true);
        let tr4 = pending.take(true, false);
        assert_eq!(
            tr4,
            DoneTransition {
                should_deactivate: false,
                should_activate: false,
                next_sensitive: true,
            }
        );

        pending.set_content_type(false);
        let tr5 = pending.take(true, true);
        assert_eq!(
            tr5,
            DoneTransition {
                should_deactivate: false,
                should_activate: false,
                next_sensitive: false,
            }
        );

        // 5. Plain active-state Done (e.g. surrounding_text update while holding BackSpace)
        // MUST NOT report should_deactivate so RepeatController is never interrupted.
        let tr6 = pending.take(true, false);
        assert_eq!(
            tr6,
            DoneTransition {
                should_deactivate: false,
                should_activate: false,
                next_sensitive: false,
            }
        );
    }
}
