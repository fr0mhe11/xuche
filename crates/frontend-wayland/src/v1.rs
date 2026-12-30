//! KDE KWin `zwp_input_method_v1` backend.

use client_sdk::InputClient;
use protocol::KeyResponse;
use wayland_client::protocol::wl_keyboard::{self, WlKeyboard};
use wayland_client::{Proxy, QueueHandle};
use wayland_protocols::wp::input_method::zv1::client::zwp_input_method_context_v1::ZwpInputMethodContextV1;
use wayland_protocols::wp::input_method::zv1::client::zwp_input_method_v1::ZwpInputMethodV1;

use crate::log::log_info;
use crate::AppState;

/// `ZWP_TEXT_INPUT_V1_PREEDIT_STYLE_UNDERLINE` (from `text-input-unstable-v1`).
const PREEDIT_STYLE_UNDERLINE: u32 = 5;

pub struct V1State {
    _im: ZwpInputMethodV1,
    context: Option<ZwpInputMethodContextV1>,
    keyboard: Option<WlKeyboard>,
    serial: u32,
    last_preedit: String,
}

impl V1State {
    pub fn new(im: ZwpInputMethodV1) -> Self {
        Self {
            _im: im,
            context: None,
            keyboard: None,
            serial: 0,
            last_preedit: String::new(),
        }
    }

    pub fn is_active(&self) -> bool {
        self.context.is_some()
    }

    /// Handles `zwp_input_method_v1::Event::Activate`: grabs keyboard and notifies daemon `FocusIn`.
    pub fn on_activate(
        &mut self,
        ctx: ZwpInputMethodContextV1,
        qh: &QueueHandle<AppState>,
        client: &mut InputClient,
    ) {
        self.release_keyboard();
        if let Some(prev) = self.context.take() {
            prev.destroy();
        }

        self.last_preedit.clear();
        let _ = client.focus_in();
        let keyboard = ctx.grab_keyboard(qh, ());

        self.context = Some(ctx);
        self.keyboard = Some(keyboard);
        log_info!("v1: activate (keyboard grabbed, FocusIn sent)");
    }

    /// Handles `zwp_input_method_v1::Event::Deactivate`: flushes daemon preedit and destroys context.
    pub fn on_deactivate(&mut self, ctx: ZwpInputMethodContextV1, client: &mut InputClient) {
        let flush = client.focus_out();
        if let Some(commit) = flush.commit {
            if !commit.is_empty() {
                ctx.commit_string(self.serial, commit);
            }
        }
        self.last_preedit.clear();
        self.release_keyboard();

        if self.context.as_ref() == Some(&ctx) {
            self.context = None;
        }
        ctx.destroy();
        log_info!("v1: deactivate (FocusOut flushed, context destroyed)");
    }

    pub fn on_commit_state(&mut self, serial: u32) {
        self.serial = serial;
    }

    /// Handles `zwp_input_method_context_v1::Event::Reset`.
    ///
    /// The client already cleared/committed its own preedit (e.g. mouse click),
    /// so we only reset daemon state without emitting a duplicate `commit_string`.
    pub fn on_reset(&mut self, client: &mut InputClient) {
        let _ = client.reset();
        self.last_preedit.clear();
    }

    /// Applies an atomic `KeyResponse` using v1 ordering:
    /// `commit_string` first (which clears client preedit), then preedit styling/cursor/string
    /// with UTF-8 byte lengths.
    pub fn apply_response(&mut self, resp: &KeyResponse) {
        let Some(ref ctx) = self.context else {
            return;
        };

        let has_commit = resp.commit.as_deref().is_some_and(|c| !c.is_empty());
        let preedit_update = resp.preedit.as_deref();

        if !has_commit && preedit_update.is_none() {
            return;
        }

        if let Some(ref commit) = resp.commit {
            if !commit.is_empty() {
                ctx.commit_string(self.serial, commit.clone());
            }
        }

        match preedit_update {
            Some(text) if !text.is_empty() => {
                // v1 offsets and lengths are strictly UTF-8 byte lengths.
                let byte_len = text.len();
                ctx.preedit_cursor(byte_len as i32);
                ctx.preedit_styling(0, byte_len as u32, PREEDIT_STYLE_UNDERLINE);
                ctx.preedit_string(self.serial, text.to_string(), text.to_string());
                self.last_preedit.clear();
                self.last_preedit.push_str(text);
            }
            Some(_) => {
                if !self.last_preedit.is_empty() {
                    ctx.preedit_cursor(0);
                    ctx.preedit_string(self.serial, String::new(), String::new());
                    self.last_preedit.clear();
                }
            }
            None => {
                // If commit_string cleared client preedit and we still tracked one, clear local cache.
                if has_commit {
                    self.last_preedit.clear();
                }
            }
        }
    }

    /// Forwards a bypassed key using the ORIGINAL Wayland keycode (without `+ 8`).
    pub fn forward_key(&self, time: u32, wayland_keycode: u32, raw_state: u32) {
        if let Some(ref ctx) = self.context {
            ctx.key(self.serial, time, wayland_keycode, raw_state);
        }
    }

    pub fn forward_modifiers(
        &self,
        mods_depressed: u32,
        mods_latched: u32,
        mods_locked: u32,
        group: u32,
    ) {
        if let Some(ref ctx) = self.context {
            ctx.modifiers(
                self.serial,
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
            );
        }
    }

    fn release_keyboard(&mut self) {
        if let Some(kb) = self.keyboard.take() {
            if kb.version() >= wl_keyboard::REQ_RELEASE_SINCE {
                kb.release();
            }
        }
    }
}
