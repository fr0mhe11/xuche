//! XIM `ServerHandler` implementation delegating all Hangul state to `client-sdk::InputClient`.

use std::time::Instant;

use client_sdk::InputClient;
use protocol::{KeyResponse, ProtocolKind};
use x11rb::protocol::xproto::{KeyPressEvent, KEY_PRESS_EVENT, KEY_RELEASE_EVENT};
use xim::x11rb::{HasConnection, X11rbServer};
use xim::{InputStyle, Server, ServerCore, ServerError, ServerHandler, UserInputContext};

use crate::keymap::{
    normalize_x11_keycode, parse_x11_modifiers, PreeditTracker, X11Keymap, XimAction,
};
use crate::log::{log_info, log_warn};
use crate::sync_queue::{key_event_to_xim, IcSyncKey, PendingSyncQueue, QueuedForward};

// X11 KeyPressMask (1 << 0) | KeyReleaseMask (1 << 1)
const XIM_KEY_EVENT_MASK: u32 = (1 << 0) | (1 << 1);

/// Per-IC thin-client state (1:1 mapped to a daemon `ContextId` via `InputClient`).
pub struct IcData {
    client: InputClient,
    preedit: PreeditTracker,
}

impl IcData {
    fn new(input_style: InputStyle) -> Self {
        let supports_callbacks = input_style.contains(InputStyle::PREEDIT_CALLBACKS);
        Self {
            client: InputClient::new(ProtocolKind::Xim),
            preedit: PreeditTracker::new(supports_callbacks),
        }
    }
}

pub struct XimHandler {
    keymap: X11Keymap,
    current_com_win: u32,
    sync_queue: PendingSyncQueue,
}

impl XimHandler {
    pub fn new(keymap: X11Keymap) -> Self {
        Self {
            keymap,
            current_com_win: 0,
            sync_queue: PendingSyncQueue::default(),
        }
    }

    pub fn set_current_com_win(&mut self, com_win: u32) {
        self.current_com_win = com_win;
    }

    pub fn next_poll_timeout_ms(&self) -> libc::c_int {
        self.sync_queue.next_timeout_ms(Instant::now())
    }

    /// Sends any `Request::Sync` barriers scheduled during the preceding `filter_event`.
    ///
    /// Called strictly after `X11rbServer::filter_event` returns so the server's
    /// `XIM_SYNC_REPLY` for the client's `ForwardEvent` is already on the wire first.
    pub fn flush_pending_sync_requests<C: HasConnection>(
        &mut self,
        server: &mut X11rbServer<C>,
    ) -> Result<(), ServerError> {
        let now = Instant::now();
        for pending in self.sync_queue.take_sync_requests_to_send(now) {
            let (client_win, req) = pending.into_request();
            server.send_req(client_win, req)?;
        }
        Ok(())
    }

    /// Flushes deferred `ForwardEvent`s once the client answers `XIM_SYNC` with `XIM_SYNC_REPLY`.
    pub fn handle_sync_reply<C: HasConnection>(
        &mut self,
        server: &mut X11rbServer<C>,
        com_win: u32,
        input_method_id: u16,
        input_context_id: u16,
    ) -> Result<(), ServerError> {
        let key = IcSyncKey {
            com_win,
            input_method_id,
            input_context_id,
        };
        let queued = self.sync_queue.on_sync_reply(key);
        Self::send_queued_forwards(server, queued)
    }

    /// Fail-open safety net for non-standard clients that never emit `XIM_SYNC_REPLY`.
    pub fn flush_expired_sync_queues<C: HasConnection>(
        &mut self,
        server: &mut X11rbServer<C>,
    ) -> Result<(), ServerError> {
        let expired = self.sync_queue.drain_expired(Instant::now());
        if !expired.is_empty() {
            log_warn!(
                "XIM_SYNC_REPLY timeout (>100ms); fail-open flushing {} queued ForwardEvent(s)",
                expired.len()
            );
            Self::send_queued_forwards(server, expired)?;
        }
        Ok(())
    }

    fn send_queued_forwards<C: HasConnection>(
        server: &mut X11rbServer<C>,
        queued: Vec<QueuedForward>,
    ) -> Result<(), ServerError> {
        for item in queued {
            let (client_win, req) = item.into_request();
            server.send_req(client_win, req)?;
        }
        Ok(())
    }

    pub fn reload_keymap(&mut self, conn: &impl x11rb::connection::Connection) {
        match X11Keymap::load_from_connection(conn) {
            Ok(km) => {
                self.keymap = km;
                log_info!("reloaded X11 keyboard mapping");
            }
            Err(err) => {
                log_warn!("failed to reload X11 keyboard mapping: {err}");
            }
        }
    }

    fn apply_response<C: HasConnection>(
        server: &mut X11rbServer<C>,
        user_ic: &mut UserInputContext<IcData>,
        resp: &KeyResponse,
    ) -> Result<(), ServerError> {
        let actions = user_ic.user_data.preedit.plan_response(resp);
        for action in actions {
            match action {
                XimAction::DrawPreedit(plan) => {
                    server.preedit_draw(&mut user_ic.ic, &plan.text)?;
                }
                XimAction::Commit(text) => {
                    server.commit(&user_ic.ic, &text)?;
                }
            }
        }
        Ok(())
    }
}

impl<C: HasConnection> ServerHandler<X11rbServer<C>> for XimHandler {
    type InputStyleArray = [InputStyle; 2];
    type InputContextData = IcData;

    fn new_ic_data(
        &mut self,
        _server: &mut X11rbServer<C>,
        input_style: InputStyle,
    ) -> Result<Self::InputContextData, ServerError> {
        Ok(IcData::new(input_style))
    }

    fn input_styles(&self) -> Self::InputStyleArray {
        // Pure input skeleton: On-The-Spot callbacks + Root/Commit-only fallback.
        // Server-drawn X11 preedit popups are intentionally excluded in M4.1.
        [
            InputStyle::PREEDIT_CALLBACKS | InputStyle::STATUS_NOTHING,
            InputStyle::PREEDIT_NOTHING | InputStyle::STATUS_NOTHING,
        ]
    }

    fn filter_events(&self) -> u32 {
        XIM_KEY_EVENT_MASK
    }

    fn handle_connect(&mut self, _server: &mut X11rbServer<C>) -> Result<(), ServerError> {
        log_info!("XIM client connected");
        Ok(())
    }

    fn handle_create_ic(
        &mut self,
        server: &mut X11rbServer<C>,
        user_ic: &mut UserInputContext<Self::InputContextData>,
    ) -> Result<(), ServerError> {
        let style = user_ic.ic.input_style();
        let spot = user_ic.ic.preedit_spot();
        if let Err(err) = user_ic.user_data.client.connect() {
            log_warn!("XIM CreateIC lazy-connect failed (will Fail-Open): {err}");
        }
        if spot.x != 0 || spot.y != 0 {
            let _ = user_ic
                .user_data
                .client
                .set_cursor_rect(i32::from(spot.x), i32::from(spot.y), 0, 0);
        }
        server.set_event_mask(&user_ic.ic, XIM_KEY_EVENT_MASK, 0)?;
        log_info!(
            "CreateIC style={style:?} callbacks={} spot=({}, {})",
            user_ic.user_data.preedit.supports_callbacks(),
            spot.x,
            spot.y
        );
        Ok(())
    }

    fn handle_destroy_ic(
        &mut self,
        _server: &mut X11rbServer<C>,
        user_ic: UserInputContext<Self::InputContextData>,
    ) -> Result<(), ServerError> {
        self.sync_queue.clear_ic(
            user_ic.ic.client_win(),
            user_ic.ic.input_method_id().get(),
            user_ic.ic.input_context_id().get(),
        );
        // Dropping `user_ic.user_data.client` automatically sends DestroyContext to daemon.
        drop(user_ic);
        log_info!("DestroyIC");
        Ok(())
    }

    fn handle_reset_ic(
        &mut self,
        server: &mut X11rbServer<C>,
        user_ic: &mut UserInputContext<Self::InputContextData>,
    ) -> Result<String, ServerError> {
        self.sync_queue.clear_ic(
            user_ic.ic.client_win(),
            user_ic.ic.input_method_id().get(),
            user_ic.ic.input_context_id().get(),
        );
        let resp = user_ic.user_data.client.reset();
        if user_ic.user_data.preedit.reset().is_some() {
            server.preedit_draw(&mut user_ic.ic, "")?;
        }
        // Return the flushed commit string via XIM_RESET_IC_REPLY without double-committing.
        Ok(resp.commit.unwrap_or_default())
    }

    fn handle_set_focus(
        &mut self,
        _server: &mut X11rbServer<C>,
        user_ic: &mut UserInputContext<Self::InputContextData>,
    ) -> Result<(), ServerError> {
        let _ = user_ic.user_data.client.focus_in();
        Ok(())
    }

    fn handle_unset_focus(
        &mut self,
        server: &mut X11rbServer<C>,
        user_ic: &mut UserInputContext<Self::InputContextData>,
    ) -> Result<(), ServerError> {
        self.sync_queue.clear_ic(
            user_ic.ic.client_win(),
            user_ic.ic.input_method_id().get(),
            user_ic.ic.input_context_id().get(),
        );
        let resp = user_ic.user_data.client.focus_out();
        Self::apply_response(server, user_ic, &resp)
    }

    fn handle_set_ic_values(
        &mut self,
        _server: &mut X11rbServer<C>,
        user_ic: &mut UserInputContext<Self::InputContextData>,
    ) -> Result<(), ServerError> {
        // Forward updated SpotLocation to daemon without re-sending preedit_draw
        // (avoids GTK3 XIM echo loops when cursor moves during preedit).
        let spot = user_ic.ic.preedit_spot();
        let _ = user_ic
            .user_data
            .client
            .set_cursor_rect(i32::from(spot.x), i32::from(spot.y), 0, 0);
        Ok(())
    }

    fn handle_forward_event(
        &mut self,
        server: &mut X11rbServer<C>,
        user_ic: &mut UserInputContext<Self::InputContextData>,
        xev: &KeyPressEvent,
    ) -> Result<bool, ServerError> {
        let pressed = match xev.response_type & 0x7f {
            KEY_PRESS_EVENT => true,
            KEY_RELEASE_EVENT => false,
            _ => return Ok(false),
        };

        let ic_key = IcSyncKey {
            com_win: self.current_com_win,
            input_method_id: user_ic.ic.input_method_id().get(),
            input_context_id: user_ic.ic.input_context_id().get(),
        };
        let client_win = user_ic.ic.client_win();

        let modifiers = parse_x11_modifiers(u16::from(xev.state));
        let keysym = self.keymap.lookup_keysym(xev.detail, modifiers);
        let keycode = normalize_x11_keycode(xev.detail);

        let resp = user_ic
            .user_data
            .client
            .key_event(keycode, keysym, modifiers, pressed);
        let has_commit = resp.commit.as_deref().is_some_and(|s| !s.is_empty());

        // If a subsequent handled key arrives before SyncReply for an earlier
        // commit+bypass, flush those bypassed events first to preserve order.
        if resp.handled && self.sync_queue.has_pending(ic_key) {
            let queued = self.sync_queue.take_ic_events(ic_key);
            Self::send_queued_forwards(server, queued)?;
        }

        Self::apply_response(server, user_ic, &resp)?;

        if !resp.handled && (has_commit || self.sync_queue.has_pending(ic_key)) {
            // Defer XIM_FORWARD_EVENT behind an XIM_SYNC barrier so libX11 drains
            // XPutBackEvent(commit) before receiving the bypassed key event.
            self.sync_queue
                .enqueue_bypass(ic_key, client_win, key_event_to_xim(xev));
            return Ok(true);
        }

        // Returning `Ok(false)` instructs `xim` to call `forward_event` (Bypass).
        Ok(resp.handled)
    }
}
