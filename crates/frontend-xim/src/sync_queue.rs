//! XIM `XIM_SYNC` barrier queue to prevent `XPutBackEvent` LIFO inversion when a
//! key event triggers both `XIM_COMMIT` and `XIM_FORWARD_EVENT` (Bypass).

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use x11rb::protocol::xproto::KeyPressEvent;
use xim::{ForwardEventFlag, Request, XEvent};

/// Fail-open deadline for non-standard XIM clients that never answer `XIM_SYNC`.
pub const SYNC_REPLY_TIMEOUT: Duration = Duration::from_millis(100);

/// Uniquely identifies an XIM InputContext across multiple X11 client connections.
///
/// `com_win` is the per-connection communication window carried on `_XIM_PROTOCOL`
/// `ClientMessage` events, preventing `(im_id, ic_id)` collisions between clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct IcSyncKey {
    pub com_win: u32,
    pub input_method_id: u16,
    pub input_context_id: u16,
}

/// An `XIM_SYNC` request scheduled to be sent strictly after `xim` emits its
/// `XIM_SYNC_REPLY` for the client's synchronous `XIM_FORWARD_EVENT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingSyncRequest {
    pub key: IcSyncKey,
    pub client_win: u32,
}

impl PendingSyncRequest {
    pub const fn into_request(self) -> (u32, Request) {
        (
            self.client_win,
            Request::Sync {
                input_method_id: self.key.input_method_id,
                input_context_id: self.key.input_context_id,
            },
        )
    }
}

/// A deferred `XIM_FORWARD_EVENT` ready to send via `ServerCore::send_req`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedForward {
    pub client_win: u32,
    pub input_method_id: u16,
    pub input_context_id: u16,
    pub xev: XEvent,
}

impl QueuedForward {
    /// Builds `Request::ForwardEvent` matching `xim 0.6.0`'s internal forwarding
    /// (`serial_number: 0`, `flag: ForwardEventFlag::empty()` to avoid sync loops).
    pub fn into_request(self) -> (u32, Request) {
        (
            self.client_win,
            Request::ForwardEvent {
                input_method_id: self.input_method_id,
                input_context_id: self.input_context_id,
                serial_number: 0,
                flag: ForwardEventFlag::empty(),
                xev: self.xev,
            },
        )
    }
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

#[derive(Debug)]
struct IcPendingEntry {
    client_win: u32,
    sync_sent_at: Option<Instant>,
    events: VecDeque<XEvent>,
}

/// Per-IC queue coordinating `XIM_SYNC` barriers, `XIM_SYNC_REPLY` flushes, and
/// fail-open timeouts for non-standard clients.
#[derive(Debug, Default)]
pub struct PendingSyncQueue {
    entries: HashMap<IcSyncKey, IcPendingEntry>,
    syncs_to_send: VecDeque<PendingSyncRequest>,
}

impl PendingSyncQueue {
    pub fn has_pending(&self, key: IcSyncKey) -> bool {
        self.entries.contains_key(&key)
    }

    /// Enqueues a bypassed key event behind an `XIM_SYNC` barrier for `key`.
    ///
    /// If a sync is already scheduled or in-flight for this IC, the event is
    /// appended in FIFO order without emitting a duplicate `XIM_SYNC`.
    pub fn enqueue_bypass(&mut self, key: IcSyncKey, client_win: u32, xev: XEvent) {
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.events.push_back(xev);
            return;
        }

        let mut events = VecDeque::with_capacity(2);
        events.push_back(xev);
        self.entries.insert(
            key,
            IcPendingEntry {
                client_win,
                sync_sent_at: None,
                events,
            },
        );
        self.syncs_to_send
            .push_back(PendingSyncRequest { key, client_win });
    }

    /// Drains newly scheduled `XIM_SYNC` requests and stamps their send time `now`.
    pub fn take_sync_requests_to_send(&mut self, now: Instant) -> Vec<PendingSyncRequest> {
        let mut ready = Vec::new();
        while let Some(req) = self.syncs_to_send.pop_front() {
            if let Some(entry) = self.entries.get_mut(&req.key) {
                entry.sync_sent_at = Some(now);
                ready.push(req);
            }
        }
        ready
    }

    /// Releases all queued `ForwardEvent`s for `key` upon receiving `XIM_SYNC_REPLY`.
    pub fn on_sync_reply(&mut self, key: IcSyncKey) -> Vec<QueuedForward> {
        self.take_ic_events(key)
    }

    /// Releases and clears all queued `ForwardEvent`s for `key` in FIFO order.
    pub fn take_ic_events(&mut self, key: IcSyncKey) -> Vec<QueuedForward> {
        let Some(entry) = self.entries.remove(&key) else {
            return Vec::new();
        };
        entry
            .events
            .into_iter()
            .map(|xev| QueuedForward {
                client_win: entry.client_win,
                input_method_id: key.input_method_id,
                input_context_id: key.input_context_id,
                xev,
            })
            .collect()
    }

    /// Drops any pending sync/events for an IC on `UnsetFocus`, `ResetIC`, or `DestroyIC`.
    pub fn clear_ic(&mut self, client_win: u32, input_method_id: u16, input_context_id: u16) {
        self.entries.retain(|key, entry| {
            !(entry.client_win == client_win
                && key.input_method_id == input_method_id
                && key.input_context_id == input_context_id)
        });
        self.syncs_to_send.retain(|req| {
            !(req.client_win == client_win
                && req.key.input_method_id == input_method_id
                && req.key.input_context_id == input_context_id)
        });
    }

    /// Fail-open safety net: force-flushes any IC whose `XIM_SYNC` has waited at
    /// least `SYNC_REPLY_TIMEOUT` (100ms) without receiving `XIM_SYNC_REPLY`.
    pub fn drain_expired(&mut self, now: Instant) -> Vec<QueuedForward> {
        let expired_keys: Vec<IcSyncKey> = self
            .entries
            .iter()
            .filter_map(|(&key, entry)| {
                let sent_at = entry.sync_sent_at?;
                if now.saturating_duration_since(sent_at) >= SYNC_REPLY_TIMEOUT {
                    Some(key)
                } else {
                    None
                }
            })
            .collect();

        let mut flushed = Vec::new();
        for key in expired_keys {
            flushed.extend(self.take_ic_events(key));
        }
        flushed
    }

    /// Returns the `poll(2)` timeout in milliseconds until the earliest pending
    /// `XIM_SYNC` deadline, or `-1` when no sync is in-flight.
    pub fn next_timeout_ms(&self, now: Instant) -> libc::c_int {
        let min_remaining = self
            .entries
            .values()
            .filter_map(|entry| entry.sync_sent_at)
            .map(|sent_at| SYNC_REPLY_TIMEOUT.saturating_sub(now.saturating_duration_since(sent_at)))
            .min();

        match min_remaining {
            None => -1,
            Some(rem) if rem.is_zero() => 0,
            Some(rem) => rem
                .as_nanos()
                .div_ceil(1_000_000)
                .min(i32::MAX as u128) as libc::c_int,
        }
    }
}

#[cfg(test)]
mod tests {
    use x11rb::protocol::xproto::{KEY_PRESS_EVENT, KEY_RELEASE_EVENT};
    use xim::write_to_vec;

    use super::*;

    fn sample_xev(response_type: u8, detail: u8) -> XEvent {
        XEvent {
            response_type,
            detail,
            sequence: 7,
            time: 1234,
            root: 1,
            event: 2,
            child: 0,
            root_x: 10,
            root_y: 20,
            event_x: 5,
            event_y: 6,
            state: 0,
            same_screen: true,
        }
    }

    #[test]
    fn commit_plus_bypass_queues_sync_and_flushes_in_fifo_order_on_sync_reply() {
        let mut queue = PendingSyncQueue::default();
        let key = IcSyncKey {
            com_win: 100,
            input_method_id: 1,
            input_context_id: 2,
        };
        let t0 = Instant::now();

        // Bypass Space KeyPress after commit("가") schedules one XIM_SYNC.
        queue.enqueue_bypass(key, 500, sample_xev(KEY_PRESS_EVENT, 65));
        assert!(queue.has_pending(key));

        // Follow-up Space KeyRelease before SyncReply shares the same sync barrier.
        queue.enqueue_bypass(key, 500, sample_xev(KEY_RELEASE_EVENT, 65));

        let syncs = queue.take_sync_requests_to_send(t0);
        assert_eq!(syncs.len(), 1);
        assert_eq!(
            syncs[0].into_request(),
            (
                500,
                Request::Sync {
                    input_method_id: 1,
                    input_context_id: 2,
                }
            )
        );
        // No duplicate Sync requests remain.
        assert!(queue.take_sync_requests_to_send(t0).is_empty());

        // Upon SyncReply, queued ForwardEvents flush in strict FIFO order with
        // serial_number = 0 and ForwardEventFlag::empty().
        let flushed = queue.on_sync_reply(key);
        assert!(!queue.has_pending(key));
        assert_eq!(flushed.len(), 2);

        let (win0, req0) = flushed[0].clone().into_request();
        assert_eq!(win0, 500);
        assert_eq!(
            req0,
            Request::ForwardEvent {
                input_method_id: 1,
                input_context_id: 2,
                serial_number: 0,
                flag: ForwardEventFlag::empty(),
                xev: sample_xev(KEY_PRESS_EVENT, 65),
            }
        );

        let (win1, req1) = flushed[1].clone().into_request();
        assert_eq!(win1, 500);
        assert_eq!(
            req1,
            Request::ForwardEvent {
                input_method_id: 1,
                input_context_id: 2,
                serial_number: 0,
                flag: ForwardEventFlag::empty(),
                xev: sample_xev(KEY_RELEASE_EVENT, 65),
            }
        );
    }

    #[test]
    fn fail_open_timeout_force_flushes_after_100ms_without_sync_reply() {
        let mut queue = PendingSyncQueue::default();
        let key = IcSyncKey {
            com_win: 101,
            input_method_id: 1,
            input_context_id: 1,
        };
        let t0 = Instant::now();

        assert_eq!(queue.next_timeout_ms(t0), -1);

        queue.enqueue_bypass(key, 600, sample_xev(KEY_PRESS_EVENT, 36));
        let _ = queue.take_sync_requests_to_send(t0);

        // Before 100ms: not expired, poll timeout is bounded by remaining ms.
        let t_mid = t0 + Duration::from_millis(40);
        assert!(queue.drain_expired(t_mid).is_empty());
        assert_eq!(queue.next_timeout_ms(t_mid), 60);

        // At 100ms: force-flushed so non-standard clients never stall.
        let t_expired = t0 + SYNC_REPLY_TIMEOUT;
        let flushed = queue.drain_expired(t_expired);
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0].xev.detail, 36);
        assert!(!queue.has_pending(key));
        assert_eq!(queue.next_timeout_ms(t_expired), -1);
    }

    #[test]
    fn clear_ic_drops_pending_sync_and_queued_events() {
        let mut queue = PendingSyncQueue::default();
        let key_a = IcSyncKey {
            com_win: 200,
            input_method_id: 1,
            input_context_id: 1,
        };
        let key_b = IcSyncKey {
            com_win: 201,
            input_method_id: 1,
            input_context_id: 1,
        };
        let t0 = Instant::now();

        queue.enqueue_bypass(key_a, 700, sample_xev(KEY_PRESS_EVENT, 65));
        queue.enqueue_bypass(key_b, 701, sample_xev(KEY_PRESS_EVENT, 36));

        // Clearing client A's IC must not affect client B's IC with same (im_id, ic_id).
        queue.clear_ic(700, 1, 1);
        assert!(!queue.has_pending(key_a));
        assert!(queue.has_pending(key_b));

        let syncs = queue.take_sync_requests_to_send(t0);
        assert_eq!(syncs.len(), 1);
        assert_eq!(syncs[0].key, key_b);
        assert!(queue.on_sync_reply(key_a).is_empty());
        assert_eq!(queue.on_sync_reply(key_b).len(), 1);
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

    #[test]
    fn early_flush_on_subsequent_handled_key_makes_late_sync_reply_a_noop() {
        let mut queue = PendingSyncQueue::default();
        let key = IcSyncKey {
            com_win: 300,
            input_method_id: 2,
            input_context_id: 4,
        };
        let t0 = Instant::now();

        queue.enqueue_bypass(key, 800, sample_xev(KEY_PRESS_EVENT, 65));
        let _ = queue.take_sync_requests_to_send(t0);

        // Next handled key arrives early: flush queued Space first.
        let early = queue.take_ic_events(key);
        assert_eq!(early.len(), 1);
        assert_eq!(early[0].xev.detail, 65);
        assert!(!queue.has_pending(key));

        // Late SyncReply is safely ignored.
        assert!(queue.on_sync_reply(key).is_empty());
    }
}
