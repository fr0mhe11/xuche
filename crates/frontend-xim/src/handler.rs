//! XIM `ServerHandler` implementation delegating all Hangul state to `client-sdk::InputClient`
//! while enforcing per-IC XIM 1.0 synchronous flow control (`XIM_COMMIT(synchronous=true)` and
//! `XIM_FORWARD_EVENT(SYNCHRONOUS)`).

use std::collections::HashMap;
use std::time::Instant;

use client_sdk::InputClient;
use protocol::ProtocolKind;
use x11rb::protocol::xproto::{KeyPressEvent, KEY_PRESS_EVENT, KEY_RELEASE_EVENT};
use xim::x11rb::{HasConnection, X11rbServer};
use xim::{InputStyle, Server, ServerCore, ServerError, ServerHandler, UserInputContext};

use crate::keymap::{normalize_x11_keycode, parse_x11_modifiers, PreeditTracker, X11Keymap};
use crate::log::{log_info, log_warn};
use crate::session::{expand_preedit_plan, key_event_to_xim, IcKey, IcSyncMachine};

// X11 KeyPressMask (1 << 0) | KeyReleaseMask (1 << 1)
const XIM_KEY_EVENT_MASK: u32 = (1 << 0) | (1 << 1);

/// Lightweight marker stored inside `xim::UserInputContext`; full per-IC session
/// state lives in `XimHandler::sessions` so `XIM_SYNC_REPLY` and fail-open timeouts
/// can drive queued operations without borrowing `xim::XimConnections`.
pub struct IcData;

struct IcSession {
    client_win: u32,
    client: InputClient,
    preedit: PreeditTracker,
    sync: IcSyncMachine,
}

impl IcSession {
    fn new(client_win: u32, input_style: InputStyle) -> Self {
        let supports_callbacks = input_style.contains(InputStyle::PREEDIT_CALLBACKS);
        Self {
            client_win,
            client: InputClient::new(ProtocolKind::Xim),
            preedit: PreeditTracker::new(supports_callbacks),
            sync: IcSyncMachine::default(),
        }
    }
}

pub struct XimHandler {
    keymap: X11Keymap,
    current_com_win: u32,
    sessions: HashMap<IcKey, IcSession>,
}

impl XimHandler {
    pub fn new(keymap: X11Keymap) -> Self {
        Self {
            keymap,
            current_com_win: 0,
            sessions: HashMap::new(),
        }
    }

    pub fn set_current_com_win(&mut self, com_win: u32) {
        self.current_com_win = com_win;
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

    /// Returns the `poll(2)` timeout in milliseconds until the earliest pending
    /// `XIM_SYNC_REPLY` fail-open deadline, or `-1` when no IC is waiting on sync.
    pub fn next_poll_timeout_ms(&self) -> libc::c_int {
        let now = Instant::now();
        self.sessions
            .values()
            .filter_map(|session| session.sync.remaining_timeout_ms(now))
            .min()
            .unwrap_or(-1)
    }

    /// Resumes an IC's synchronous state machine upon receiving `XIM_SYNC_REPLY`.
    ///
    /// Orphaned replies for already-destroyed ICs are safely ignored (preventing
    /// `xcb-imdkit#18`-style permanent input freezes).
    pub fn handle_sync_reply<C: HasConnection>(
        &mut self,
        server: &mut X11rbServer<C>,
        com_win: u32,
        input_method_id: u16,
        input_context_id: u16,
    ) -> Result<(), ServerError> {
        let key = IcKey {
            com_win,
            input_method_id,
            input_context_id,
        };
        if let Some(session) = self.sessions.get_mut(&key) {
            session.sync.clear_sync();
            self.drive_session(server, key, Instant::now())?;
        }
        Ok(())
    }

    /// Fail-open safety net for non-standard clients that ignore `XimSynFlag` /
    /// `ForwardEventFlag::SYNCHRONOUS` and never emit `XIM_SYNC_REPLY`.
    pub fn flush_expired_sync_sessions<C: HasConnection>(
        &mut self,
        server: &mut X11rbServer<C>,
    ) -> Result<(), ServerError> {
        let now = Instant::now();
        let expired: Vec<IcKey> = self
            .sessions
            .iter()
            .filter_map(|(&key, session)| session.sync.is_expired(now).then_some(key))
            .collect();

        for key in expired {
            if let Some(session) = self.sessions.get_mut(&key) {
                log_warn!(
                    "XIM_SYNC_REPLY timeout (>100ms) on im={} ic={}; fail-open resuming session",
                    key.input_method_id,
                    key.input_context_id
                );
                session.sync.clear_sync();
            }
            self.drive_session(server, key, now)?;
        }
        Ok(())
    }

    fn ic_key(&self, user_ic: &UserInputContext<IcData>) -> IcKey {
        IcKey {
            com_win: self.current_com_win,
            input_method_id: user_ic.ic.input_method_id().get(),
            input_context_id: user_ic.ic.input_context_id().get(),
        }
    }

    fn find_session_key(&self, user_ic: &UserInputContext<IcData>) -> Option<IcKey> {
        let direct = self.ic_key(user_ic);
        if self.sessions.contains_key(&direct) {
            return Some(direct);
        }
        let client_win = user_ic.ic.client_win();
        let im_id = user_ic.ic.input_method_id().get();
        let ic_id = user_ic.ic.input_context_id().get();
        self.sessions.iter().find_map(|(&key, session)| {
            (session.client_win == client_win
                && key.input_method_id == im_id
                && key.input_context_id == ic_id)
                .then_some(key)
        })
    }

    /// Drives an IC's outbound and inbound FIFO queues until both are empty or a
    /// synchronous wire frame (`XIM_COMMIT(sync=true)` or `XIM_FORWARD_EVENT(SYNCHRONOUS)`)
    /// is emitted and awaits `XIM_SYNC_REPLY`.
    fn drive_session<C: HasConnection>(
        &mut self,
        server: &mut X11rbServer<C>,
        key: IcKey,
        now: Instant,
    ) -> Result<(), ServerError> {
        loop {
            let Some(session) = self.sessions.get_mut(&key) else {
                return Ok(());
            };
            if session.sync.is_waiting_sync() {
                return Ok(());
            }

            let client_win = session.client_win;
            let reqs =
                session
                    .sync
                    .drain_ready_requests(key.input_method_id, key.input_context_id, now);
            for req in reqs {
                server.send_req(client_win, req)?;
            }

            let Some(session) = self.sessions.get_mut(&key) else {
                return Ok(());
            };
            if session.sync.is_waiting_sync() {
                return Ok(());
            }

            let Some(xev) = session.sync.pop_inbound() else {
                return Ok(());
            };
            let pressed = match xev.response_type & 0x7f {
                KEY_PRESS_EVENT => true,
                KEY_RELEASE_EVENT => false,
                _ => continue,
            };

            let modifiers = parse_x11_modifiers(u16::from(xev.state));
            let keysym = self.keymap.lookup_keysym(xev.detail, modifiers);
            let keycode = normalize_x11_keycode(xev.detail);

            let resp = session
                .client
                .key_event(keycode, keysym, modifiers, pressed);
            let actions = session.preedit.plan_response(&resp);
            let bypass_xev = (!resp.handled).then(|| key_event_to_xim(&xev));
            session.sync.enqueue_response_ops(actions, bypass_xev, true);
        }
    }
}

impl<C: HasConnection> ServerHandler<X11rbServer<C>> for XimHandler {
    type InputStyleArray = [InputStyle; 2];
    type InputContextData = IcData;

    fn new_ic_data(
        &mut self,
        _server: &mut X11rbServer<C>,
        _input_style: InputStyle,
    ) -> Result<Self::InputContextData, ServerError> {
        Ok(IcData)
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
        let key = self.ic_key(user_ic);
        let style = user_ic.ic.input_style();
        let spot = user_ic.ic.preedit_spot();

        let mut session = IcSession::new(user_ic.ic.client_win(), style);
        if let Err(err) = session.client.connect() {
            log_warn!("XIM CreateIC lazy-connect failed (will Fail-Open): {err}");
        }
        if spot.x != 0 || spot.y != 0 {
            let _ = session
                .client
                .set_cursor_rect(i32::from(spot.x), i32::from(spot.y), 0, 0);
        }
        let supports_callbacks = session.preedit.supports_callbacks();
        self.sessions.insert(key, session);

        // Keep client->server forwarding asynchronous (`synchronous_event_mask = 0`)
        // so clients never deadlock inside `XFilterEvent` while answering server-driven
        // `XIM_COMMIT(synchronous=true)` / `XIM_FORWARD_EVENT(SYNCHRONOUS)` barriers.
        server.set_event_mask(&user_ic.ic, XIM_KEY_EVENT_MASK, 0)?;
        log_info!(
            "CreateIC style={style:?} callbacks={supports_callbacks} spot=({}, {})",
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
        let client_win = user_ic.ic.client_win();
        let im_id = user_ic.ic.input_method_id().get();
        let ic_id = user_ic.ic.input_context_id().get();
        // Removing the session drops `InputClient` (sending DestroyContext to daemon)
        // and discards any in-flight sync state cleanly.
        self.sessions.retain(|key, session| {
            !(session.client_win == client_win
                && key.input_method_id == im_id
                && key.input_context_id == ic_id)
        });
        log_info!("DestroyIC");
        Ok(())
    }

    fn handle_reset_ic(
        &mut self,
        server: &mut X11rbServer<C>,
        user_ic: &mut UserInputContext<Self::InputContextData>,
    ) -> Result<String, ServerError> {
        let Some(key) = self.find_session_key(user_ic) else {
            return Ok(String::new());
        };
        let Some(session) = self.sessions.get_mut(&key) else {
            return Ok(String::new());
        };

        session.sync.clear_all();
        let resp = session.client.reset();
        let client_win = session.client_win;
        if let Some(clear_plan) = session.preedit.reset() {
            for req in expand_preedit_plan(key.input_method_id, key.input_context_id, &clear_plan) {
                server.send_req(client_win, req)?;
            }
        }
        // Return the flushed commit string via XIM_RESET_IC_REPLY without double-committing.
        Ok(resp.commit.unwrap_or_default())
    }

    fn handle_set_focus(
        &mut self,
        _server: &mut X11rbServer<C>,
        user_ic: &mut UserInputContext<Self::InputContextData>,
    ) -> Result<(), ServerError> {
        if let Some(key) = self.find_session_key(user_ic) {
            if let Some(session) = self.sessions.get_mut(&key) {
                let _ = session.client.focus_in();
            }
        }
        Ok(())
    }

    fn handle_unset_focus(
        &mut self,
        server: &mut X11rbServer<C>,
        user_ic: &mut UserInputContext<Self::InputContextData>,
    ) -> Result<(), ServerError> {
        let Some(key) = self.find_session_key(user_ic) else {
            return Ok(());
        };
        let Some(session) = self.sessions.get_mut(&key) else {
            return Ok(());
        };

        session.sync.clear_all();
        let resp = session.client.focus_out();
        let actions = session.preedit.plan_response(&resp);
        let client_win = session.client_win;
        // On focus loss, flush synchronously-free so an unfocused widget does not
        // hold a sync barrier waiting for a lookup that may only occur on refocus.
        session.sync.enqueue_response_ops(actions, None, false);
        let reqs = session.sync.drain_ready_requests(
            key.input_method_id,
            key.input_context_id,
            Instant::now(),
        );
        for req in reqs {
            server.send_req(client_win, req)?;
        }
        Ok(())
    }

    fn handle_set_ic_values(
        &mut self,
        _server: &mut X11rbServer<C>,
        user_ic: &mut UserInputContext<Self::InputContextData>,
    ) -> Result<(), ServerError> {
        // Forward updated SpotLocation to daemon without re-sending preedit_draw
        // (avoids GTK3 XIM echo loops when cursor moves during preedit).
        let spot = user_ic.ic.preedit_spot();
        if let Some(key) = self.find_session_key(user_ic) {
            if let Some(session) = self.sessions.get_mut(&key) {
                let _ = session
                    .client
                    .set_cursor_rect(i32::from(spot.x), i32::from(spot.y), 0, 0);
            }
        }
        Ok(())
    }

    fn handle_forward_event(
        &mut self,
        server: &mut X11rbServer<C>,
        user_ic: &mut UserInputContext<Self::InputContextData>,
        xev: &KeyPressEvent,
    ) -> Result<bool, ServerError> {
        if !matches!(xev.response_type & 0x7f, KEY_PRESS_EVENT | KEY_RELEASE_EVENT) {
            return Ok(false);
        }

        let Some(key) = self.find_session_key(user_ic) else {
            return Ok(false);
        };
        if let Some(session) = self.sessions.get_mut(&key) {
            session.sync.push_inbound(*xev);
        }
        self.drive_session(server, key, Instant::now())?;

        // Always return `Ok(true)`: `XimSession` owns all outbound `Preedit*`,
        // `XIM_COMMIT(synchronous=true)`, and `XIM_FORWARD_EVENT(SYNCHRONOUS)` framing.
        Ok(true)
    }
}
