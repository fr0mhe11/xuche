//! Spec-compliant XIM 1.0 per-IC synchronous flow-control state machine.
//!
//! In XIM 1.0 (§4.7.17) and `libX11` (`imDefLkup.c`), both `XIM_COMMIT` and
//! server->client `XIM_FORWARD_EVENT` inject events onto `libX11`'s LIFO
//! `XPutBackEvent` stack. To prevent rapid-typing inversions:
//! - Every `XIM_COMMIT` during key processing sets `syncronous = true` (`XimSynFlag`).
//! - Bypassed `KeyPress` `XIM_FORWARD_EVENT` sets `ForwardEventFlag::SYNCHRONOUS`.
//! - Bypassed `KeyRelease` uses `ForwardEventFlag::empty()` (releases never insert text,
//!   and avoids false 100ms stalls in clients that skip `XFilterEvent` on re-injected releases).
//! - `PreeditTracker` is mutated strictly at wire-emission time inside `drain_ready_requests`,
//!   guaranteeing `UnsetFocus`/`ResetIC` can never emit `PreeditDone` for unsent queued preedits.
//! - A per-IC fail-open circuit-breaker downgrades broken clients that never reply to
//!   `XimSynFlag` after 3 consecutive 100ms timeouts.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use protocol::KeyResponse;
use x11rb::protocol::xproto::{KeyPressEvent, KEY_PRESS_EVENT, KEY_RELEASE_EVENT};
use xim::{CommitData, Feedback, ForwardEventFlag, PreeditDrawStatus, Request, XEvent};

use crate::keymap::{PreeditDrawPlan, PreeditTracker};

/// Fail-open deadline for non-standard XIM clients that never answer `XimSynFlag`.
pub const SYNC_REPLY_TIMEOUT: Duration = Duration::from_millis(100);

/// Consecutive timeouts with zero prior `SyncReply` before downgrading a broken IC to async.
const CIRCUIT_BREAKER_THRESHOLD: u8 = 3;

// ISO-2022 UTF-8 escape sequences for X11 COMPOUND_TEXT (identical to `xim-ctext 0.5.1`).
const CTEXT_UTF8_START: &[u8] = &[0x1B, 0x25, 0x47];
const CTEXT_UTF8_END: &[u8] = &[0x1B, 0x25, 0x40];

/// Uniquely identifies an XIM InputContext across multiple X11 client connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct IcKey {
    pub com_win: u32,
    pub input_method_id: u16,
    pub input_context_id: u16,
}

/// Encodes a UTF-8 string into X11 `COMPOUND_TEXT` with UTF-8 escape framing.
pub fn utf8_to_compound_text(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() + CTEXT_UTF8_START.len() + CTEXT_UTF8_END.len());
    out.extend_from_slice(CTEXT_UTF8_START);
    out.extend_from_slice(text.as_bytes());
    out.extend_from_slice(CTEXT_UTF8_END);
    out
}

/// Returns `true` when `xev` is a synthetic `libX11` XIM placeholder (`detail == 0`,
/// e.g. `XIM_COMMIT` lookup event re-entering `XFilterEvent`). Valid X11 hardware
/// keycodes are always in `8..=255`, so `detail == 0` must bypass `daemon` without
/// flushing active Hangul composition (matching `kime`).
pub const fn is_synthetic_xim_placeholder(xev: &KeyPressEvent) -> bool {
    xev.detail == 0
}

/// Returns `true` when `release` is an X11 non-detectable auto-repeat synthetic
/// `KeyRelease` immediately followed by a `KeyPress` with the same `detail` and `time`.
pub const fn is_synthetic_x11_repeat_release(
    release: &KeyPressEvent,
    next: Option<&KeyPressEvent>,
) -> bool {
    if (release.response_type & 0x7f) != KEY_RELEASE_EVENT {
        return false;
    }
    match next {
        Some(press) => {
            (press.response_type & 0x7f) == KEY_PRESS_EVENT
                && press.detail == release.detail
                && press.time == release.time
        }
        None => false,
    }
}

/// Converts an `x11rb` `KeyPressEvent` / `KeyReleaseEvent` into `xim::XEvent`.
pub fn key_event_to_xim(xev: &KeyPressEvent) -> XEvent {
    XEvent {
        response_type: xev.response_type,
        detail: xev.detail,
        sequence: xev.sequence,
        time: xev.time,
        root: xev.root,
        event: xev.event,
        child: xev.child,
        root_x: xev.root_x,
        root_y: xev.root_y,
        event_x: xev.event_x,
        event_y: xev.event_y,
        state: xev.state.into(),
        same_screen: xev.same_screen,
    }
}

/// Expands a wire-time `PreeditDrawPlan` into XIM wire requests.
pub fn expand_preedit_plan(
    input_method_id: u16,
    input_context_id: u16,
    plan: &PreeditDrawPlan,
) -> Vec<Request> {
    let mut reqs = Vec::with_capacity(3);

    if plan.send_start {
        reqs.push(Request::PreeditStart {
            input_method_id,
            input_context_id,
        });
    }

    let chg_first = i32::try_from(plan.chg_first).unwrap_or(i32::MAX);
    let chg_length = i32::try_from(plan.chg_length).unwrap_or(i32::MAX);

    if plan.text.is_empty() {
        reqs.push(Request::PreeditDraw {
            input_method_id,
            input_context_id,
            chg_first,
            chg_length,
            caret: 0,
            preedit_string: Vec::new(),
            feedbacks: Vec::new(),
            status: PreeditDrawStatus::NO_FEEDBACK | PreeditDrawStatus::NO_STRING,
        });
    } else {
        let caret = i32::try_from(plan.caret).unwrap_or(i32::MAX);
        reqs.push(Request::PreeditDraw {
            input_method_id,
            input_context_id,
            chg_first,
            chg_length,
            caret,
            preedit_string: utf8_to_compound_text(&plan.text),
            feedbacks: vec![Feedback::UNDERLINE; plan.feedback_len as usize],
            status: PreeditDrawStatus::empty(),
        });
    }

    if plan.send_done {
        reqs.push(Request::PreeditDone {
            input_method_id,
            input_context_id,
        });
    }

    reqs
}

/// Ordered outbound operations queued for an InputContext.
///
/// `SetPreedit` carries the target text (rather than a pre-baked `PreeditDrawPlan`)
/// so `PreeditTracker` only advances when the op is actually emitted to the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutboundOp {
    SetPreedit(String),
    Commit { text: String, synchronous: bool },
    Forward { xev: XEvent, synchronous: bool },
}

/// Pure per-IC XIM 1.0 synchronous flow-control state machine + wire preedit tracker.
#[derive(Debug)]
pub struct IcSyncMachine {
    preedit: PreeditTracker,
    sync_enabled: bool,
    ever_received_sync_reply: bool,
    consecutive_timeouts: u8,
    sync_sent_at: Option<Instant>,
    outbound: VecDeque<OutboundOp>,
    inbound: VecDeque<KeyPressEvent>,
}

impl IcSyncMachine {
    pub const fn new(supports_callbacks: bool, sync_enabled: bool) -> Self {
        Self {
            preedit: PreeditTracker::new(supports_callbacks),
            sync_enabled,
            ever_received_sync_reply: false,
            consecutive_timeouts: 0,
            sync_sent_at: None,
            outbound: VecDeque::new(),
            inbound: VecDeque::new(),
        }
    }

    pub const fn supports_callbacks(&self) -> bool {
        self.preedit.supports_callbacks()
    }

    pub const fn has_active_preedit(&self) -> bool {
        self.preedit.is_active()
    }

    pub fn is_waiting_sync(&self) -> bool {
        self.sync_sent_at.is_some()
    }

    pub fn disable_preedit_callbacks(&mut self) {
        self.preedit.disable_callbacks();
    }

    pub fn push_inbound(&mut self, xev: KeyPressEvent) {
        self.inbound.push_back(xev);
    }

    pub fn pop_inbound(&mut self) -> Option<KeyPressEvent> {
        self.inbound.pop_front()
    }

    pub fn peek_inbound(&self) -> Option<&KeyPressEvent> {
        self.inbound.front()
    }

    pub fn has_inbound(&self) -> bool {
        !self.inbound.is_empty()
    }

    /// Enqueues ordered wire operations for an active key event (`ForwardEvent`).
    ///
    /// Preedit clears/updates are NOT applied to `PreeditTracker` until emitted on the wire.
    pub fn enqueue_key_response(
        &mut self,
        resp: &KeyResponse,
        bypass_xev: Option<XEvent>,
        force_clear_preedit: bool,
    ) {
        self.enqueue_preedit_and_commit(resp, self.sync_enabled, force_clear_preedit);

        if let Some(xev) = bypass_xev {
            // KeyRelease never inserts text into widgets, and some X11 clients skip
            // XFilterEvent on re-injected KeyRelease; keep KeyRelease async to avoid
            // spurious 100ms stalls while preserving strict KeyPress ordering.
            let is_release = (xev.response_type & 0x7f) == KEY_RELEASE_EVENT;
            self.outbound.push_back(OutboundOp::Forward {
                xev,
                synchronous: self.sync_enabled && !is_release,
            });
        }
    }

    /// Enqueues an asynchronous flush on focus loss (`UnsetIcFocus`), never arming a
    /// sync barrier so an unfocused widget does not stall waiting for `XIM_SYNC_REPLY`.
    pub fn enqueue_focus_out_flush(&mut self, resp: &KeyResponse, force_clear_preedit: bool) {
        self.enqueue_preedit_and_commit(resp, false, force_clear_preedit);
    }

    fn enqueue_preedit_and_commit(
        &mut self,
        resp: &KeyResponse,
        sync_commit: bool,
        force_clear_preedit: bool,
    ) {
        let commit_text = resp.commit.as_deref().filter(|s| !s.is_empty());

        if let Some(text) = commit_text {
            if sync_commit {
                // With an active `XIM_SYNC_REPLY` barrier, emit `XIM_COMMIT` *before*
                // updating or clearing wire preedit (matching fcitx5 On-The-Spot and
                // frontend-ibus): keeps GTK3/Firefox `IsComposingOn=true` so Firefox
                // performs an atomic composition commit instead of leaving
                // `mCompositionStart` stale.
                self.outbound.push_back(OutboundOp::Commit {
                    text: text.to_string(),
                    synchronous: true,
                });
                if self.preedit.supports_callbacks() {
                    // Non-empty replaces active preedit in-place (no PreeditDone/Start);
                    // empty (or None when wire preedit is active) clears via PreeditDraw("") + PreeditDone.
                    let next_preedit = resp.preedit.as_deref().unwrap_or("");
                    self.outbound
                        .push_back(OutboundOp::SetPreedit(next_preedit.to_string()));
                }
            } else {
                // Without a sync barrier (`UnsetIcFocus`, `XUCHE_XIM_SYNC=0`, or after
                // circuit-breaker downgrade), clear wire preedit *before* committing
                // (matching kime): sending an async `XIM_COMMIT` first causes libX11's
                // `XPutBackEvent` to commit the text while GTK3 `im-xim` still renders
                // the underlined preedit until refocus.
                if self.preedit.supports_callbacks() {
                    self.outbound
                        .push_back(OutboundOp::SetPreedit(String::new()));
                }
                self.outbound.push_back(OutboundOp::Commit {
                    text: text.to_string(),
                    synchronous: false,
                });
                if self.preedit.supports_callbacks() {
                    if let Some(preedit) = resp.preedit.as_deref().filter(|s| !s.is_empty()) {
                        self.outbound
                            .push_back(OutboundOp::SetPreedit(preedit.to_string()));
                    }
                }
            }
        } else if self.preedit.supports_callbacks() {
            if let Some(preedit) = resp.preedit.as_deref() {
                self.outbound
                    .push_back(OutboundOp::SetPreedit(preedit.to_string()));
            } else if force_clear_preedit && self.preedit.is_active() {
                self.outbound
                    .push_back(OutboundOp::SetPreedit(String::new()));
            }
        }
    }

    /// Drains ready outbound wire requests, advancing `PreeditTracker` strictly at
    /// wire-emission time and pausing after any synchronous barrier.
    pub fn drain_ready_requests(
        &mut self,
        input_method_id: u16,
        input_context_id: u16,
        now: Instant,
    ) -> Vec<Request> {
        let mut reqs = Vec::new();

        while self.sync_sent_at.is_none() {
            let Some(op) = self.outbound.pop_front() else {
                break;
            };
            match op {
                OutboundOp::SetPreedit(text) => {
                    if let Some(plan) = self.preedit.plan_text(&text) {
                        reqs.extend(expand_preedit_plan(
                            input_method_id,
                            input_context_id,
                            &plan,
                        ));
                    }
                }
                OutboundOp::Commit { text, synchronous } => {
                    reqs.push(Request::Commit {
                        input_method_id,
                        input_context_id,
                        data: CommitData::Chars {
                            commited: utf8_to_compound_text(&text),
                            syncronous: synchronous,
                        },
                    });
                    if synchronous {
                        self.sync_sent_at = Some(now);
                        break;
                    }
                }
                OutboundOp::Forward { xev, synchronous } => {
                    let flag = if synchronous {
                        ForwardEventFlag::SYNCHRONOUS
                    } else {
                        ForwardEventFlag::empty()
                    };
                    reqs.push(Request::ForwardEvent {
                        input_method_id,
                        input_context_id,
                        serial_number: 0,
                        flag,
                        xev,
                    });
                    if synchronous {
                        self.sync_sent_at = Some(now);
                        break;
                    }
                }
            }
        }

        reqs
    }

    /// Clears wire-active preedit immediately (used on `ResetIC`), returning the wire
    /// clear requests only if a preedit was actually emitted to the client.
    pub fn reset_wire_preedit(
        &mut self,
        input_method_id: u16,
        input_context_id: u16,
    ) -> Vec<Request> {
        match self.preedit.reset() {
            Some(plan) => expand_preedit_plan(input_method_id, input_context_id, &plan),
            None => Vec::new(),
        }
    }

    /// Records a real `XIM_SYNC_REPLY` from the client and clears the sync barrier.
    pub fn on_sync_reply(&mut self) -> bool {
        self.ever_received_sync_reply = true;
        self.consecutive_timeouts = 0;
        self.sync_sent_at.take().is_some()
    }

    /// Unblocks an in-flight sync barrier if the client replied with `XIM_ERROR`.
    pub fn on_xim_error(&mut self) -> bool {
        self.sync_sent_at.take().is_some()
    }

    /// Handles a 100ms fail-open timeout; returns `true` if the circuit-breaker
    /// downgraded this IC to async mode after repeated non-responses.
    pub fn on_sync_timeout(&mut self) -> bool {
        self.sync_sent_at = None;
        self.consecutive_timeouts = self.consecutive_timeouts.saturating_add(1);
        if !self.ever_received_sync_reply
            && self.sync_enabled
            && self.consecutive_timeouts >= CIRCUIT_BREAKER_THRESHOLD
        {
            self.sync_enabled = false;
            return true;
        }
        false
    }

    /// Drops queued inbound/outbound operations and resets sync wait without touching
    /// the accurately tracked wire-emitted `PreeditTracker` state.
    pub fn clear_queues(&mut self) {
        self.sync_sent_at = None;
        self.outbound.clear();
        self.inbound.clear();
    }

    pub fn is_expired(&self, now: Instant) -> bool {
        self.sync_sent_at
            .is_some_and(|sent_at| now.saturating_duration_since(sent_at) >= SYNC_REPLY_TIMEOUT)
    }

    pub fn remaining_timeout_ms(&self, now: Instant) -> Option<libc::c_int> {
        let sent_at = self.sync_sent_at?;
        let rem = SYNC_REPLY_TIMEOUT.saturating_sub(now.saturating_duration_since(sent_at));
        if rem.is_zero() {
            Some(0)
        } else {
            Some(rem.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as libc::c_int)
        }
    }
}

#[cfg(test)]
mod tests {
    use x11rb::protocol::xproto::{KeyButMask, KEY_PRESS_EVENT, KEY_RELEASE_EVENT};

    use super::*;

    fn sample_key_event(response_type: u8, detail: u8) -> KeyPressEvent {
        KeyPressEvent {
            response_type,
            detail,
            sequence: 11,
            time: 5000,
            root: 1,
            event: 2,
            child: 0,
            root_x: 10,
            root_y: 20,
            event_x: 5,
            event_y: 6,
            state: KeyButMask::default(),
            same_screen: true,
        }
    }

    #[test]
    fn rapid_ga_plus_na_plus_space_enforces_strict_sync_barriers() {
        let mut sm = IcSyncMachine::new(true, true);
        let t0 = Instant::now();

        sm.enqueue_key_response(
            &KeyResponse {
                handled: true,
                commit: None,
                preedit: Some("가".into()),
            },
            None,
            false,
        );
        assert_eq!(sm.drain_ready_requests(1, 1, t0).len(), 2); // Start + Draw("가")

        sm.enqueue_key_response(
            &KeyResponse {
                handled: true,
                commit: None,
                preedit: Some("간".into()),
            },
            None,
            false,
        );
        assert_eq!(sm.drain_ready_requests(1, 1, t0).len(), 1); // Draw("간")

        // 도깨비불: commit("가", sync=true) emits FIRST while wire preedit is still active
        // (matching fcitx5 On-The-Spot so Firefox commits atomically with IsComposingOn=true),
        // pausing BEFORE emitting the in-place follow-up PreeditDraw("나").
        sm.enqueue_key_response(
            &KeyResponse {
                handled: true,
                commit: Some("가".into()),
                preedit: Some("나".into()),
            },
            None,
            false,
        );
        let k_reqs = sm.drain_ready_requests(1, 1, t0);
        assert_eq!(k_reqs.len(), 1); // Commit("가", sync=true) only — no premature PreeditDone!
        assert_eq!(
            k_reqs[0],
            Request::Commit {
                input_method_id: 1,
                input_context_id: 1,
                data: CommitData::Chars {
                    commited: utf8_to_compound_text("가"),
                    syncronous: true,
                },
            }
        );
        assert!(sm.is_waiting_sync());
        // Wire preedit remains open on the client until follow-up Draw/Done is emitted.
        assert!(sm.has_active_preedit());

        // Rapid Space arrives before SyncReply #1 -> queued in inbound.
        let space_ev = sample_key_event(KEY_PRESS_EVENT, 65);
        sm.push_inbound(space_ev);
        assert!(sm.drain_ready_requests(1, 1, t0).is_empty());

        // SyncReply #1 -> drains single in-place PreeditDraw("나") (NO PreeditStart/PreeditDone)!
        assert!(sm.on_sync_reply());
        let after_sync1 = sm.drain_ready_requests(1, 1, t0);
        assert_eq!(after_sync1.len(), 1);
        assert_eq!(
            after_sync1[0],
            Request::PreeditDraw {
                input_method_id: 1,
                input_context_id: 1,
                chg_first: 0,
                chg_length: 1,
                caret: 1,
                preedit_string: utf8_to_compound_text("나"),
                feedbacks: vec![Feedback::UNDERLINE],
                status: PreeditDrawStatus::empty(),
            }
        );
        assert!(sm.has_active_preedit());

        // Pop Space -> commit("나", sync=true) emits FIRST while preedit is active,
        // holding PreeditDraw("") + PreeditDone + ForwardEvent(Space) behind SyncReply #2.
        let popped = sm.pop_inbound().expect("Space queued");
        sm.enqueue_key_response(
            &KeyResponse {
                handled: false,
                commit: Some("나".into()),
                preedit: Some(String::new()),
            },
            Some(key_event_to_xim(&popped)),
            false,
        );
        let space_commit = sm.drain_ready_requests(1, 1, t0);
        assert_eq!(space_commit.len(), 1);
        assert_eq!(
            space_commit[0],
            Request::Commit {
                input_method_id: 1,
                input_context_id: 1,
                data: CommitData::Chars {
                    commited: utf8_to_compound_text("나"),
                    syncronous: true,
                },
            }
        );
        assert!(sm.is_waiting_sync());
        assert!(sm.has_active_preedit());

        // SyncReply #2 -> closes wire preedit (PreeditDraw("") + PreeditDone) and then
        // forwards Space synchronously.
        assert!(sm.on_sync_reply());
        let after_sync2 = sm.drain_ready_requests(1, 1, t0);
        assert_eq!(after_sync2.len(), 3);
        assert!(matches!(
            after_sync2[0],
            Request::PreeditDraw {
                chg_length: 1,
                caret: 0,
                ..
            }
        ));
        assert!(matches!(after_sync2[1], Request::PreeditDone { .. }));
        assert_eq!(
            after_sync2[2],
            Request::ForwardEvent {
                input_method_id: 1,
                input_context_id: 1,
                serial_number: 0,
                flag: ForwardEventFlag::SYNCHRONOUS,
                xev: key_event_to_xim(&space_ev),
            }
        );
        assert!(!sm.has_active_preedit());
        assert!(sm.is_waiting_sync());

        assert!(sm.on_sync_reply());
        assert!(!sm.is_waiting_sync());
    }

    #[test]
    fn unset_focus_while_preedit_queued_tracks_exact_wire_state() {
        let mut sm = IcSyncMachine::new(true, true);
        let t0 = Instant::now();

        // Case 1: Unsent SetPreedit queued behind a ForwardEvent(sync=true) barrier
        // must NOT cause reset_wire_preedit to emit a spurious PreeditDone.
        let key_ev = sample_key_event(KEY_PRESS_EVENT, 38);
        sm.enqueue_key_response(
            &KeyResponse::bypass(),
            Some(key_event_to_xim(&key_ev)),
            false,
        );
        let _ = sm.drain_ready_requests(1, 1, t0);
        assert!(sm.is_waiting_sync());
        assert!(!sm.has_active_preedit());

        sm.enqueue_key_response(
            &KeyResponse {
                handled: true,
                commit: None,
                preedit: Some("가".into()),
            },
            None,
            false,
        );
        sm.clear_queues();
        assert!(!sm.has_active_preedit());
        assert!(sm.reset_wire_preedit(1, 1).is_empty());

        // Case 2: During 도깨비불 Commit("가", sync=true), wire preedit "간" is STILL open
        // on the client; UnsetFocus/ResetIC drops unsent "나" and closes the open wire
        // preedit exactly once (no ghost preedit, no double PreeditDone).
        sm.enqueue_key_response(
            &KeyResponse {
                handled: true,
                commit: None,
                preedit: Some("간".into()),
            },
            None,
            false,
        );
        let _ = sm.drain_ready_requests(1, 1, t0);
        assert!(sm.has_active_preedit());

        sm.enqueue_key_response(
            &KeyResponse {
                handled: true,
                commit: Some("가".into()),
                preedit: Some("나".into()),
            },
            None,
            false,
        );
        let _ = sm.drain_ready_requests(1, 1, t0);
        assert!(sm.has_active_preedit());

        sm.clear_queues();
        let clear_reqs = sm.reset_wire_preedit(1, 1);
        assert_eq!(clear_reqs.len(), 2);
        assert!(matches!(
            clear_reqs[0],
            Request::PreeditDraw {
                chg_length: 1,
                caret: 0,
                ..
            }
        ));
        assert!(matches!(clear_reqs[1], Request::PreeditDone { .. }));
        assert!(!sm.has_active_preedit());
        assert!(sm.reset_wire_preedit(1, 1).is_empty());
    }

    #[test]
    fn identical_commit_and_preedit_replaces_in_place_and_idle_commit_skips_preedit() {
        let mut sm = IcSyncMachine::new(true, true);
        let t0 = Instant::now();

        // Commit when no wire preedit is active emits only Commit (no spurious PreeditDone).
        sm.enqueue_key_response(
            &KeyResponse {
                handled: true,
                commit: Some("ㄱ".into()),
                preedit: None,
            },
            None,
            false,
        );
        let idle_commit = sm.drain_ready_requests(1, 1, t0);
        assert_eq!(idle_commit.len(), 1);
        assert!(matches!(idle_commit[0], Request::Commit { .. }));
        assert!(sm.on_sync_reply());
        assert!(sm.drain_ready_requests(1, 1, t0).is_empty());
        assert!(!sm.has_active_preedit());

        // Start preedit "ㄱ", then type second "ㄱ" (commit="ㄱ", preedit="ㄱ"):
        // Commit first, then single in-place PreeditDraw("ㄱ") without PreeditDone/Start.
        sm.enqueue_key_response(
            &KeyResponse {
                handled: true,
                commit: None,
                preedit: Some("ㄱ".into()),
            },
            None,
            false,
        );
        assert_eq!(sm.drain_ready_requests(1, 1, t0).len(), 2); // Start + Draw("ㄱ")

        sm.enqueue_key_response(
            &KeyResponse {
                handled: true,
                commit: Some("ㄱ".into()),
                preedit: Some("ㄱ".into()),
            },
            None,
            false,
        );
        let commit_reqs = sm.drain_ready_requests(1, 1, t0);
        assert_eq!(commit_reqs.len(), 1);
        assert!(matches!(commit_reqs[0], Request::Commit { .. }));
        assert!(sm.on_sync_reply());

        let redraw_reqs = sm.drain_ready_requests(1, 1, t0);
        assert_eq!(redraw_reqs.len(), 1);
        assert_eq!(
            redraw_reqs[0],
            Request::PreeditDraw {
                input_method_id: 1,
                input_context_id: 1,
                chg_first: 0,
                chg_length: 1,
                caret: 1,
                preedit_string: utf8_to_compound_text("ㄱ"),
                feedbacks: vec![Feedback::UNDERLINE],
                status: PreeditDrawStatus::empty(),
            }
        );
    }

    #[test]
    fn key_release_is_forwarded_asynchronously_while_key_press_is_synchronous() {
        let mut sm = IcSyncMachine::new(true, true);
        let t0 = Instant::now();

        let rel = sample_key_event(KEY_RELEASE_EVENT, 65);
        sm.enqueue_key_response(&KeyResponse::bypass(), Some(key_event_to_xim(&rel)), false);
        let reqs = sm.drain_ready_requests(1, 1, t0);
        assert_eq!(
            reqs,
            vec![Request::ForwardEvent {
                input_method_id: 1,
                input_context_id: 1,
                serial_number: 0,
                flag: ForwardEventFlag::empty(),
                xev: key_event_to_xim(&rel),
            }]
        );
        assert!(!sm.is_waiting_sync());
    }

    #[test]
    fn circuit_breaker_downgrades_broken_client_after_three_timeouts_with_no_reply() {
        let mut sm = IcSyncMachine::new(true, true);
        let t0 = Instant::now();

        for attempt in 1..=3 {
            sm.enqueue_key_response(
                &KeyResponse::bypass(),
                Some(key_event_to_xim(&sample_key_event(KEY_PRESS_EVENT, 38))),
                false,
            );
            let reqs = sm.drain_ready_requests(1, 1, t0);
            assert!(matches!(
                reqs[0],
                Request::ForwardEvent {
                    flag: ForwardEventFlag::SYNCHRONOUS,
                    ..
                }
            ));
            let downgraded = sm.on_sync_timeout();
            assert_eq!(downgraded, attempt == 3);
        }

        // Subsequent events on this broken IC no longer stall for 100ms.
        sm.enqueue_key_response(
            &KeyResponse::bypass(),
            Some(key_event_to_xim(&sample_key_event(KEY_PRESS_EVENT, 38))),
            false,
        );
        let reqs = sm.drain_ready_requests(1, 1, t0);
        assert!(matches!(
            reqs[0],
            Request::ForwardEvent { flag, .. } if flag.is_empty()
        ));
        assert!(!sm.is_waiting_sync());
    }

    #[test]
    fn fail_open_disconnect_clears_stale_active_preedit_before_bypass_forward() {
        let mut sm = IcSyncMachine::new(true, true);
        let t0 = Instant::now();

        sm.enqueue_key_response(
            &KeyResponse {
                handled: true,
                commit: None,
                preedit: Some("한".into()),
            },
            None,
            false,
        );
        let _ = sm.drain_ready_requests(1, 1, t0);
        assert!(sm.has_active_preedit());

        // Daemon crashed: bypass response with force_clear_preedit = true clears "한" first.
        let ev = sample_key_event(KEY_PRESS_EVENT, 38);
        sm.enqueue_key_response(&KeyResponse::bypass(), Some(key_event_to_xim(&ev)), true);
        let reqs = sm.drain_ready_requests(1, 1, t0);
        assert_eq!(reqs.len(), 3);
        assert!(matches!(reqs[0], Request::PreeditDraw { .. }));
        assert!(matches!(reqs[1], Request::PreeditDone { .. }));
        assert!(matches!(reqs[2], Request::ForwardEvent { .. }));
        assert!(!sm.has_active_preedit());
    }

    #[test]
    fn compound_text_encoding_matches_iso2022_utf8_framing() {
        let encoded = utf8_to_compound_text("가나");
        let mut expected = Vec::new();
        expected.extend_from_slice(b"\x1b%G");
        expected.extend_from_slice("가나".as_bytes());
        expected.extend_from_slice(b"\x1b%@");
        assert_eq!(encoded, expected);
    }

    #[test]
    fn xim_error_unblocks_sync_and_preedit_rejection_falls_back_to_commit_only() {
        let mut sm = IcSyncMachine::new(true, true);
        let t0 = Instant::now();

        sm.enqueue_key_response(
            &KeyResponse {
                handled: true,
                commit: Some("가".into()),
                preedit: Some("나".into()),
            },
            None,
            false,
        );
        let _ = sm.drain_ready_requests(1, 1, t0);
        assert!(sm.is_waiting_sync());

        // Client replies with XIM_ERROR -> immediately unblocks sync wait.
        assert!(sm.on_xim_error());
        assert!(!sm.is_waiting_sync());

        // Client rejects PreeditStart (return_value == 0) -> commit-only fallback.
        sm.disable_preedit_callbacks();
        assert!(!sm.supports_callbacks());
        // Queued SetPreedit("나") becomes a no-op once callbacks are disabled.
        assert!(sm.drain_ready_requests(1, 1, t0).is_empty());

        sm.enqueue_key_response(
            &KeyResponse {
                handled: true,
                commit: Some("다".into()),
                preedit: Some("라".into()),
            },
            None,
            false,
        );
        let reqs = sm.drain_ready_requests(1, 1, t0);
        assert_eq!(reqs.len(), 1);
        assert!(matches!(reqs[0], Request::Commit { .. }));
    }

    #[test]
    fn synthetic_x11_repeat_release_matches_same_detail_and_time_only() {
        let mut rel = sample_key_event(KEY_RELEASE_EVENT, 65);
        rel.time = 1400;
        let mut press_same = sample_key_event(KEY_PRESS_EVENT, 65);
        press_same.time = 1400;
        let mut press_later = sample_key_event(KEY_PRESS_EVENT, 65);
        press_later.time = 1401;
        let mut press_other = sample_key_event(KEY_PRESS_EVENT, 38);
        press_other.time = 1400;

        assert!(is_synthetic_x11_repeat_release(&rel, Some(&press_same)));
        assert!(!is_synthetic_x11_repeat_release(&rel, Some(&press_later)));
        assert!(!is_synthetic_x11_repeat_release(&rel, Some(&press_other)));
        assert!(!is_synthetic_x11_repeat_release(&rel, None));
        assert!(!is_synthetic_x11_repeat_release(
            &press_same,
            Some(&press_same)
        ));
    }

    #[test]
    fn unset_focus_flush_clears_preedit_before_async_commit() {
        let mut sm = IcSyncMachine::new(true, true);
        let t0 = Instant::now();

        sm.enqueue_key_response(
            &KeyResponse {
                handled: true,
                commit: None,
                preedit: Some("ㅂ".into()),
            },
            None,
            false,
        );
        let _ = sm.drain_ready_requests(1, 1, t0);
        assert!(sm.has_active_preedit());

        // FocusOut flush must clear preedit BEFORE committing so GTK3 `im-xim` never
        // shows duplicated `ㅂ ㅂ_` while unfocused.
        sm.enqueue_focus_out_flush(
            &KeyResponse {
                handled: false,
                commit: Some("ㅂ".into()),
                preedit: Some(String::new()),
            },
            false,
        );
        let reqs = sm.drain_ready_requests(1, 1, t0);
        assert_eq!(reqs.len(), 3);
        assert!(matches!(
            reqs[0],
            Request::PreeditDraw {
                chg_length: 1,
                caret: 0,
                ..
            }
        ));
        assert!(matches!(reqs[1], Request::PreeditDone { .. }));
        assert_eq!(
            reqs[2],
            Request::Commit {
                input_method_id: 1,
                input_context_id: 1,
                data: CommitData::Chars {
                    commited: utf8_to_compound_text("ㅂ"),
                    syncronous: false,
                },
            }
        );
        assert!(!sm.has_active_preedit());
        assert!(!sm.is_waiting_sync());
    }

    #[test]
    fn async_mode_key_commit_clears_preedit_before_commit_without_sync_barrier() {
        let mut sm = IcSyncMachine::new(true, false);
        let t0 = Instant::now();

        sm.enqueue_key_response(
            &KeyResponse {
                handled: true,
                commit: None,
                preedit: Some("간".into()),
            },
            None,
            false,
        );
        let _ = sm.drain_ready_requests(1, 1, t0);
        assert!(sm.has_active_preedit());

        // When sync mode is disabled (`XUCHE_XIM_SYNC=0` or circuit-breaker downgrade),
        // there is no `XIM_SYNC_REPLY` barrier, so preedit clears BEFORE async Commit
        // and any follow-up preedit opens cleanly afterward.
        sm.enqueue_key_response(
            &KeyResponse {
                handled: true,
                commit: Some("가".into()),
                preedit: Some("나".into()),
            },
            None,
            false,
        );
        let reqs = sm.drain_ready_requests(1, 1, t0);
        assert_eq!(reqs.len(), 5);
        assert!(matches!(
            reqs[0],
            Request::PreeditDraw {
                chg_length: 1,
                caret: 0,
                ..
            }
        ));
        assert!(matches!(reqs[1], Request::PreeditDone { .. }));
        assert_eq!(
            reqs[2],
            Request::Commit {
                input_method_id: 1,
                input_context_id: 1,
                data: CommitData::Chars {
                    commited: utf8_to_compound_text("가"),
                    syncronous: false,
                },
            }
        );
        assert!(matches!(reqs[3], Request::PreeditStart { .. }));
        assert!(matches!(reqs[4], Request::PreeditDraw { caret: 1, .. }));
        assert!(sm.has_active_preedit());
        assert!(!sm.is_waiting_sync());
    }

    #[test]
    fn synthetic_xim_placeholder_detects_detail_zero_only() {
        let placeholder = sample_key_event(KEY_PRESS_EVENT, 0);
        let real_key = sample_key_event(KEY_PRESS_EVENT, 27);
        assert!(is_synthetic_xim_placeholder(&placeholder));
        assert!(!is_synthetic_xim_placeholder(&real_key));
    }
}
