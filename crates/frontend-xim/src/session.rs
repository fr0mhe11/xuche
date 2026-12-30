//! Spec-compliant XIM 1.0 per-IC synchronous flow-control state machine.
//!
//! In XIM 1.0 (§4.7.17) and `libX11` (`imDefLkup.c`), both `XIM_COMMIT` and
//! server->client `XIM_FORWARD_EVENT` inject events onto `libX11`'s LIFO
//! `XPutBackEvent` stack. To prevent rapid-typing inversions (such as Space
//! landing before a just-committed Hangul syllable), every `XIM_COMMIT` during
//! key processing sets `syncronous = true` (`XimSynFlag`) and every forwarded
//! key sets `ForwardEventFlag::SYNCHRONOUS`.
//!
//! While an IC awaits `XIM_SYNC_REPLY`, remaining outbound wire operations and
//! newly arriving client key events are queued in per-IC FIFO order and resumed
//! strictly on `XIM_SYNC_REPLY` (with a 100ms fail-open timeout for non-standard
//! clients).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use x11rb::protocol::xproto::KeyPressEvent;
use xim::{CommitData, Feedback, ForwardEventFlag, PreeditDrawStatus, Request, XEvent};

use crate::keymap::{PreeditDrawPlan, XimAction};

/// Fail-open deadline for non-standard XIM clients that never answer `XimSynFlag`.
pub const SYNC_REPLY_TIMEOUT: Duration = Duration::from_millis(100);

// ISO-2022 UTF-8 escape sequences for X11 COMPOUND_TEXT (identical to `xim-ctext 0.5.1`).
const CTEXT_UTF8_START: &[u8] = &[0x1B, 0x25, 0x47];
const CTEXT_UTF8_END: &[u8] = &[0x1B, 0x25, 0x40];

/// Uniquely identifies an XIM InputContext across multiple X11 client connections.
///
/// `com_win` is the per-connection communication window carried on `_XIM_PROTOCOL`
/// `ClientMessage` events, preventing `(im_id, ic_id)` collisions between clients.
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

/// Converts an `x11rb` `KeyPressEvent` / `KeyReleaseEvent` into `xim::XEvent`
/// using the exact field mapping from `xim 0.6.0`.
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

/// Peeks a format-8 `_XIM_PROTOCOL` `ClientMessage` payload for `Request::SyncReply`.
///
/// `XIM_SYNC_REPLY` is 8 bytes on the wire (always fits within the 20-byte
/// format-8 `ClientMessage` transport limit).
pub fn parse_sync_reply(data: &[u8]) -> Option<(u16, u16)> {
    match xim::read::<Request>(data) {
        Ok(Request::SyncReply {
            input_method_id,
            input_context_id,
        }) => Some((input_method_id, input_context_id)),
        _ => None,
    }
}

/// Expands a `PreeditDrawPlan` into XIM wire requests (`PreeditStart` / `PreeditDraw` /
/// `PreeditDone`), matching `xim 0.6.0`'s `Server::preedit_draw` wire format.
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

/// Ordered outbound wire operations queued for an InputContext.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutboundOp {
    Preedit(PreeditDrawPlan),
    Commit { text: String, synchronous: bool },
    Forward(XEvent),
}

/// Pure per-IC XIM 1.0 synchronous flow-control state machine.
#[derive(Debug, Default)]
pub struct IcSyncMachine {
    sync_sent_at: Option<Instant>,
    outbound: VecDeque<OutboundOp>,
    inbound: VecDeque<KeyPressEvent>,
}

impl IcSyncMachine {
    /// Returns `true` while awaiting `XIM_SYNC_REPLY` from the client.
    pub fn is_waiting_sync(&self) -> bool {
        self.sync_sent_at.is_some()
    }

    pub fn push_inbound(&mut self, xev: KeyPressEvent) {
        self.inbound.push_back(xev);
    }

    pub fn pop_inbound(&mut self) -> Option<KeyPressEvent> {
        self.inbound.pop_front()
    }

    /// Appends ordered preedit/commit actions and an optional bypassed `ForwardEvent`.
    pub fn enqueue_response_ops(
        &mut self,
        actions: Vec<XimAction>,
        bypass_xev: Option<XEvent>,
        sync_commit: bool,
    ) {
        for action in actions {
            match action {
                XimAction::DrawPreedit(plan) => {
                    self.outbound.push_back(OutboundOp::Preedit(plan));
                }
                XimAction::Commit(text) => {
                    self.outbound.push_back(OutboundOp::Commit {
                        text,
                        synchronous: sync_commit,
                    });
                }
            }
        }
        if let Some(xev) = bypass_xev {
            self.outbound.push_back(OutboundOp::Forward(xev));
        }
    }

    /// Drains ready outbound wire requests until the queue is empty or a
    /// synchronous barrier (`XIM_COMMIT(sync=true)` or `XIM_FORWARD_EVENT(SYNCHRONOUS)`)
    /// is emitted.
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
                OutboundOp::Preedit(plan) => {
                    reqs.extend(expand_preedit_plan(
                        input_method_id,
                        input_context_id,
                        &plan,
                    ));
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
                OutboundOp::Forward(xev) => {
                    reqs.push(Request::ForwardEvent {
                        input_method_id,
                        input_context_id,
                        serial_number: 0,
                        flag: ForwardEventFlag::SYNCHRONOUS,
                        xev,
                    });
                    self.sync_sent_at = Some(now);
                    break;
                }
            }
        }

        reqs
    }

    /// Clears the in-flight sync barrier upon receiving `XIM_SYNC_REPLY` (or fail-open expiry).
    pub fn clear_sync(&mut self) -> bool {
        self.sync_sent_at.take().is_some()
    }

    /// Drops all queued inbound/outbound operations and resets sync state
    /// (used on `ResetIC`, `UnsetFocus`, and `DestroyIC`).
    pub fn clear_all(&mut self) {
        self.sync_sent_at = None;
        self.outbound.clear();
        self.inbound.clear();
    }

    /// Returns `true` if the in-flight `XIM_SYNC_REPLY` wait has reached `SYNC_REPLY_TIMEOUT`.
    pub fn is_expired(&self, now: Instant) -> bool {
        self.sync_sent_at
            .is_some_and(|sent_at| now.saturating_duration_since(sent_at) >= SYNC_REPLY_TIMEOUT)
    }

    /// Returns the remaining duration in milliseconds until `SYNC_REPLY_TIMEOUT`,
    /// or `None` if no sync barrier is active.
    pub fn remaining_timeout_ms(&self, now: Instant) -> Option<libc::c_int> {
        let sent_at = self.sync_sent_at?;
        let rem = SYNC_REPLY_TIMEOUT.saturating_sub(now.saturating_duration_since(sent_at));
        if rem.is_zero() {
            Some(0)
        } else {
            Some(
                rem.as_nanos()
                    .div_ceil(1_000_000)
                    .min(i32::MAX as u128) as libc::c_int,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use protocol::KeyResponse;
    use x11rb::protocol::xproto::{KeyButMask, KEY_PRESS_EVENT};
    use xim::write_to_vec;

    use crate::keymap::PreeditTracker;

    use super::*;

    fn sample_key_press(detail: u8) -> KeyPressEvent {
        KeyPressEvent {
            response_type: KEY_PRESS_EVENT,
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
        // Reproduces rapid `"가|"` + `s` -> `k` (도깨비불) -> `Space` burst.
        let mut tracker = PreeditTracker::new(true);
        let mut sm = IcSyncMachine::default();
        let t0 = Instant::now();

        // Pre-existing preedit "가"
        let init_actions = tracker.plan_response(&KeyResponse {
            handled: true,
            commit: None,
            preedit: Some("가".into()),
        });
        sm.enqueue_response_ops(init_actions, None, true);
        let init_reqs = sm.drain_ready_requests(1, 1, t0);
        assert_eq!(init_reqs.len(), 2); // PreeditStart + PreeditDraw("가")
        assert!(!sm.is_waiting_sync());

        // 1) 's' -> preedit "간" (no sync barrier needed)
        let s_actions = tracker.plan_response(&KeyResponse {
            handled: true,
            commit: None,
            preedit: Some("간".into()),
        });
        sm.enqueue_response_ops(s_actions, None, true);
        let s_reqs = sm.drain_ready_requests(1, 1, t0);
        assert_eq!(s_reqs.len(), 1); // PreeditDraw("간")
        assert!(!sm.is_waiting_sync());

        // 2) 'k' (도깨비불) -> commit("가") + preedit("나")
        let k_actions = tracker.plan_response(&KeyResponse {
            handled: true,
            commit: Some("가".into()),
            preedit: Some("나".into()),
        });
        sm.enqueue_response_ops(k_actions, None, true);
        let k_reqs = sm.drain_ready_requests(1, 1, t0);
        // Must clear preedit and emit synchronous Commit("가"), holding Preedit("나")!
        assert_eq!(k_reqs.len(), 3);
        assert!(matches!(k_reqs[0], Request::PreeditDraw { .. }));
        assert!(matches!(k_reqs[1], Request::PreeditDone { .. }));
        assert_eq!(
            k_reqs[2],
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

        // 3) Rapid Space arrives BEFORE client sends SyncReply for "가":
        //    Space must stay queued in `inbound` (not even sent to daemon yet).
        let space_ev = sample_key_press(65);
        sm.push_inbound(space_ev);
        assert!(sm.drain_ready_requests(1, 1, t0).is_empty());

        // 4) SyncReply #1 arrives (client consumed "가" via Xutf8LookupString):
        //    Drains held PreeditStart + PreeditDraw("나") first!
        assert!(sm.clear_sync());
        let after_sync1 = sm.drain_ready_requests(1, 1, t0);
        assert_eq!(after_sync1.len(), 2);
        assert!(matches!(after_sync1[0], Request::PreeditStart { .. }));
        assert!(matches!(after_sync1[1], Request::PreeditDraw { .. }));
        assert!(!sm.is_waiting_sync());

        // Now pop queued Space from `inbound`, run daemon -> commit("나") + bypass(Space)
        let popped = sm.pop_inbound().expect("Space must remain queued in FIFO");
        assert_eq!(popped.detail, 65);
        let space_actions = tracker.plan_response(&KeyResponse {
            handled: false,
            commit: Some("나".into()),
            preedit: Some(String::new()),
        });
        sm.enqueue_response_ops(space_actions, Some(key_event_to_xim(&popped)), true);

        let space_commit_reqs = sm.drain_ready_requests(1, 1, t0);
        // Must clear preedit and emit synchronous Commit("나"), holding ForwardEvent(Space)!
        assert_eq!(space_commit_reqs.len(), 3);
        assert!(matches!(space_commit_reqs[0], Request::PreeditDraw { .. }));
        assert!(matches!(space_commit_reqs[1], Request::PreeditDone { .. }));
        assert_eq!(
            space_commit_reqs[2],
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

        // 5) SyncReply #2 arrives (client consumed "나" via Xutf8LookupString -> "가나|"):
        //    Now emits ForwardEvent(Space, flag=SYNCHRONOUS)!
        assert!(sm.clear_sync());
        let fwd_reqs = sm.drain_ready_requests(1, 1, t0);
        assert_eq!(
            fwd_reqs,
            vec![Request::ForwardEvent {
                input_method_id: 1,
                input_context_id: 1,
                serial_number: 0,
                flag: ForwardEventFlag::SYNCHRONOUS,
                xev: key_event_to_xim(&space_ev),
            }]
        );
        assert!(sm.is_waiting_sync());

        // 6) SyncReply #3 arrives (client processed Space -> "가나 |"): idle.
        assert!(sm.clear_sync());
        assert!(sm.drain_ready_requests(1, 1, t0).is_empty());
        assert!(sm.pop_inbound().is_none());
        assert!(!sm.is_waiting_sync());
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
    fn per_ic_isolation_prevents_destroyed_ic_sync_reply_from_affecting_other_ics() {
        let mut sessions: HashMap<IcKey, IcSyncMachine> = HashMap::new();
        let key_a = IcKey {
            com_win: 100,
            input_method_id: 1,
            input_context_id: 1,
        };
        let key_b = IcKey {
            com_win: 200,
            input_method_id: 1,
            input_context_id: 1,
        };
        let t0 = Instant::now();

        let mut sm_a = IcSyncMachine::default();
        sm_a.enqueue_response_ops(vec![XimAction::Commit("가".into())], None, true);
        let _ = sm_a.drain_ready_requests(1, 1, t0);
        assert!(sm_a.is_waiting_sync());

        let mut sm_b = IcSyncMachine::default();
        sm_b.enqueue_response_ops(
            vec![XimAction::Commit("나".into())],
            Some(key_event_to_xim(&sample_key_press(65))),
            true,
        );
        let _ = sm_b.drain_ready_requests(1, 1, t0);
        assert!(sm_b.is_waiting_sync());

        sessions.insert(key_a, sm_a);
        sessions.insert(key_b, sm_b);

        // Destroy IC A while in-flight; orphaned SyncReply for IC A must not touch IC B.
        sessions.remove(&key_a);
        assert!(!sessions.contains_key(&key_a));
        assert!(sessions.get(&key_b).unwrap().is_waiting_sync());

        // IC B still receives its own SyncReply and flushes ForwardEvent(Space).
        let b = sessions.get_mut(&key_b).unwrap();
        assert!(b.clear_sync());
        let flushed = b.drain_ready_requests(1, 1, t0);
        assert_eq!(flushed.len(), 1);
        assert!(matches!(flushed[0], Request::ForwardEvent { .. }));
    }

    #[test]
    fn fail_open_timeout_bounds_poll_and_unblocks_after_100ms() {
        let mut sm = IcSyncMachine::default();
        let t0 = Instant::now();
        assert_eq!(sm.remaining_timeout_ms(t0), None);
        assert!(!sm.is_expired(t0));

        sm.enqueue_response_ops(
            vec![XimAction::Commit("한".into())],
            Some(key_event_to_xim(&sample_key_press(36))),
            true,
        );
        let _ = sm.drain_ready_requests(1, 1, t0);
        assert!(sm.is_waiting_sync());

        let t_mid = t0 + Duration::from_millis(35);
        assert!(!sm.is_expired(t_mid));
        assert_eq!(sm.remaining_timeout_ms(t_mid), Some(65));

        let t_exp = t0 + SYNC_REPLY_TIMEOUT;
        assert!(sm.is_expired(t_exp));
        assert_eq!(sm.remaining_timeout_ms(t_exp), Some(0));

        // Fail-open clears sync and releases queued ForwardEvent.
        assert!(sm.clear_sync());
        let reqs = sm.drain_ready_requests(1, 1, t_exp);
        assert_eq!(reqs.len(), 1);
        assert!(matches!(reqs[0], Request::ForwardEvent { .. }));
    }

    #[test]
    fn clear_all_discards_inbound_outbound_and_sync_state() {
        let mut sm = IcSyncMachine::default();
        let t0 = Instant::now();
        sm.enqueue_response_ops(
            vec![XimAction::Commit("가".into())],
            Some(key_event_to_xim(&sample_key_press(65))),
            true,
        );
        let _ = sm.drain_ready_requests(1, 1, t0);
        sm.push_inbound(sample_key_press(27));
        assert!(sm.is_waiting_sync());

        sm.clear_all();
        assert!(!sm.is_waiting_sync());
        assert!(sm.pop_inbound().is_none());
        assert!(sm.drain_ready_requests(1, 1, t0).is_empty());
    }

    #[test]
    fn parse_sync_reply_decodes_wire_bytes_and_ignores_other_requests() {
        let sync_reply_bytes = write_to_vec(Request::SyncReply {
            input_method_id: 3,
            input_context_id: 9,
        });
        assert_eq!(sync_reply_bytes.len(), 8);
        assert_eq!(parse_sync_reply(&sync_reply_bytes), Some((3, 9)));

        let sync_bytes = write_to_vec(Request::Sync {
            input_method_id: 3,
            input_context_id: 9,
        });
        assert_eq!(parse_sync_reply(&sync_bytes), None);
        assert_eq!(parse_sync_reply(&[]), None);
    }
}
