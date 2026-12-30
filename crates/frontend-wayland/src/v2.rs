//! wlroots/Hyprland/Sway `zwp_input_method_v2` + `zwp_virtual_keyboard_v1` backend.

use std::os::fd::{AsFd, OwnedFd};

use client_sdk::InputClient;
use protocol::KeyResponse;
use wayland_client::protocol::wl_keyboard::KeymapFormat;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{QueueHandle, WEnum};
use wayland_protocols_misc::zwp_input_method_v2::client::zwp_input_method_keyboard_grab_v2::ZwpInputMethodKeyboardGrabV2;
use wayland_protocols_misc::zwp_input_method_v2::client::zwp_input_method_manager_v2::ZwpInputMethodManagerV2;
use wayland_protocols_misc::zwp_input_method_v2::client::zwp_input_method_v2::ZwpInputMethodV2;
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1;
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1;

use crate::log::{log_info, log_warn};
use crate::xkb::XkbHandler;
use crate::AppState;

/// Tracks double-buffered `activate`/`deactivate` events before `done`.
#[derive(Debug, Default, Clone, Copy)]
struct PendingActivation {
    saw_activate: bool,
    saw_deactivate: bool,
    last_is_activate: bool,
}

impl PendingActivation {
    fn activate(&mut self) {
        self.saw_activate = true;
        self.last_is_activate = true;
    }

    fn deactivate(&mut self) {
        self.saw_deactivate = true;
        self.last_is_activate = false;
    }

    /// Resolves `(should_deactivate, should_activate)` upon `done` and resets pending flags.
    fn take(&mut self, currently_active: bool) -> (bool, bool) {
        let should_deactivate = currently_active && (self.saw_deactivate || self.saw_activate);
        let should_activate = self.saw_activate && self.last_is_activate;
        *self = Self::default();
        (should_deactivate, should_activate)
    }
}

pub struct V2State {
    im: ZwpInputMethodV2,
    _grab: ZwpInputMethodKeyboardGrabV2,
    vk: ZwpVirtualKeyboardV1,
    pending: PendingActivation,
    active: bool,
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
            pending: PendingActivation::default(),
            active: false,
            serial: 0,
            keymap_sent: false,
            last_preedit: String::new(),
        }
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn on_activate(&mut self) {
        self.pending.activate();
    }

    pub fn on_deactivate(&mut self) {
        self.pending.deactivate();
    }

    /// Applies pending `activate`/`deactivate` transitions and increments the `done` serial.
    /// Returns `true` if the active context was deactivated (so key repeat must be cancelled).
    pub fn on_done(&mut self, client: &mut InputClient) -> bool {
        self.serial = self.serial.wrapping_add(1);
        let (should_deactivate, should_activate) = self.pending.take(self.active);

        if should_deactivate {
            let _ = client.focus_out();
            self.last_preedit.clear();
            self.active = false;
            log_info!("v2: done -> deactivate (serial={})", self.serial);
        }

        if should_activate {
            self.last_preedit.clear();
            let _ = client.focus_in();
            self.active = true;
            log_info!("v2: done -> activate (serial={})", self.serial);
        }

        should_deactivate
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
