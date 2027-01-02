//! XIM 1.0 protocol handler delegating all Hangul state to `client-sdk::InputClient`
//! while driving per-IC synchronous flow control, root-coordinate cursor translation,
//! and Fail-Open ghost-preedit recovery.

use std::collections::HashMap;
use std::time::Instant;

use client_sdk::InputClient;
use protocol::ProtocolKind;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{KeyPressEvent, KEY_PRESS_EVENT, KEY_RELEASE_EVENT};
use xim::{CommitData, ErrorCode, InputStyle, Request};

use crate::keymap::{normalize_x11_keycode, X11Keymap};
use crate::log::{log_debug, log_info, log_warn};
use crate::session::{
    is_synthetic_x11_repeat_release, is_synthetic_xim_placeholder, key_event_to_xim, IcKey,
    IcSyncMachine,
};
use crate::transport::{IcInfo, TransportError, XimCallback, XimTransport};

// X11 KeyPressMask (1 << 0) | KeyReleaseMask (1 << 1)
const XIM_KEY_EVENT_MASK: u32 = (1 << 0) | (1 << 1);

// Standard XIM InputStyles advertised by Fcitx 5 / kime so GTK3, Qt, Java/JetBrains,
// Wine, xterm, Emacs, Tk, and Motif clients can all negotiate an InputContext cleanly.
// Non-`PREEDIT_CALLBACKS` styles operate commit-only while forwarding translated
// `SpotLocation` cursor coordinates to `daemon` for decoupled HUD receivers.
const SUPPORTED_INPUT_STYLES: &[InputStyle] = &[
    InputStyle::PREEDIT_CALLBACKS.union(InputStyle::STATUS_NOTHING),
    InputStyle::PREEDIT_CALLBACKS.union(InputStyle::STATUS_NONE),
    InputStyle::PREEDIT_CALLBACKS.union(InputStyle::STATUS_CALLBACKS),
    InputStyle::PREEDIT_POSITION.union(InputStyle::STATUS_NOTHING),
    InputStyle::PREEDIT_POSITION.union(InputStyle::STATUS_NONE),
    InputStyle::PREEDIT_POSITION.union(InputStyle::STATUS_CALLBACKS),
    InputStyle::PREEDIT_NOTHING.union(InputStyle::STATUS_NOTHING),
    InputStyle::PREEDIT_NOTHING.union(InputStyle::STATUS_NONE),
];

fn describe_wire_req(req: &Request) -> String {
    match req {
        Request::PreeditStart { .. } => "PreeditStart".to_string(),
        Request::PreeditDone { .. } => "PreeditDone".to_string(),
        Request::PreeditDraw {
            chg_first,
            chg_length,
            caret,
            preedit_string,
            status,
            ..
        } => format!(
            "PreeditDraw(first={chg_first}, len={chg_length}, caret={caret}, bytes={}, status={status:?})",
            preedit_string.len()
        ),
        Request::Commit { data, .. } => match data {
            CommitData::Chars {
                commited,
                syncronous,
            } => format!("Commit(bytes={}, sync={syncronous})", commited.len()),
            CommitData::Keysym { syncronous, .. } => {
                format!("Commit(keysym, sync={syncronous})")
            }
            CommitData::Both {
                commited,
                syncronous,
                ..
            } => format!(
                "Commit(both, bytes={}, sync={syncronous})",
                commited.len()
            ),
        },
        Request::ForwardEvent { flag, xev, .. } => format!(
            "ForwardEvent(type={}, detail={}, flag={flag:?})",
            xev.response_type & 0x7f,
            xev.detail
        ),
        other => format!("{other:?}"),
    }
}

struct IcSession {
    client_win: u32,
    client: InputClient,
    sync: IcSyncMachine,
}

impl IcSession {
    fn new(client_win: u32, input_style: InputStyle, sync_enabled: bool) -> Self {
        let supports_callbacks = input_style.contains(InputStyle::PREEDIT_CALLBACKS);
        Self {
            client_win,
            client: InputClient::new(ProtocolKind::Xim),
            sync: IcSyncMachine::new(supports_callbacks, sync_enabled),
        }
    }
}

pub struct XimHandler {
    keymap: X11Keymap,
    sync_enabled: bool,
    sessions: HashMap<IcKey, IcSession>,
}

impl XimHandler {
    pub fn new(keymap: X11Keymap, sync_enabled: bool) -> Self {
        Self {
            keymap,
            sync_enabled,
            sessions: HashMap::new(),
        }
    }

    pub fn reload_keymap(&mut self, conn: &impl Connection) {
        match X11Keymap::load_from_connection(conn) {
            Ok(km) => {
                self.keymap = km;
                log_info!("reloaded X11 keyboard & modifier mapping");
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

    /// Fail-open safety net for non-standard clients that ignore `XimSynFlag` /
    /// `ForwardEventFlag::SYNCHRONOUS` and never emit `XIM_SYNC_REPLY`.
    pub fn flush_expired_sync_sessions<C: Connection>(
        &mut self,
        transport: &mut XimTransport<C>,
    ) -> Result<(), TransportError> {
        let now = Instant::now();
        let expired: Vec<IcKey> = self
            .sessions
            .iter()
            .filter_map(|(&key, session)| session.sync.is_expired(now).then_some(key))
            .collect();

        for key in expired {
            if let Some(session) = self.sessions.get_mut(&key) {
                let downgraded = session.sync.on_sync_timeout();
                if downgraded {
                    log_warn!(
                        "XIM_SYNC_REPLY repeatedly timed out on im={} ic={}; downgrading IC to async mode",
                        key.input_method_id,
                        key.input_context_id
                    );
                } else {
                    log_warn!(
                        "XIM_SYNC_REPLY timeout (>100ms) on im={} ic={}; fail-open resuming session",
                        key.input_method_id,
                        key.input_context_id
                    );
                }
            }
            self.drive_session(transport, key, now)?;
        }
        Ok(())
    }

    /// Drives any IC that still has queued inbound events (such as a `KeyRelease`
    /// deferred until the end of the non-blocking X11 `poll_for_event` drain).
    pub fn drive_pending_sessions<C: Connection>(
        &mut self,
        transport: &mut XimTransport<C>,
    ) -> Result<(), TransportError> {
        let pending: Vec<IcKey> = self
            .sessions
            .iter()
            .filter_map(|(&key, session)| {
                (session.sync.has_inbound() && !session.sync.is_waiting_sync()).then_some(key)
            })
            .collect();
        let now = Instant::now();
        for key in pending {
            self.drive_session(transport, key, now)?;
        }
        Ok(())
    }

    fn forward_cursor_rect<C: Connection>(&mut self, transport: &XimTransport<C>, ic: &IcInfo) {
        let spot = &ic.preedit_spot;
        let line_space = i32::try_from(ic.line_space).unwrap_or(0);
        if spot.x == 0 && spot.y == 0 && line_space == 0 {
            return;
        }
        let (root_x, root_y) = ic
            .target_window()
            .and_then(|win| transport.translate_to_root(win, spot.x, spot.y))
            .unwrap_or((spot.x, spot.y));
        if let Some(session) = self.sessions.get_mut(&ic.key) {
            let _ =
                session
                    .client
                    .set_cursor_rect(i32::from(root_x), i32::from(root_y), 0, line_space);
        }
    }

    /// Drives an IC's outbound and inbound FIFO queues until both are empty or a
    /// synchronous wire barrier is emitted and awaits `XIM_SYNC_REPLY`.
    fn drive_session<C: Connection>(
        &mut self,
        transport: &mut XimTransport<C>,
        key: IcKey,
        now: Instant,
    ) -> Result<(), TransportError> {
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
                log_debug!(
                    "im={} ic={} -> {}",
                    key.input_method_id,
                    key.input_context_id,
                    describe_wire_req(&req)
                );
                transport.send_req(client_win, &req)?;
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

            // X11 hardware keycodes are 8..=255; `detail == 0` is a synthetic `libX11`
            // `XIM_COMMIT` placeholder that re-entered `XFilterEvent`. Bypass directly
            // without invoking `daemon` so active Hangul composition is not flushed,
            // while letting the client consume the commit string via `Xutf8LookupString`.
            if is_synthetic_xim_placeholder(&xev) {
                log_debug!(
                    "ForwardEvent im={} ic={} pressed={} detail=0 (synthetic XIM placeholder) -> bypassed",
                    key.input_method_id,
                    key.input_context_id,
                    pressed
                );
                session.sync.enqueue_key_response(
                    &protocol::KeyResponse::bypass(),
                    Some(key_event_to_xim(&xev)),
                    false,
                );
                continue;
            }

            // X11 non-detectable auto-repeat synthesizes KeyRelease(detail, T)
            // immediately before KeyPress(detail, T). Skip forwarding the fake
            // release to the daemon so HangulEngine sees continuous held repeats,
            // while still passing it asynchronously to the X11 client.
            if !pressed && is_synthetic_x11_repeat_release(&xev, session.sync.peek_inbound()) {
                session.sync.enqueue_key_response(
                    &protocol::KeyResponse::bypass(),
                    Some(key_event_to_xim(&xev)),
                    false,
                );
                continue;
            }

            let raw_state = u16::from(xev.state);
            let modifiers = self.keymap.parse_modifiers(raw_state);
            let keysym = self.keymap.lookup_keysym_with_state(xev.detail, raw_state);
            let keycode = normalize_x11_keycode(xev.detail);

            let resp = session
                .client
                .key_event(keycode, keysym, modifiers, pressed);
            log_debug!(
                "ForwardEvent im={} ic={} pressed={} keycode={} keysym=0x{:x} mods={:?} -> handled={} commit={:?} preedit={:?}",
                key.input_method_id,
                key.input_context_id,
                pressed,
                keycode,
                keysym,
                modifiers,
                resp.handled,
                resp.commit,
                resp.preedit
            );
            // If daemon disconnected mid-composition (Fail-Open), clear any stale
            // underlined preedit on the client before forwarding the bypassed key.
            let daemon_disconnected = !session.client.is_connected();
            let bypass_xev = (!resp.handled).then(|| key_event_to_xim(&xev));
            session
                .sync
                .enqueue_key_response(&resp, bypass_xev, daemon_disconnected);
        }
    }
}

impl<C: Connection> XimCallback<C> for XimHandler {
    fn input_styles(&self) -> &'static [InputStyle] {
        SUPPORTED_INPUT_STYLES
    }

    fn filter_events(&self) -> u32 {
        XIM_KEY_EVENT_MASK
    }

    fn on_connect(&mut self) {
        log_info!("XIM client connected");
    }

    fn on_create_ic(
        &mut self,
        transport: &mut XimTransport<C>,
        ic: &IcInfo,
    ) -> Result<(), TransportError> {
        if ic.locale == "C" || ic.locale == "POSIX" {
            log_warn!(
                "XIM client opened with non-UTF-8 locale '{}'; Hangul COMPOUND_TEXT commits may be dropped by libX11",
                ic.locale
            );
        }

        let mut session = IcSession::new(ic.client_win, ic.input_style, self.sync_enabled);
        if let Err(err) = session.client.connect() {
            log_warn!("XIM CreateIC lazy-connect failed (will Fail-Open): {err}");
        }
        let supports_callbacks = session.sync.supports_callbacks();
        self.sessions.insert(ic.key, session);
        self.forward_cursor_rect(transport, ic);

        // Keep client->server forwarding asynchronous (`synchronous_event_mask = 0`)
        // so clients never deadlock inside `XFilterEvent` while answering server-driven
        // `XIM_COMMIT(synchronous=true)` / `XIM_FORWARD_EVENT(SYNCHRONOUS)` barriers.
        transport.set_event_mask(ic, XIM_KEY_EVENT_MASK, 0)?;
        log_info!(
            "CreateIC style={:?} callbacks={} locale={} spot=({}, {})",
            ic.input_style,
            supports_callbacks,
            ic.locale,
            ic.preedit_spot.x,
            ic.preedit_spot.y
        );
        Ok(())
    }

    fn on_destroy_ic(&mut self, key: IcKey) {
        // Removing the session drops `InputClient` (sending DestroyContext to daemon)
        // and cleanly discards any in-flight sync state.
        if self.sessions.remove(&key).is_some() {
            log_info!(
                "DestroyIC im={} ic={}",
                key.input_method_id,
                key.input_context_id
            );
        }
    }

    fn on_reset_ic(
        &mut self,
        transport: &mut XimTransport<C>,
        ic: &IcInfo,
    ) -> Result<String, TransportError> {
        let Some(session) = self.sessions.get_mut(&ic.key) else {
            return Ok(String::new());
        };
        session.sync.clear_queues();
        let resp = session.client.reset();
        let client_win = session.client_win;
        let clear_reqs = session
            .sync
            .reset_wire_preedit(ic.key.input_method_id, ic.key.input_context_id);
        log_debug!(
            "ResetIC im={} ic={} -> commit={:?} preedit={:?} clear_reqs={:?}",
            ic.key.input_method_id,
            ic.key.input_context_id,
            resp.commit,
            resp.preedit,
            clear_reqs.iter().map(describe_wire_req).collect::<Vec<_>>()
        );
        for req in clear_reqs {
            transport.send_req(client_win, &req)?;
        }
        // Return flushed commit string via XIM_RESET_IC_REPLY without double-committing.
        Ok(resp.commit.unwrap_or_default())
    }

    fn on_set_focus(&mut self, ic: &IcInfo) {
        if let Some(session) = self.sessions.get_mut(&ic.key) {
            let _ = session.client.focus_in();
            log_debug!(
                "SetIcFocus im={} ic={} active_preedit={}",
                ic.key.input_method_id,
                ic.key.input_context_id,
                session.sync.has_active_preedit()
            );
        }
    }

    fn on_unset_focus(
        &mut self,
        transport: &mut XimTransport<C>,
        ic: &IcInfo,
    ) -> Result<(), TransportError> {
        let Some(session) = self.sessions.get_mut(&ic.key) else {
            return Ok(());
        };
        session.sync.clear_queues();
        let resp = session.client.focus_out();
        let client_win = session.client_win;
        // On focus loss, flush without arming a sync barrier so an unfocused widget
        // never waits for a lookup that may only happen when refocused.
        let force_clear = session.sync.has_active_preedit() && resp.preedit.is_none();
        session.sync.enqueue_focus_out_flush(&resp, force_clear);
        let reqs = session.sync.drain_ready_requests(
            ic.key.input_method_id,
            ic.key.input_context_id,
            Instant::now(),
        );
        log_debug!(
            "UnsetIcFocus im={} ic={} -> commit={:?} preedit={:?} force_clear={} reqs={:?}",
            ic.key.input_method_id,
            ic.key.input_context_id,
            resp.commit,
            resp.preedit,
            force_clear,
            reqs.iter().map(describe_wire_req).collect::<Vec<_>>()
        );
        for req in reqs {
            transport.send_req(client_win, &req)?;
        }
        Ok(())
    }

    fn on_set_ic_values(
        &mut self,
        transport: &mut XimTransport<C>,
        ic: &IcInfo,
    ) -> Result<(), TransportError> {
        // Forward translated SpotLocation to daemon without re-sending PreeditDraw
        // (avoids GTK3 XIM echo loops when cursor moves during preedit).
        self.forward_cursor_rect(transport, ic);
        Ok(())
    }

    fn on_forward_event(
        &mut self,
        transport: &mut XimTransport<C>,
        ic: &IcInfo,
        xev: &KeyPressEvent,
    ) -> Result<(), TransportError> {
        if !matches!(
            xev.response_type & 0x7f,
            KEY_PRESS_EVENT | KEY_RELEASE_EVENT
        ) {
            return Ok(());
        }
        let is_release = (xev.response_type & 0x7f) == KEY_RELEASE_EVENT;
        if let Some(session) = self.sessions.get_mut(&ic.key) {
            session.sync.push_inbound(*xev);
        }
        if is_release {
            // Defer KeyRelease until the non-blocking X11 event batch drains so any
            // paired synthetic auto-repeat KeyPress(detail, T) is visible via peek_inbound().
            Ok(())
        } else {
            self.drive_session(transport, ic.key, Instant::now())
        }
    }

    fn on_sync_reply(
        &mut self,
        transport: &mut XimTransport<C>,
        key: IcKey,
    ) -> Result<(), TransportError> {
        log_debug!(
            "SyncReply im={} ic={}",
            key.input_method_id,
            key.input_context_id
        );
        if let Some(session) = self.sessions.get_mut(&key) {
            session.sync.on_sync_reply();
            self.drive_session(transport, key, Instant::now())?;
        }
        Ok(())
    }

    fn on_preedit_start_reply(&mut self, key: IcKey, return_value: i32) {
        if return_value == 0 {
            if let Some(session) = self.sessions.get_mut(&key) {
                log_warn!(
                    "client rejected PreeditStart (return_value=0) on im={} ic={}; falling back to commit-only",
                    key.input_method_id,
                    key.input_context_id
                );
                session.sync.disable_preedit_callbacks();
            }
        }
    }

    fn on_xim_error(
        &mut self,
        transport: &mut XimTransport<C>,
        key: Option<IcKey>,
        code: ErrorCode,
        detail: &str,
    ) -> Result<(), TransportError> {
        log_warn!("XIM_ERROR from client: code={code:?} detail={detail:?} key={key:?}");
        if let Some(ic_key) = key {
            if let Some(session) = self.sessions.get_mut(&ic_key) {
                if session.sync.on_xim_error() {
                    self.drive_session(transport, ic_key, Instant::now())?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supported_input_styles_cover_callbacks_position_and_nothing() {
        assert!(SUPPORTED_INPUT_STYLES
            .contains(&InputStyle::PREEDIT_CALLBACKS.union(InputStyle::STATUS_NOTHING)));
        assert!(SUPPORTED_INPUT_STYLES
            .contains(&InputStyle::PREEDIT_POSITION.union(InputStyle::STATUS_NOTHING)));
        assert!(SUPPORTED_INPUT_STYLES
            .contains(&InputStyle::PREEDIT_NOTHING.union(InputStyle::STATUS_NOTHING)));
        assert!(SUPPORTED_INPUT_STYLES
            .contains(&InputStyle::PREEDIT_POSITION.union(InputStyle::STATUS_NONE)));
    }
}
