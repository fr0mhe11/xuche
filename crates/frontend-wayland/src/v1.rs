//! KDE KWin `zwp_input_method_v1` backend.

use protocol::KeyResponse;
use wayland_client::protocol::wl_keyboard::{self, WlKeyboard};
use wayland_client::{Proxy, QueueHandle};
use wayland_protocols::wp::input_method::zv1::client::zwp_input_method_context_v1::ZwpInputMethodContextV1;
use wayland_protocols::wp::input_method::zv1::client::zwp_input_method_v1::ZwpInputMethodV1;

use crate::log::log_info;
use crate::toplevel::ImeClient;
use crate::AppState;

/// `ZWP_TEXT_INPUT_V1_PREEDIT_STYLE_UNDERLINE` (from `text-input-unstable-v1`).
const PREEDIT_STYLE_UNDERLINE: u32 = 5;

/// `ZWP_TEXT_INPUT_V1_CONTENT_HINT_HIDDEN_TEXT` (from `text-input-unstable-v1.xml`).
pub const CONTENT_HINT_HIDDEN_TEXT: u32 = 0x40;

/// `ZWP_TEXT_INPUT_V1_CONTENT_PURPOSE_PASSWORD` (from `text-input-unstable-v1.xml`).
pub const CONTENT_PURPOSE_PASSWORD: u32 = 8;

/// Returns `true` when v1 content type marks a password / hidden-text field
/// that MUST bypass IME composition immediately.
pub const fn is_sensitive_content_v1(hint: u32, purpose: u32) -> bool {
    purpose == CONTENT_PURPOSE_PASSWORD || (hint & CONTENT_HINT_HIDDEN_TEXT) != 0
}

pub struct V1State {
    _im: ZwpInputMethodV1,
    context: Option<ZwpInputMethodContextV1>,
    keyboard: Option<WlKeyboard>,
    serial: u32,
    sensitive_content: bool,
    last_preedit: String,
}

impl V1State {
    pub fn new(im: ZwpInputMethodV1) -> Self {
        Self {
            _im: im,
            context: None,
            keyboard: None,
            serial: 0,
            sensitive_content: false,
            last_preedit: String::new(),
        }
    }

    pub fn is_active(&self) -> bool {
        self.context.is_some()
    }

    pub fn is_sensitive(&self) -> bool {
        self.sensitive_content
    }

    /// Handles `zwp_input_method_v1::Event::Activate`: grabs keyboard and notifies daemon `FocusIn`.
    pub fn on_activate(
        &mut self,
        ctx: ZwpInputMethodContextV1,
        qh: &QueueHandle<AppState>,
        client: &mut impl ImeClient,
    ) {
        self.release_keyboard();
        self.sensitive_content = false;
        self.last_preedit.clear();

        let prev = self.context.take();
        transition_activate(
            prev.is_some(),
            || {
                if let Some(prev) = prev {
                    prev.destroy();
                }
            },
            client,
        );

        let keyboard = ctx.grab_keyboard(qh, ());

        self.context = Some(ctx);
        self.keyboard = Some(keyboard);
        log_info!("v1: activate (keyboard grabbed, FocusIn sent)");
    }

    /// Handles `zwp_input_method_v1::Event::Deactivate`: resets daemon state, clears
    /// password/content-type flag, and destroys context.
    ///
    /// We intentionally do NOT emit `ctx.commit_string` here because `preedit_string`
    /// already supplies the `commit` fallback string (matching `text-input-unstable-v1`
    /// and `reference/kime`), avoiding double-commits on focus loss.
    pub fn on_deactivate(&mut self, ctx: ZwpInputMethodContextV1, client: &mut impl ImeClient) {
        let _ = client.focus_out();
        self.sensitive_content = false;
        self.last_preedit.clear();
        self.release_keyboard();

        if self.context.as_ref() == Some(&ctx) {
            self.context = None;
        }
        ctx.destroy();
        log_info!("v1: deactivate (FocusOut reset, context destroyed)");
    }

    /// Handles `zwp_input_method_context_v1::Event::ContentType`.
    ///
    /// Returns `true` if the field transitioned into a sensitive (password/hidden)
    /// state so the caller cancels any active repeat timer.
    pub fn on_content_type(
        &mut self,
        hint: u32,
        purpose: u32,
        client: &mut impl ImeClient,
    ) -> bool {
        let was_sensitive = self.sensitive_content;
        let now_sensitive = is_sensitive_content_v1(hint, purpose);
        self.sensitive_content = now_sensitive;
        if !was_sensitive && now_sensitive {
            let flush = client.reset();
            self.apply_response(&flush);
            return true;
        }
        false
    }

    pub fn on_commit_state(&mut self, serial: u32) {
        self.serial = serial;
    }

    /// Handles `zwp_input_method_context_v1::Event::Reset`.
    ///
    /// The client already cleared/committed its own preedit (e.g. mouse click),
    /// so we only reset daemon state without emitting a duplicate `commit_string`.
    pub fn on_reset(&mut self, client: &mut impl ImeClient) {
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

    /// Clears any locally tracked preedit on the client (used on Fail-Open daemon disconnect).
    pub fn clear_stale_preedit(&mut self) {
        if self.last_preedit.is_empty() {
            return;
        }
        if let Some(ref ctx) = self.context {
            ctx.preedit_cursor(0);
            ctx.preedit_string(self.serial, String::new(), String::new());
        }
        self.last_preedit.clear();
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

/// Flushes the previous context's daemon composition before destroying it when KWin
/// sends consecutive `Activate` events without an intervening `Deactivate`.
fn transition_activate<F: FnOnce()>(had_prev: bool, destroy_prev: F, client: &mut impl ImeClient) {
    if had_prev {
        let _ = client.focus_out();
        destroy_prev();
    }
    let _ = client.focus_in();
}

#[cfg(test)]
mod tests {
    use super::*;
    use client_sdk::InputClient;
    use protocol::paths::input_socket_path;
    use protocol::{read_ndjson, write_ndjson, InputRequest, InputResponse, ProtocolKind};
    use std::fs;
    use std::io::BufReader;
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc;
    use std::thread;

    #[test]
    fn sensitive_content_v1_detects_password_and_hidden_text_only() {
        // Normal (0), Terminal (12), and SensitiveData-only (0x80) allow Hangul.
        assert!(!is_sensitive_content_v1(0, 0));
        assert!(!is_sensitive_content_v1(0, 12));
        assert!(!is_sensitive_content_v1(0x80, 0));

        // Password purpose (8) and HiddenText hint (0x40, or combined password 0xc0) bypass.
        assert!(is_sensitive_content_v1(0, CONTENT_PURPOSE_PASSWORD));
        assert!(is_sensitive_content_v1(CONTENT_HINT_HIDDEN_TEXT, 0));
        assert!(is_sensitive_content_v1(0xc0, CONTENT_PURPOSE_PASSWORD));
    }

    #[test]
    fn consecutive_activate_without_deactivate_flushes_previous_context_before_focus_in() {
        let dir = std::env::temp_dir().join(format!("xuche-wayland-v1-h2-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");

        let listener = UnixListener::bind(input_socket_path(&dir)).expect("bind mock daemon");
        let (tx, rx) = mpsc::channel::<&'static str>();

        let server = thread::spawn(move || {
            let (mut writer, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(writer.try_clone().expect("clone"));
            while let Some(req) = read_ndjson::<_, InputRequest>(&mut reader).expect("read req") {
                match req {
                    InputRequest::CreateContext { .. } => {
                        tx.send("create").expect("send");
                        write_ndjson(&mut writer, &InputResponse::ContextCreated { id: 1 })
                            .expect("write");
                    }
                    InputRequest::FocusIn { .. } => {
                        tx.send("focus_in").expect("send");
                        write_ndjson(&mut writer, &InputResponse::Ok).expect("write");
                    }
                    InputRequest::FocusOut { .. } => {
                        tx.send("focus_out").expect("send");
                        write_ndjson(
                            &mut writer,
                            &InputResponse::Key(KeyResponse::flush_and_bypass("한".into())),
                        )
                        .expect("write");
                    }
                    InputRequest::DestroyContext { .. } => {
                        write_ndjson(&mut writer, &InputResponse::Ok).expect("write");
                        break;
                    }
                    other => panic!("unexpected request: {other:?}"),
                }
            }
        });

        let mut client = InputClient::with_socket_dir(&dir, ProtocolKind::Wayland);
        client.connect().expect("connect");

        // First Activate (no previous context): only FocusIn, never FocusOut or destroy.
        let mut destroyed = false;
        transition_activate(false, || destroyed = true, &mut client);
        assert!(!destroyed);

        // Consecutive Activate without Deactivate: must FocusOut -> destroy prev -> FocusIn.
        let mut order = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            order.push(ev);
        }
        assert_eq!(order, vec!["create", "focus_in"]);

        let mut destroyed_after_focus_out = false;
        transition_activate(
            true,
            || {
                assert_eq!(rx.recv().expect("focus_out before destroy"), "focus_out");
                destroyed_after_focus_out = true;
            },
            &mut client,
        );
        assert!(destroyed_after_focus_out);
        assert_eq!(rx.recv().expect("focus_in after destroy"), "focus_in");

        drop(client);
        server.join().expect("server thread");
        let _ = fs::remove_dir_all(&dir);
    }
}
