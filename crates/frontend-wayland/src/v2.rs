//! wlroots/Hyprland/Sway `zwp_input_method_v2` + `zwp_virtual_keyboard_v1` backend.

use std::os::fd::{AsFd, OwnedFd};
use std::time::{Duration, Instant};

use client_sdk::InputClient;
use protocol::KeyResponse;
use wayland_client::protocol::wl_keyboard::KeymapFormat;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{QueueHandle, WEnum};
use wayland_protocols::wp::text_input::zv3::client::zwp_text_input_v3::{
    ChangeCause, ContentHint, ContentPurpose,
};
use wayland_protocols_misc::zwp_input_method_v2::client::zwp_input_method_keyboard_grab_v2::ZwpInputMethodKeyboardGrabV2;
use wayland_protocols_misc::zwp_input_method_v2::client::zwp_input_method_manager_v2::ZwpInputMethodManagerV2;
use wayland_protocols_misc::zwp_input_method_v2::client::zwp_input_method_v2::ZwpInputMethodV2;
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1;
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1;

use crate::log::{log_debug, log_info, log_warn};
use crate::xkb::XkbHandler;
use crate::AppState;

/// Raw `zwp_text_input_v3::ContentHint::HiddenText` bit (`0x40`).
const CONTENT_HINT_HIDDEN_TEXT_BIT: u32 = 0x40;

/// 1-frame (16ms) fallback timeout for deferred identical preedits (`ㄱ + ㄱ`)
/// on clients that do not emit a post-commit `zwp_text_input_v3.commit()` ack.
const DEFERRED_PREEDIT_FALLBACK: Duration = Duration::from_millis(16);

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

/// Tracks double-buffered `activate`/`deactivate`/`content_type`/`text_change_cause`
/// events before `done`.
#[derive(Debug, Default, Clone, Copy)]
struct PendingState {
    saw_activate: bool,
    saw_deactivate: bool,
    last_is_activate: bool,
    content_type_sensitive: Option<bool>,
    other_change_cause: bool,
    saw_surrounding_text: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DoneTransition {
    should_deactivate: bool,
    should_activate: bool,
    next_sensitive: bool,
    other_change_cause: bool,
    saw_surrounding_text: bool,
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

    fn set_text_change_cause(&mut self, other: bool) {
        self.other_change_cause = other;
    }

    fn mark_surrounding_text(&mut self) {
        self.saw_surrounding_text = true;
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

        let other_change_cause = self.other_change_cause;
        let saw_surrounding_text = self.saw_surrounding_text;
        *self = Self::default();
        DoneTransition {
            should_deactivate,
            should_activate,
            next_sensitive,
            other_change_cause,
            saw_surrounding_text,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum V2PreeditOp {
    /// Do not stage `set_preedit_string` (either unchanged or clearing via double-buffered reset).
    None,
    /// Clear client preedit by omitting `set_preedit_string` before `commit(serial)`.
    ///
    /// Per `zwp_input_method_v2`, `set_preedit_string`'s `text` argument is non-nullable,
    /// so passing `""` delivers a non-NULL empty string to GTK4 `gtkimcontextwayland.c`,
    /// which checks `!current_preedit.text` (`NULL`) before emitting `"preedit-end"`.
    /// Omitting `set_preedit_string` resets pending preedit to `NULL` on `commit(serial)`.
    Clear,
    /// Stage non-empty preedit with caret at the end `(byte_len, byte_len)`.
    Set(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct V2CommitPlan {
    commit: Option<String>,
    preedit: V2PreeditOp,
    /// Identical preedit repeat (`ㄱ + ㄱ`) deferred until the client's
    /// `zwp_text_input_v3.commit()` triggers `v2::Event::Done` (or 16ms fallback)
    /// so Chromium's `ZwpTextInputWrapperV3::OnDone` sees two distinct `done()` frames.
    deferred_preedit: Option<String>,
    cancel_deferred: bool,
    next_last_preedit: String,
    should_commit: bool,
}

/// Pure planner translating `(last_preedit, has_deferred, KeyResponse)` into exact
/// `zwp_input_method_v2` requests.
///
/// Under v2 double-buffered semantics:
/// - A bare `commit` with no state changes can wipe selected text in Firefox/Chromium,
///   so `should_commit` is `true` ONLY when `commit_string` or `preedit` actually changed.
/// - Non-empty preedit places `(cursor_begin, cursor_end)` at `(byte_len, byte_len)` so
///   GTK3/Firefox and Qt6/FeatherPad render the caret *after* the composing Hangul syllable
///   instead of before it (`ㄱㄴ|ㄷ`).
/// - Identical preedit repeat (`commit.is_some() && last_preedit == new_preedit`) emits
///   `commit_string + preedit("", 0, 0)` first and defers the identical `new_preedit`
///   until `Event::Done` (serial-matched) or the 16ms fallback timer.
fn plan_v2_response(last_preedit: &str, has_deferred: bool, resp: &KeyResponse) -> V2CommitPlan {
    let commit = resp.commit.as_deref().filter(|c| !c.is_empty());
    let preedit_update = resp.preedit.as_deref();

    if commit.is_none() && preedit_update.is_none() {
        // Benign KeyRelease or lone modifier: do NOT emit a bare commit and do NOT
        // cancel an in-flight deferred identical preedit.
        return V2CommitPlan {
            commit: None,
            preedit: V2PreeditOp::None,
            deferred_preedit: None,
            cancel_deferred: false,
            next_last_preedit: last_preedit.to_string(),
            should_commit: false,
        };
    }

    if let Some(commit_text) = commit {
        match preedit_update {
            Some(new_p) if !new_p.is_empty() => {
                if !last_preedit.is_empty() && last_preedit == new_p {
                    // Identical preedit repeat (e.g. ㄱ + ㄱ): split into two done() frames
                    // so Chromium's ZwpTextInputWrapperV3 does not drop the second ㄱ.
                    return V2CommitPlan {
                        commit: Some(commit_text.to_string()),
                        preedit: V2PreeditOp::Clear,
                        deferred_preedit: Some(new_p.to_string()),
                        cancel_deferred: true,
                        next_last_preedit: String::new(),
                        should_commit: true,
                    };
                }
                return V2CommitPlan {
                    commit: Some(commit_text.to_string()),
                    preedit: V2PreeditOp::Set(new_p.to_string()),
                    deferred_preedit: None,
                    cancel_deferred: true,
                    next_last_preedit: new_p.to_string(),
                    should_commit: true,
                };
            }
            Some(_) => {
                let preedit = if !last_preedit.is_empty() {
                    V2PreeditOp::Clear
                } else {
                    V2PreeditOp::None
                };
                return V2CommitPlan {
                    commit: Some(commit_text.to_string()),
                    preedit,
                    deferred_preedit: None,
                    cancel_deferred: true,
                    next_last_preedit: String::new(),
                    should_commit: true,
                };
            }
            None => {
                // `commit` resets pending preedit in v2, so re-stage any surviving preedit.
                let preedit = if !last_preedit.is_empty() {
                    V2PreeditOp::Set(last_preedit.to_string())
                } else {
                    V2PreeditOp::None
                };
                return V2CommitPlan {
                    commit: Some(commit_text.to_string()),
                    preedit,
                    deferred_preedit: None,
                    cancel_deferred: true,
                    next_last_preedit: last_preedit.to_string(),
                    should_commit: true,
                };
            }
        }
    }

    // `commit` is None and `preedit_update` is Some(new_p).
    let new_p = preedit_update.unwrap_or_default();
    if new_p.is_empty() {
        if !last_preedit.is_empty() {
            V2CommitPlan {
                commit: None,
                preedit: V2PreeditOp::Clear,
                deferred_preedit: None,
                cancel_deferred: true,
                next_last_preedit: String::new(),
                should_commit: true,
            }
        } else {
            // Client preedit is already empty (e.g. cancelled an un-flushed deferred preedit).
            V2CommitPlan {
                commit: None,
                preedit: V2PreeditOp::None,
                deferred_preedit: None,
                cancel_deferred: has_deferred,
                next_last_preedit: String::new(),
                should_commit: false,
            }
        }
    } else if !has_deferred && new_p == last_preedit {
        V2CommitPlan {
            commit: None,
            preedit: V2PreeditOp::None,
            deferred_preedit: None,
            cancel_deferred: false,
            next_last_preedit: last_preedit.to_string(),
            should_commit: false,
        }
    } else {
        V2CommitPlan {
            commit: None,
            preedit: V2PreeditOp::Set(new_p.to_string()),
            deferred_preedit: None,
            cancel_deferred: true,
            next_last_preedit: new_p.to_string(),
            should_commit: true,
        }
    }
}

#[derive(Debug, Clone)]
struct DeferredPreedit {
    text: String,
    deadline: Instant,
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
    deferred_preedit: Option<DeferredPreedit>,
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
            deferred_preedit: None,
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
        let sensitive = is_sensitive_content_v2(hint, purpose);
        log_debug!("v2: content_type hint={hint:?} purpose={purpose:?} sensitive={sensitive}");
        self.pending.set_content_type(sensitive);
    }

    pub fn on_surrounding_text(&mut self, text_len: usize, cursor: u32, anchor: u32) {
        self.pending.mark_surrounding_text();
        if self.sensitive_content {
            log_debug!("v2: surrounding_text [REDACTED]");
        } else {
            log_debug!(
                "v2: surrounding_text bytes={text_len} cursor={cursor} anchor={anchor}"
            );
        }
    }

    pub fn on_text_change_cause(&mut self, cause: WEnum<ChangeCause>) {
        let is_other = matches!(cause, WEnum::Value(ChangeCause::Other));
        log_debug!("v2: text_change_cause cause={cause:?} is_other={is_other}");
        self.pending.set_text_change_cause(is_other);
    }

    /// Returns duration until a deferred identical preedit fallback must fire,
    /// or `None` when idle.
    pub fn deferred_preedit_timeout(&self, now: Instant) -> Option<Duration> {
        self.deferred_preedit
            .as_ref()
            .map(|d| d.deadline.saturating_duration_since(now))
    }

    /// Flushes a deferred identical preedit if its 1-frame fallback deadline elapsed.
    pub fn poll_deferred_preedit(&mut self, now: Instant) {
        let is_due = self
            .deferred_preedit
            .as_ref()
            .is_some_and(|d| now >= d.deadline);
        if !is_due {
            return;
        }
        if let Some(deferred) = self.deferred_preedit.take() {
            if self.active && !self.sensitive_content {
                self.flush_deferred_preedit(deferred, "FallbackTimer");
            }
        }
    }

    /// Applies pending `activate`/`deactivate`/`content_type`/`text_change_cause`
    /// transitions and increments the `done` serial.
    ///
    /// Returns `true` if key repeat must be cancelled (on deactivate or transition
    /// into a password/PIN field).
    pub fn on_done(&mut self, client: &mut InputClient) -> bool {
        self.serial = self.serial.wrapping_add(1);
        let was_sensitive = self.sensitive_content;
        let tr = self.pending.take(self.active, was_sensitive);

        log_debug!(
            "v2: done serial={} active={} deact={} act={} sens={}->{} other_cause={} surr={} deferred={}",
            self.serial,
            self.active,
            tr.should_deactivate,
            tr.should_activate,
            was_sensitive,
            tr.next_sensitive,
            tr.other_change_cause,
            tr.saw_surrounding_text,
            self.deferred_preedit.is_some(),
        );

        if tr.should_deactivate {
            self.deferred_preedit = None;
            let _ = client.focus_out();
            self.last_preedit.clear();
            self.active = false;
            self.sensitive_content = false;
            log_info!("v2: done -> deactivate (serial={})", self.serial);
        }

        if tr.should_activate {
            self.deferred_preedit = None;
            self.last_preedit.clear();
            let _ = client.focus_in();
            self.active = true;
            log_info!("v2: done -> activate (serial={})", self.serial);
        }

        let became_sensitive_in_place =
            self.active && !tr.should_activate && !was_sensitive && tr.next_sensitive;
        self.sensitive_content = tr.next_sensitive;
        if became_sensitive_in_place {
            self.deferred_preedit = None;
            let flush = client.reset();
            self.apply_response(&flush);
            return true;
        }

        // External text/cursor change inside the same focused field (e.g. clicking
        // elsewhere in the editor without deactivate): reset daemon composition and
        // clear any active preedit so stale Hangul does not merge at the new cursor.
        if self.active
            && !tr.should_activate
            && !self.sensitive_content
            && tr.other_change_cause
        {
            if !self.last_preedit.is_empty() || self.deferred_preedit.is_some() {
                log_debug!(
                    "v2: TextChangeCause::Other while composing (last_len={}, deferred={}) -> reset",
                    self.last_preedit.len(),
                    self.deferred_preedit.is_some()
                );
                let had_visible = !self.last_preedit.is_empty();
                self.deferred_preedit = None;
                let _ = client.reset();
                self.last_preedit.clear();
                if had_visible {
                    // Omit `set_preedit_string` so pending preedit resets to NULL on commit,
                    // ensuring GTK4 emits `"preedit-end"`.
                    self.im.commit(self.serial);
                }
            }
            return false;
        }

        // Event-driven ack for deferred identical preedit (`ㄱ + ㄱ`): the client's
        // `zwp_text_input_v3.commit()` bumped `self.serial`, so Transaction 2 now
        // delivers a serial-matched `done #2` in ~1-3ms.
        if self.active && !tr.should_activate && !self.sensitive_content {
            if let Some(deferred) = self.deferred_preedit.take() {
                self.flush_deferred_preedit(deferred, "Done");
            }
        }

        tr.should_deactivate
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

    /// Applies an atomic `KeyResponse` and commits once with `self.serial`
    /// (splitting identical preedit repeats across `Event::Done` for Chromium).
    pub fn apply_response(&mut self, resp: &KeyResponse) {
        let plan = plan_v2_response(&self.last_preedit, self.deferred_preedit.is_some(), resp);

        if plan.cancel_deferred {
            self.deferred_preedit = None;
        }

        if !plan.should_commit {
            self.last_preedit = plan.next_last_preedit;
            return;
        }

        if self.sensitive_content {
            log_debug!("v2: apply serial={} [REDACTED]", self.serial);
        } else {
            log_debug!(
                "v2: apply serial={} commit={:?} preedit={:?} deferred={:?}",
                self.serial,
                plan.commit,
                plan.preedit,
                plan.deferred_preedit,
            );
        }

        if let Some(commit) = plan.commit {
            self.im.commit_string(commit);
        }

        match plan.preedit {
            V2PreeditOp::Set(text) => {
                // v2 cursor_begin / cursor_end are UTF-8 byte offsets; placing both at
                // the end positions the caret *after* the composing Hangul syllable.
                let byte_len = text.len() as i32;
                self.im.set_preedit_string(text, byte_len, byte_len);
            }
            V2PreeditOp::Clear | V2PreeditOp::None => {
                // Omit `set_preedit_string` on Clear so wlroots delivers NULL preedit
                // on `commit(serial)` (required for GTK4 `preedit-end` / selection replace).
            }
        }

        self.im.commit(self.serial);
        self.last_preedit = plan.next_last_preedit;

        if let Some(text) = plan.deferred_preedit {
            self.deferred_preedit = Some(DeferredPreedit {
                text,
                deadline: Instant::now() + DEFERRED_PREEDIT_FALLBACK,
            });
        }
    }

    fn flush_deferred_preedit(&mut self, deferred: DeferredPreedit, trigger: &'static str) {
        let byte_len = deferred.text.len() as i32;
        log_debug!(
            "v2: DeferredPreedit ({trigger}) serial={} text={:?} cursor=({byte_len},{byte_len})",
            self.serial,
            deferred.text,
        );
        self.im
            .set_preedit_string(deferred.text.clone(), byte_len, byte_len);
        self.im.commit(self.serial);
        self.last_preedit = deferred.text;
    }

    /// Clears any locally tracked preedit on the client (used on Fail-Open daemon disconnect).
    pub fn clear_stale_preedit(&mut self) {
        self.deferred_preedit = None;
        if self.last_preedit.is_empty() {
            return;
        }
        // Omit `set_preedit_string` so pending preedit resets to NULL on commit.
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
                other_change_cause: false,
                saw_surrounding_text: false,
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
                other_change_cause: false,
                saw_surrounding_text: false,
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
                other_change_cause: false,
                saw_surrounding_text: false,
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
                other_change_cause: false,
                saw_surrounding_text: false,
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
                other_change_cause: false,
                saw_surrounding_text: false,
            }
        );

        // 5. Plain active-state Done (e.g. surrounding_text update while holding BackSpace)
        // MUST NOT report should_deactivate or other_change_cause.
        pending.mark_surrounding_text();
        let tr6 = pending.take(true, false);
        assert_eq!(
            tr6,
            DoneTransition {
                should_deactivate: false,
                should_activate: false,
                next_sensitive: false,
                other_change_cause: false,
                saw_surrounding_text: true,
            }
        );

        // 6. External cursor move (TextChangeCause::Other) is captured once and cleared after Done.
        pending.set_text_change_cause(true);
        let tr7 = pending.take(true, false);
        assert!(tr7.other_change_cause);
        let tr8 = pending.take(true, false);
        assert!(!tr8.other_change_cause);
    }

    #[test]
    fn plan_v2_response_splits_identical_preedit_repeat_and_keeps_distinct_atomic() {
        // 1. Initial ㄱ: sets preedit "ㄱ" in a single commit.
        let p1 = plan_v2_response(
            "",
            false,
            &KeyResponse {
                handled: true,
                commit: None,
                preedit: Some("ㄱ".into()),
            },
        );
        assert_eq!(
            p1,
            V2CommitPlan {
                commit: None,
                preedit: V2PreeditOp::Set("ㄱ".into()),
                deferred_preedit: None,
                cancel_deferred: true,
                next_last_preedit: "ㄱ".into(),
                should_commit: true,
            }
        );

        // 2. Identical repeat ㄱ + ㄱ: commits "ㄱ" + clears preedit first, defers "ㄱ".
        let p2 = plan_v2_response(
            "ㄱ",
            false,
            &KeyResponse {
                handled: true,
                commit: Some("ㄱ".into()),
                preedit: Some("ㄱ".into()),
            },
        );
        assert_eq!(
            p2,
            V2CommitPlan {
                commit: Some("ㄱ".into()),
                preedit: V2PreeditOp::Clear,
                deferred_preedit: Some("ㄱ".into()),
                cancel_deferred: true,
                next_last_preedit: String::new(),
                should_commit: true,
            }
        );

        // 3. Benign KeyRelease while deferred preedit is pending: MUST NOT cancel or emit commit.
        let p3 = plan_v2_response("", true, &KeyResponse::bypass());
        assert_eq!(
            p3,
            V2CommitPlan {
                commit: None,
                preedit: V2PreeditOp::None,
                deferred_preedit: None,
                cancel_deferred: false,
                next_last_preedit: String::new(),
                should_commit: false,
            }
        );

        // 4. Rapid ㅏ before Done flushes deferred "ㄱ": cancels deferred and sets "가".
        let p4 = plan_v2_response(
            "",
            true,
            &KeyResponse {
                handled: true,
                commit: None,
                preedit: Some("가".into()),
            },
        );
        assert_eq!(
            p4,
            V2CommitPlan {
                commit: None,
                preedit: V2PreeditOp::Set("가".into()),
                deferred_preedit: None,
                cancel_deferred: true,
                next_last_preedit: "가".into(),
                should_commit: true,
            }
        );

        // 5. Distinct syllable transition ㄱ -> ㄴ: single atomic commit + Set("ㄴ"), no deferral.
        let p5 = plan_v2_response(
            "ㄱ",
            false,
            &KeyResponse {
                handled: true,
                commit: Some("ㄱ".into()),
                preedit: Some("ㄴ".into()),
            },
        );
        assert_eq!(
            p5,
            V2CommitPlan {
                commit: Some("ㄱ".into()),
                preedit: V2PreeditOp::Set("ㄴ".into()),
                deferred_preedit: None,
                cancel_deferred: true,
                next_last_preedit: "ㄴ".into(),
                should_commit: true,
            }
        );

        // 6. Space flush (commit "ㄴ", preedit ""): commits "ㄴ" + Clear.
        let p6 = plan_v2_response(
            "ㄴ",
            false,
            &KeyResponse::flush_and_bypass("ㄴ".into()),
        );
        assert_eq!(
            p6,
            V2CommitPlan {
                commit: Some("ㄴ".into()),
                preedit: V2PreeditOp::Clear,
                deferred_preedit: None,
                cancel_deferred: true,
                next_last_preedit: String::new(),
                should_commit: true,
            }
        );

        // 7. BackSpace clearing last jamo before deferred preedit flushed: cancels deferred,
        // no bare commit since client preedit is already empty.
        let p7 = plan_v2_response(
            "",
            true,
            &KeyResponse {
                handled: true,
                commit: None,
                preedit: Some(String::new()),
            },
        );
        assert_eq!(
            p7,
            V2CommitPlan {
                commit: None,
                preedit: V2PreeditOp::None,
                deferred_preedit: None,
                cancel_deferred: true,
                next_last_preedit: String::new(),
                should_commit: false,
            }
        );
    }
}
