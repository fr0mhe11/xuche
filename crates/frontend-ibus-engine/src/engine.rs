//! Dynamic `/org/freedesktop/IBus/Engine/<N>` interfaces backed by `client-sdk::InputClient`.
//!
//! Each engine object path registers TWO interfaces per official IBus D-Bus spec:
//! - `org.freedesktop.IBus.Engine` (key/focus/preedit/cursor methods + signals)
//! - `org.freedesktop.IBus.Service` (`Destroy` lifecycle method)

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use client_sdk::InputClient;
use protocol::{KeyResponse, ProtocolKind};
use tokio::sync::Mutex as AsyncMutex;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, Value};
use zbus::{interface, Connection, Message, ObjectServer};

use crate::bus::WriteBatcher;
use crate::ibus_types::{
    apply_level5_modifier, build_ibus_text, is_sensitive_purpose, parse_ibus_state,
    plan_engine_actions, plan_fail_open_clear, plan_silent_reset_actions, ConsumedRepeatTracker,
    EngineAction, PlannedActions, IBUS_ENGINE_PREEDIT_COMMIT, IBUS_FORWARD_MASK, IBUS_RELEASE_MASK,
};
use crate::log::{is_debug_enabled, log_debug, log_info, log_warn};

const IBUS_ENGINE_INTERFACE: &str = "org.freedesktop.IBus.Engine";
/// Fallback timeout (1 compositor frame at 60Hz) for clients that do not emit
/// `SetCursorLocation`/`SetSurroundingText` after `CommitText` (e.g. terminals).
const DEFERRED_PREEDIT_FALLBACK: Duration = Duration::from_millis(16);

/// Identical preedit (`ㄱ` + `ㄱ`) deferred past `ProcessKeyEvent` return so Mutter
/// emits `CommitText` in `done #1` and the new preedit in `done #2`.
struct DeferredPreedit {
    generation: u64,
    text: String,
    message: Message,
}

/// Mutable per-engine state protected by a single async mutex so each
/// `ProcessKeyEvent` takes one lock and guarantees strict FIFO ordering.
struct EngineInner {
    client: Option<InputClient>,
    last_preedit: Option<String>,
    consumed_repeat: ConsumedRepeatTracker,
    level5_held: bool,
    deferred_preedit: Option<DeferredPreedit>,
    deferred_gen: u64,
    last_cursor_rect: Option<(i32, i32, i32, i32)>,
}

/// Shared per-engine state accessed by both `org.freedesktop.IBus.Engine`
/// and `org.freedesktop.IBus.Service` registered at `/org/freedesktop/IBus/Engine/<N>`.
#[derive(Clone)]
pub struct SharedEngineState {
    path: OwnedObjectPath,
    inner: Arc<AsyncMutex<EngineInner>>,
    batcher: WriteBatcher,
    /// Lock-free fast-path flag mirroring `inner.deferred_preedit.is_some()`.
    has_deferred: Arc<AtomicBool>,
    /// Tracks `IBusInputPurpose` from `SetContentType`/`ContentType` to bypass PASSWORD(8)/PIN(9) fields.
    content_purpose: Arc<AtomicU32>,
}

impl SharedEngineState {
    pub fn new(path: OwnedObjectPath, batcher: WriteBatcher) -> Self {
        Self::with_client(path, batcher, InputClient::new(ProtocolKind::Ibus))
    }

    #[cfg(test)]
    pub fn new_with_socket_dir(
        path: OwnedObjectPath,
        batcher: WriteBatcher,
        socket_dir: &std::path::Path,
    ) -> Self {
        Self::with_client(
            path,
            batcher,
            InputClient::with_socket_dir(socket_dir, ProtocolKind::Ibus),
        )
    }

    fn with_client(path: OwnedObjectPath, batcher: WriteBatcher, client: InputClient) -> Self {
        Self {
            path,
            inner: Arc::new(AsyncMutex::new(EngineInner {
                client: Some(client),
                last_preedit: None,
                consumed_repeat: ConsumedRepeatTracker::default(),
                level5_held: false,
                deferred_preedit: None,
                deferred_gen: 0,
                last_cursor_rect: None,
            })),
            batcher,
            has_deferred: Arc::new(AtomicBool::new(false)),
            content_purpose: Arc::new(AtomicU32::new(0)),
        }
    }

    async fn flush_deferred_preedit_locked(
        &self,
        inner: &mut EngineInner,
        conn: &Connection,
        expected_gen: Option<u64>,
        trigger: &str,
    ) {
        let should_flush = match inner.deferred_preedit.as_ref() {
            Some(deferred) => expected_gen.is_none_or(|g| deferred.generation == g),
            None => false,
        };
        if !should_flush {
            return;
        }
        let Some(deferred) = inner.deferred_preedit.take() else {
            return;
        };
        self.has_deferred.store(false, Ordering::Release);
        if let Err(err) = conn.send(&deferred.message).await {
            log_warn!("failed to send deferred UpdatePreeditText: {err}");
            return;
        }
        log_debug!(
            "{} DeferredPreedit ({trigger}): text={:?} visible=false->true",
            self.path,
            deferred.text
        );
        inner.last_preedit = Some(deferred.text);
    }

    async fn flush_deferred_preedit(
        &self,
        conn: &Connection,
        expected_gen: Option<u64>,
        trigger: &str,
    ) {
        if !self.has_deferred.load(Ordering::Acquire) {
            return;
        }
        let mut inner = self.inner.lock().await;
        self.flush_deferred_preedit_locked(&mut inner, conn, expected_gen, trigger)
            .await;
    }

    async fn destroy_engine(&self, object_server: &ObjectServer) {
        let removed_client = {
            let mut inner = self.inner.lock().await;
            inner.last_preedit = None;
            inner.consumed_repeat.reset();
            inner.level5_held = false;
            inner.deferred_preedit = None;
            inner.deferred_gen = inner.deferred_gen.wrapping_add(1);
            inner.last_cursor_rect = None;
            self.has_deferred.store(false, Ordering::Release);
            inner.client.take()
        };
        drop(removed_client);

        let _ = object_server.remove::<IBusEngine, _>(&self.path).await;
        let _ = object_server
            .remove::<IBusEngineService, _>(&self.path)
            .await;
        log_info!("destroyed IBus Engine {}", self.path);
    }
}

/// Pre-serializes all `EngineAction` D-Bus wire frames BEFORE transmitting the first
/// signal so `CommitText` and `UpdatePreeditText` hit `ibus-daemon` / Mutter back-to-back
/// and coalesce into a single atomic `zwp_text_input_v3.done()`.
fn build_action_messages(
    path: &ObjectPath<'_>,
    actions: &[EngineAction],
) -> zbus::fdo::Result<Vec<Message>> {
    let mut messages = Vec::with_capacity(actions.len());
    for action in actions {
        let msg = match action {
            EngineAction::Commit(text) => {
                let val = build_ibus_text(text, false).map_err(|err| {
                    zbus::fdo::Error::Failed(format!("failed to encode CommitText: {err}"))
                })?;
                Message::signal(path, IBUS_ENGINE_INTERFACE, "CommitText")
                    .and_then(|b| b.build(&(val,)))
                    .map_err(|err| {
                        zbus::fdo::Error::Failed(format!("failed to build CommitText: {err}"))
                    })?
            }
            EngineAction::UpdatePreedit {
                text,
                cursor_pos,
                visible,
                mode,
            } => {
                let val = build_ibus_text(text, *visible).map_err(|err| {
                    zbus::fdo::Error::Failed(format!("failed to encode UpdatePreeditText: {err}"))
                })?;
                Message::signal(path, IBUS_ENGINE_INTERFACE, "UpdatePreeditText")
                    .and_then(|b| b.build(&(val, *cursor_pos, *visible, *mode)))
                    .map_err(|err| {
                        zbus::fdo::Error::Failed(format!(
                            "failed to build UpdatePreeditText: {err}"
                        ))
                    })?
            }
            EngineAction::HidePreedit => {
                Message::signal(path, IBUS_ENGINE_INTERFACE, "HidePreeditText")
                    .and_then(|b| b.build(&()))
                    .map_err(|err| {
                        zbus::fdo::Error::Failed(format!("failed to build HidePreeditText: {err}"))
                    })?
            }
        };
        messages.push(msg);
    }
    Ok(messages)
}

fn build_forward_key_messages(
    path: &ObjectPath<'_>,
    keyval: u32,
    keycode: u32,
    press_state: u32,
    release_state: u32,
) -> zbus::fdo::Result<[Message; 2]> {
    let press = Message::signal(path, IBUS_ENGINE_INTERFACE, "ForwardKeyEvent")
        .and_then(|b| b.build(&(keyval, keycode, press_state)))
        .map_err(|err| {
            zbus::fdo::Error::Failed(format!("failed to build ForwardKeyEvent press: {err}"))
        })?;
    let release = Message::signal(path, IBUS_ENGINE_INTERFACE, "ForwardKeyEvent")
        .and_then(|b| b.build(&(keyval, keycode, release_state)))
        .map_err(|err| {
            zbus::fdo::Error::Failed(format!("failed to build ForwardKeyEvent release: {err}"))
        })?;
    Ok([press, release])
}

/// `org.freedesktop.IBus.Engine` interface.
pub struct IBusEngine {
    state: SharedEngineState,
}

impl IBusEngine {
    pub fn new(state: SharedEngineState) -> Self {
        Self { state }
    }

    async fn send_messages(
        &self,
        emitter: &SignalEmitter<'_>,
        messages: &[Message],
    ) -> zbus::fdo::Result<()> {
        self.state
            .batcher
            .send_batch(emitter.connection(), messages)
            .await
            .map_err(|err| {
                zbus::fdo::Error::Failed(format!("failed to send IBus Engine signal: {err}"))
            })
    }

    async fn emit_response_signals(
        &self,
        emitter: &SignalEmitter<'_>,
        inner: &mut EngineInner,
        resp: &KeyResponse,
        daemon_disconnected: bool,
    ) -> zbus::fdo::Result<(bool, bool, Vec<EngineAction>, Option<String>)> {
        // Keep a pending deferred preedit alive across benign KeyRelease bypasses;
        // cancel it only when the daemon produces a new commit/preedit or disconnects.
        if daemon_disconnected || resp.commit.is_some() || resp.preedit.is_some() {
            inner.deferred_preedit = None;
            inner.deferred_gen = inner.deferred_gen.wrapping_add(1);
            self.state.has_deferred.store(false, Ordering::Release);
        }

        let was_visible = inner.last_preedit.is_some();
        let planned = if daemon_disconnected {
            let (immediate, next_preedit) = plan_fail_open_clear(inner.last_preedit.as_deref());
            PlannedActions {
                immediate,
                next_preedit,
                deferred_preedit: None,
            }
        } else {
            plan_engine_actions(resp, inner.last_preedit.as_deref())
        };

        let messages = build_action_messages(emitter.path(), &planned.immediate)?;
        self.send_messages(emitter, &messages).await?;
        let next_visible = planned.next_preedit.is_some();
        inner.last_preedit = planned.next_preedit;

        if let Some(ref deferred_text) = planned.deferred_preedit {
            let deferred_action = EngineAction::UpdatePreedit {
                cursor_pos: deferred_text.chars().count() as u32,
                text: deferred_text.clone(),
                visible: true,
                mode: IBUS_ENGINE_PREEDIT_COMMIT,
            };
            let mut deferred_msgs = build_action_messages(emitter.path(), &[deferred_action])?;
            if let Some(message) = deferred_msgs.pop() {
                inner.deferred_gen = inner.deferred_gen.wrapping_add(1);
                let generation = inner.deferred_gen;
                inner.deferred_preedit = Some(DeferredPreedit {
                    generation,
                    text: deferred_text.clone(),
                    message,
                });
                self.state.has_deferred.store(true, Ordering::Release);
                let state = self.state.clone();
                let conn = emitter.connection().clone();
                tokio::spawn(async move {
                    tokio::time::sleep(DEFERRED_PREEDIT_FALLBACK).await;
                    state
                        .flush_deferred_preedit(&conn, Some(generation), "FallbackTimer")
                        .await;
                });
            }
        }

        Ok((
            was_visible,
            next_visible,
            planned.immediate,
            planned.deferred_preedit,
        ))
    }

    async fn emit_silent_reset_signals(
        &self,
        emitter: &SignalEmitter<'_>,
        inner: &mut EngineInner,
        resp: &KeyResponse,
        reason: &str,
    ) -> zbus::fdo::Result<()> {
        let pending_deferred = inner.deferred_preedit.take();
        inner.deferred_gen = inner.deferred_gen.wrapping_add(1);
        self.state.has_deferred.store(false, Ordering::Release);

        let was_visible = inner.last_preedit.is_some();
        let (mut actions, next_preedit) =
            plan_silent_reset_actions(resp, inner.last_preedit.as_deref());
        // If Reset fires before a deferred identical preedit was shown on the client,
        // ibus-daemon does not have it cached for client_commit_preedit, so commit it here.
        if reason == "Reset" {
            if let Some(deferred) = pending_deferred {
                actions.insert(0, EngineAction::Commit(deferred.text));
            }
        }
        let next_visible = next_preedit.is_some();
        log_debug!(
            "{} {reason}: visible={}->{} actions={actions:?}",
            self.state.path,
            was_visible,
            next_visible
        );
        let messages = build_action_messages(emitter.path(), &actions)?;
        self.send_messages(emitter, &messages).await?;
        inner.last_preedit = next_preedit;
        Ok(())
    }

    async fn silent_reset(
        &self,
        emitter: &SignalEmitter<'_>,
        reason: &str,
    ) -> zbus::fdo::Result<()> {
        let mut inner = self.state.inner.lock().await;
        inner.consumed_repeat.reset();
        inner.level5_held = false;
        inner.last_cursor_rect = None;
        let resp = inner
            .client
            .as_mut()
            .map_or_else(KeyResponse::bypass, InputClient::reset);

        self.emit_silent_reset_signals(emitter, &mut inner, &resp, reason)
            .await
    }

    async fn apply_content_type(
        &self,
        purpose: u32,
        hints: u32,
        emitter: &SignalEmitter<'_>,
        source: &str,
    ) {
        log_debug!(
            "{} {source}: purpose={purpose} hints=0x{hints:x}",
            self.state.path
        );
        let prev = self.state.content_purpose.swap(purpose, Ordering::Relaxed);
        if !is_sensitive_purpose(prev) && is_sensitive_purpose(purpose) {
            let _ = self.silent_reset(emitter, source).await;
        }
    }
}

/// `spawn = false` preserves strict D-Bus wire FIFO ordering across `FocusOut`,
/// `Reset`, `FocusIn`, `SetCursorLocation`, `SetSurroundingText`, and
/// `ProcessKeyEvent` without per-call task spawn jitter.
#[interface(name = "org.freedesktop.IBus.Engine", spawn = false)]
impl IBusEngine {
    #[zbus(name = "ProcessKeyEvent")]
    async fn process_key_event(
        &self,
        keyval: u32,
        keycode: u32,
        state: u32,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<bool> {
        // Never re-process keys already forwarded by IBus (prevents feedback loops).
        if state & IBUS_FORWARD_MASK != 0 {
            log_debug!(
                "{} ProcessKeyEvent: bypassed (IBUS_FORWARD_MASK keyval=0x{keyval:x} keycode={keycode} state=0x{state:x})",
                self.state.path
            );
            return Ok(false);
        }

        // Password (8) and PIN (9) fields MUST always bypass IME processing immediately.
        let purpose = self.state.content_purpose.load(Ordering::Relaxed);
        if is_sensitive_purpose(purpose) {
            let mut inner = self.state.inner.lock().await;
            inner.consumed_repeat.reset();
            inner.level5_held = false;
            log_debug!(
                "{} ProcessKeyEvent: bypassed (sensitive purpose={purpose})",
                self.state.path
            );
            return Ok(false);
        }

        let started_at = is_debug_enabled().then(Instant::now);
        let (mut modifiers, pressed) = parse_ibus_state(state);

        // Hold single engine lock across Level5 tracking + IPC + signal emission to guarantee FIFO order.
        // Calling `InputClient` directly on `current_thread` avoids `spawn_blocking` OS
        // thread-pool wakeups (~100us-3.7ms jitter) while keeping its 50ms Fail-Open timeout.
        let mut inner = self.state.inner.lock().await;
        apply_level5_modifier(&mut inner.level5_held, keyval, pressed, &mut modifiers);
        let (resp, daemon_disconnected) = match inner.client.as_mut() {
            Some(client) => {
                let resp = client.key_event(keycode, keyval, modifiers, pressed);
                let disconnected = !client.is_connected();
                (resp, disconnected)
            }
            None => (KeyResponse::bypass(), true),
        };

        // Emit pre-marshaled CommitText / UpdatePreeditText BEFORE returning `handled`.
        let (was_visible, next_visible, actions, deferred_preedit) = self
            .emit_response_signals(&emitter, &mut inner, &resp, daemon_disconnected)
            .await?;

        let forward_repeat = if daemon_disconnected {
            inner.consumed_repeat.reset();
            false
        } else {
            inner
                .consumed_repeat
                .on_key_result(keycode, keyval, pressed, resp.handled)
        };

        if forward_repeat {
            let press_state = (state & !IBUS_RELEASE_MASK) | IBUS_FORWARD_MASK;
            let release_state = press_state | IBUS_RELEASE_MASK;
            let msgs = build_forward_key_messages(
                emitter.path(),
                keyval,
                keycode,
                press_state,
                release_state,
            )?;
            self.send_messages(&emitter, &msgs).await?;
            let dt_us = started_at.map_or(0, |t| t.elapsed().as_micros());
            log_debug!(
                "{} ProcessKeyEvent: keyval=0x{keyval:x} keycode={keycode} state=0x{state:x} mods={modifiers:?} pressed={pressed} dt={dt_us}us -> forwarded repeat (PRESS+RELEASE) visible={was_visible}->{next_visible}",
                self.state.path
            );
            return Ok(true);
        }

        let dt_us = started_at.map_or(0, |t| t.elapsed().as_micros());
        log_debug!(
            "{} ProcessKeyEvent: keyval=0x{keyval:x} keycode={keycode} state=0x{state:x} mods={modifiers:?} pressed={pressed} disconnected={daemon_disconnected} dt={dt_us}us -> handled={} commit={:?} preedit={:?} visible={was_visible}->{next_visible} actions={actions:?} deferred={deferred_preedit:?}",
            self.state.path,
            resp.handled,
            resp.commit,
            resp.preedit
        );
        Ok(resp.handled)
    }

    #[zbus(name = "FocusIn")]
    async fn focus_in(&self) {
        log_debug!("{} FocusIn", self.state.path);
        let mut inner = self.state.inner.lock().await;
        inner.level5_held = false;
        if let Some(client) = inner.client.as_mut() {
            client.focus_in();
        }
    }

    #[zbus(name = "FocusOut")]
    async fn focus_out(
        &self,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        // Reset content purpose & held-repeat state on focus loss.
        self.state.content_purpose.store(0, Ordering::Relaxed);

        let mut inner = self.state.inner.lock().await;
        inner.consumed_repeat.reset();
        inner.level5_held = false;
        inner.last_cursor_rect = None;
        let resp = inner
            .client
            .as_mut()
            .map_or_else(KeyResponse::bypass, InputClient::focus_out);

        self.emit_silent_reset_signals(&emitter, &mut inner, &resp, "FocusOut")
            .await
    }

    #[zbus(name = "Reset")]
    async fn reset(
        &self,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        self.silent_reset(&emitter, "Reset").await
    }

    #[zbus(name = "Enable")]
    async fn enable(&self, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) {
        self.state.inner.lock().await.level5_held = false;
        log_info!("enabled IBus Engine {}", self.state.path);
        // Notify ibus-daemon / client on engine activation so SetSurroundingText
        // starts flowing immediately even when switching engines mid-focus.
        let _ = Self::require_surrounding_text(&emitter).await;
    }

    #[zbus(name = "Disable")]
    async fn disable(
        &self,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        self.state.content_purpose.store(0, Ordering::Relaxed);
        self.silent_reset(&emitter, "Disable").await?;
        log_info!("disabled IBus Engine {}", self.state.path);
        Ok(())
    }

    #[zbus(name = "SetCapabilities")]
    async fn set_capabilities(&self, caps: u32) {
        log_debug!("{} SetCapabilities: caps=0x{caps:x}", self.state.path);
    }

    #[zbus(name = "SetCursorLocation")]
    async fn set_cursor_location(
        &self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) {
        let mut inner = self.state.inner.lock().await;
        if self.state.has_deferred.load(Ordering::Acquire) {
            self.state
                .flush_deferred_preedit_locked(
                    &mut inner,
                    emitter.connection(),
                    None,
                    "SetCursorLocation",
                )
                .await;
        }
        let rect = (x, y, w, h);
        if inner.last_cursor_rect == Some(rect) {
            return;
        }
        inner.last_cursor_rect = Some(rect);
        if let Some(client) = inner.client.as_mut() {
            client.set_cursor_rect(x, y, w, h);
        }
    }

    #[zbus(name = "SetContentType")]
    async fn set_content_type(
        &self,
        purpose: u32,
        hints: u32,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) {
        self.apply_content_type(purpose, hints, &emitter, "SetContentType")
            .await;
    }

    /// Official `ibus-daemon` delivers content type via `Properties.Set("ContentType", (uu))`.
    #[zbus(property, name = "ContentType")]
    async fn set_content_type_property(
        &self,
        content_type: (u32, u32),
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) {
        self.apply_content_type(content_type.0, content_type.1, &emitter, "ContentType")
            .await;
    }

    /// Queried by `ibus-daemon` (`bus_engine_proxy_new`) to enable forwarding
    /// `SetSurroundingText` callbacks so deferred identical preedits flush in 1–4ms
    /// instead of falling back to the 16ms 1-frame timer.
    #[zbus(property)]
    async fn active_surrounding_text(&self) -> bool {
        true
    }

    /// Queried by `ibus-daemon` on engine startup; we use standard `FocusIn`/`FocusOut`.
    #[zbus(property)]
    async fn focus_id(&self) -> bool {
        false
    }

    #[zbus(name = "SetSurroundingText")]
    async fn set_surrounding_text(
        &self,
        _text: Value<'_>,
        _cursor_pos: u32,
        _anchor_pos: u32,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) {
        self.state
            .flush_deferred_preedit(emitter.connection(), None, "SetSurroundingText")
            .await;
    }

    #[zbus(name = "PropertyActivate")]
    async fn property_activate(&self, _prop_name: &str, _prop_state: u32) {}

    #[zbus(signal, name = "CommitText")]
    pub async fn commit_text(emitter: &SignalEmitter<'_>, text: Value<'_>) -> zbus::Result<()>;

    /// Official `org.freedesktop.IBus.Engine.UpdatePreeditText` MUST be 4 args `(vubu)`.
    #[zbus(signal, name = "UpdatePreeditText")]
    pub async fn update_preedit_text(
        emitter: &SignalEmitter<'_>,
        text: Value<'_>,
        cursor_pos: u32,
        visible: bool,
        mode: u32,
    ) -> zbus::Result<()>;

    #[zbus(signal, name = "HidePreeditText")]
    pub async fn hide_preedit_text(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    /// Official `org.freedesktop.IBus.Engine.ForwardKeyEvent` signature `(uuu)`.
    #[zbus(signal, name = "ForwardKeyEvent")]
    pub async fn forward_key_event(
        emitter: &SignalEmitter<'_>,
        keyval: u32,
        keycode: u32,
        state: u32,
    ) -> zbus::Result<()>;

    #[zbus(signal, name = "RequireSurroundingText")]
    pub async fn require_surrounding_text(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

/// `org.freedesktop.IBus.Service` interface registered on `/org/freedesktop/IBus/Engine/<N>`.
///
/// Per official IBus spec, `Destroy()` is defined on `org.freedesktop.IBus.Service`,
/// NOT on `org.freedesktop.IBus.Engine`.
pub struct IBusEngineService {
    state: SharedEngineState,
}

impl IBusEngineService {
    pub fn new(state: SharedEngineState) -> Self {
        Self { state }
    }
}

#[interface(name = "org.freedesktop.IBus.Service", spawn = false)]
impl IBusEngineService {
    #[zbus(name = "Destroy")]
    async fn destroy(&self, #[zbus(object_server)] object_server: &ObjectServer) {
        self.state.destroy_engine(object_server).await;
    }
}

#[cfg(test)]
mod tests {
    use zbus::object_server::Interface;

    use super::*;

    fn introspect_xml(iface: &impl Interface) -> String {
        let mut xml = String::new();
        iface.introspect_to_writer(&mut xml, 0);
        xml
    }

    #[test]
    fn engine_and_service_interfaces_match_official_ibus_contract() {
        let path = OwnedObjectPath::try_from("/org/freedesktop/IBus/Engine/1").expect("valid path");
        let state = SharedEngineState::new(path, WriteBatcher::new());
        let engine = IBusEngine::new(state.clone());
        let service = IBusEngineService::new(state);
        assert!(!engine.spawn_tasks_for_methods());
        assert!(!service.spawn_tasks_for_methods());

        let engine_xml = introspect_xml(&engine);
        assert!(engine_xml.contains(r#"interface name="org.freedesktop.IBus.Engine""#));
        assert!(engine_xml.contains(r#"method name="ProcessKeyEvent""#));
        assert!(engine_xml.contains(r#"method name="SetContentType""#));
        assert!(engine_xml.contains(r#"method name="SetSurroundingText""#));
        assert!(engine_xml.contains(r#"method name="PropertyActivate""#));
        assert!(engine_xml.contains(r#"signal name="RequireSurroundingText""#));
        assert!(
            engine_xml.contains(r#"property name="ActiveSurroundingText" type="b" access="read""#)
        );
        assert!(engine_xml.contains(r#"property name="FocusId" type="b" access="read""#));
        assert!(engine_xml.contains(r#"property name="ContentType" type="(uu)" access="write""#));
        // Destroy MUST live on org.freedesktop.IBus.Service, NOT org.freedesktop.IBus.Engine.
        assert!(!engine_xml.contains(r#"method name="Destroy""#));

        // UpdatePreeditText signal MUST have exact 4-argument signature (vubu).
        let update_pos = engine_xml
            .find(r#"signal name="UpdatePreeditText""#)
            .expect("UpdatePreeditText signal present");
        let update_block = &engine_xml[update_pos..];
        let end_pos = update_block.find("</signal>").expect("closing signal tag");
        let sig_args: Vec<&str> = update_block[..end_pos]
            .lines()
            .filter_map(|line| {
                let start = line.find(r#"type=""#)? + 6;
                let rest = &line[start..];
                let end = rest.find('"')?;
                Some(&rest[..end])
            })
            .collect();
        assert_eq!(sig_args, vec!["v", "u", "b", "u"]);

        // ForwardKeyEvent signal MUST have exact 3-argument signature (uuu).
        let fwd_pos = engine_xml
            .find(r#"signal name="ForwardKeyEvent""#)
            .expect("ForwardKeyEvent signal present");
        let fwd_block = &engine_xml[fwd_pos..];
        let fwd_end = fwd_block.find("</signal>").expect("closing signal tag");
        let fwd_args: Vec<&str> = fwd_block[..fwd_end]
            .lines()
            .filter_map(|line| {
                let start = line.find(r#"type=""#)? + 6;
                let rest = &line[start..];
                let end = rest.find('"')?;
                Some(&rest[..end])
            })
            .collect();
        assert_eq!(fwd_args, vec!["u", "u", "u"]);

        let service_xml = introspect_xml(&service);
        assert!(service_xml.contains(r#"interface name="org.freedesktop.IBus.Service""#));
        assert!(service_xml.contains(r#"method name="Destroy""#));
    }

    #[test]
    fn pre_marshaled_signal_messages_have_exact_ibus_signatures() {
        let path = ObjectPath::try_from("/org/freedesktop/IBus/Engine/1").expect("valid path");
        let actions = vec![
            EngineAction::Commit("ㄱ".into()),
            EngineAction::UpdatePreedit {
                text: "ㄴ".into(),
                cursor_pos: 1,
                visible: true,
                mode: 1,
            },
            EngineAction::HidePreedit,
        ];
        let msgs = build_action_messages(&path, &actions).expect("build action messages");
        assert_eq!(msgs.len(), 3);
        assert_eq!(
            msgs[0].header().member().map(|m| m.as_str()),
            Some("CommitText")
        );
        assert_eq!(msgs[0].header().signature().to_string_no_parens(), "v");
        assert_eq!(
            msgs[1].header().member().map(|m| m.as_str()),
            Some("UpdatePreeditText")
        );
        // Wire header signature (outer parens stripped per D-Bus spec) MUST be flat 4-arg "vubu".
        assert_eq!(msgs[1].header().signature().to_string_no_parens(), "vubu");
        let (_text, cursor_pos, visible, mode): (zbus::zvariant::OwnedValue, u32, bool, u32) =
            msgs[1].body().deserialize().expect("deserialize vubu body");
        assert_eq!((cursor_pos, visible, mode), (1, true, 1));
        assert_eq!(
            msgs[2].header().member().map(|m| m.as_str()),
            Some("HidePreeditText")
        );
        assert_eq!(msgs[2].header().signature().to_string_no_parens(), "");

        let fwd = build_forward_key_messages(
            &path,
            0xff08,
            14,
            IBUS_FORWARD_MASK,
            IBUS_FORWARD_MASK | IBUS_RELEASE_MASK,
        )
        .expect("build forward key messages");
        assert_eq!(fwd[0].header().signature().to_string_no_parens(), "uuu");
        assert_eq!(fwd[1].header().signature().to_string_no_parens(), "uuu");
    }

    mod dbus_e2e {
        use std::collections::HashMap;
        use std::future::Future;
        use std::io;
        use std::os::fd::BorrowedFd;
        use std::path::PathBuf;
        use std::pin::Pin;
        use std::sync::atomic::{AtomicU64, Ordering};

        use config::{Config, HangulLayout};
        use protocol::keycode::*;
        use protocol::InputMode;
        use tokio::net::UnixStream;
        use tokio::sync::mpsc;
        use zbus::connection::socket::{BoxedSplit, Socket, WriteHalf};
        use zbus::connection::Builder;
        use zbus::fdo::ConnectionCredentials;
        use zbus::message::Type as MessageType;
        use zbus::zvariant::OwnedValue;
        use zbus::{Connection, Guid, Message};

        use crate::ibus_types::IBUS_ENGINE_PREEDIT_CLEAR;

        use super::*;

        static DBUS_TEST_COUNTER: AtomicU64 = AtomicU64::new(1);
        const ENGINE_PATH: &str = "/org/freedesktop/IBus/Engine/1";

        #[derive(Debug, PartialEq, Eq)]
        enum CapturedSignal {
            RequireSurroundingText,
            CommitText(String),
            UpdatePreeditText {
                text: String,
                cursor_pos: u32,
                visible: bool,
                mode: u32,
            },
            HidePreeditText,
            ForwardKeyEvent {
                keyval: u32,
                keycode: u32,
                state: u32,
            },
        }

        #[derive(Debug)]
        struct RecordingWriteHalf<W> {
            inner: W,
            signals_tx: mpsc::UnboundedSender<Message>,
        }

        impl<W: WriteHalf> WriteHalf for RecordingWriteHalf<W> {
            fn send_message<'life0, 'life1, 'async_trait>(
                &'life0 mut self,
                msg: &'life1 Message,
            ) -> Pin<Box<dyn Future<Output = zbus::Result<()>> + Send + 'async_trait>>
            where
                'life0: 'async_trait,
                'life1: 'async_trait,
                Self: 'async_trait,
            {
                if msg.message_type() == MessageType::Signal {
                    let _ = self.signals_tx.send(msg.clone());
                }
                self.inner.send_message(msg)
            }

            fn sendmsg<'life0, 'life1, 'life2, 'life3, 'async_trait>(
                &'life0 mut self,
                buffer: &'life1 [u8],
                fds: &'life2 [BorrowedFd<'life3>],
            ) -> Pin<Box<dyn Future<Output = io::Result<usize>> + Send + 'async_trait>>
            where
                'life0: 'async_trait,
                'life1: 'async_trait,
                'life2: 'async_trait,
                'life3: 'async_trait,
                Self: 'async_trait,
            {
                self.inner.sendmsg(buffer, fds)
            }

            fn close<'life0, 'async_trait>(
                &'life0 mut self,
            ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'async_trait>>
            where
                'life0: 'async_trait,
                Self: 'async_trait,
            {
                self.inner.close()
            }

            fn can_pass_unix_fd(&self) -> bool {
                self.inner.can_pass_unix_fd()
            }

            fn peer_credentials<'life0, 'async_trait>(
                &'life0 mut self,
            ) -> Pin<
                Box<dyn Future<Output = io::Result<ConnectionCredentials>> + Send + 'async_trait>,
            >
            where
                'life0: 'async_trait,
                Self: 'async_trait,
            {
                self.inner.peer_credentials()
            }
        }

        fn extract_ibus_text(val: OwnedValue) -> String {
            let (tag, _attrs, text, _attr_list): (
                String,
                HashMap<String, OwnedValue>,
                String,
                OwnedValue,
            ) = val.try_into().expect("valid IBusText (sa{sv}sv)");
            assert_eq!(tag, "IBusText");
            text
        }

        fn decode_signal(msg: Message) -> CapturedSignal {
            let member = msg
                .header()
                .member()
                .map(|m| m.as_str().to_string())
                .expect("signal member");
            match member.as_str() {
                "RequireSurroundingText" => CapturedSignal::RequireSurroundingText,
                "HidePreeditText" => CapturedSignal::HidePreeditText,
                "CommitText" => {
                    let text_val: OwnedValue = msg.body().deserialize().expect("CommitText body");
                    CapturedSignal::CommitText(extract_ibus_text(text_val))
                }
                "UpdatePreeditText" => {
                    let (text_val, cursor_pos, visible, mode): (OwnedValue, u32, bool, u32) =
                        msg.body().deserialize().expect("UpdatePreeditText body");
                    CapturedSignal::UpdatePreeditText {
                        text: extract_ibus_text(text_val),
                        cursor_pos,
                        visible,
                        mode,
                    }
                }
                "ForwardKeyEvent" => {
                    let (keyval, keycode, state): (u32, u32, u32) =
                        msg.body().deserialize().expect("ForwardKeyEvent body");
                    CapturedSignal::ForwardKeyEvent {
                        keyval,
                        keycode,
                        state,
                    }
                }
                other => panic!("unexpected IBus Engine signal: {other}"),
            }
        }

        struct DbusHarness {
            dir: PathBuf,
            daemon_stop: Option<tokio::sync::oneshot::Sender<()>>,
            daemon_thread: Option<std::thread::JoinHandle<()>>,
            _server_conn: Connection,
            client_conn: Connection,
            signals_rx: mpsc::UnboundedReceiver<Message>,
        }

        impl DbusHarness {
            async fn start(name: &str, cfg: Config) -> Self {
                let id = DBUS_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
                let dir = std::env::temp_dir().join(format!(
                    "xuche-ibus-dbus-{name}-{}-{id}",
                    std::process::id()
                ));
                let _ = std::fs::remove_dir_all(&dir);
                std::fs::create_dir_all(&dir).expect("create temp dir");

                // Mirror production: run `daemon` on its own dedicated runtime/thread so
                // `IBusEngine`'s synchronous `InputClient` IPC never shares a worker thread
                // with `daemon`'s socket accept/read loop.
                let (ready_tx, ready_rx) = std::sync::mpsc::channel();
                let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
                let daemon_dir = dir.clone();
                let daemon_thread = std::thread::spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("build daemon runtime");
                    rt.block_on(async move {
                        let running = daemon::start_server(&daemon_dir, cfg).expect("start daemon");
                        let _ = ready_tx.send(());
                        let _ = stop_rx.await;
                        running.shutdown().await;
                    });
                });
                ready_rx.recv().expect("daemon ready");

                let (server_stream, client_stream) =
                    UnixStream::pair().expect("create unix stream pair");
                let (signals_tx, signals_rx) = mpsc::unbounded_channel();

                let path = OwnedObjectPath::try_from(ENGINE_PATH).expect("valid object path");
                let state =
                    SharedEngineState::new_with_socket_dir(path.clone(), WriteBatcher::new(), &dir);
                let engine = IBusEngine::new(state.clone());
                let service = IBusEngineService::new(state);
                let guid = Guid::from_static_str("0123456789abcdef0123456789abcdef")
                    .expect("static dbus guid");

                let (read, write) = server_stream.split().take();
                let server_socket = BoxedSplit::new(
                    Box::new(read),
                    Box::new(RecordingWriteHalf {
                        inner: write,
                        signals_tx,
                    }),
                );
                let server_fut = Builder::socket(server_socket)
                    .server(guid)
                    .expect("server guid")
                    .p2p()
                    .serve_at(path.clone(), engine)
                    .expect("serve IBusEngine")
                    .serve_at(path, service)
                    .expect("serve IBusEngineService")
                    .build();
                let client_fut = Builder::unix_stream(client_stream).p2p().build();

                let (server_conn, client_conn) =
                    tokio::try_join!(server_fut, client_fut).expect("p2p dbus handshake");

                Self {
                    dir,
                    daemon_stop: Some(stop_tx),
                    daemon_thread: Some(daemon_thread),
                    _server_conn: server_conn,
                    client_conn,
                    signals_rx,
                }
            }

            async fn call_void(&self, method: &str) {
                self.client_conn
                    .call_method(
                        None::<&str>,
                        ENGINE_PATH,
                        Some(IBUS_ENGINE_INTERFACE),
                        method,
                        &(),
                    )
                    .await
                    .expect("dbus void method call");
            }

            async fn process_key(&self, keyval: u32, keycode: u32, state: u32) -> bool {
                let reply = self
                    .client_conn
                    .call_method(
                        None::<&str>,
                        ENGINE_PATH,
                        Some(IBUS_ENGINE_INTERFACE),
                        "ProcessKeyEvent",
                        &(keyval, keycode, state),
                    )
                    .await
                    .expect("ProcessKeyEvent call");
                reply.body().deserialize().expect("ProcessKeyEvent bool")
            }

            async fn set_content_type(&self, purpose: u32, hints: u32) {
                self.client_conn
                    .call_method(
                        None::<&str>,
                        ENGINE_PATH,
                        Some(IBUS_ENGINE_INTERFACE),
                        "SetContentType",
                        &(purpose, hints),
                    )
                    .await
                    .expect("SetContentType call");
            }

            async fn set_surrounding_text(&self, text: &str, cursor_pos: u32, anchor_pos: u32) {
                let ibus_text = build_ibus_text(text, false).expect("build surrounding text");
                self.client_conn
                    .call_method(
                        None::<&str>,
                        ENGINE_PATH,
                        Some(IBUS_ENGINE_INTERFACE),
                        "SetSurroundingText",
                        &(ibus_text, cursor_pos, anchor_pos),
                    )
                    .await
                    .expect("SetSurroundingText call");
            }

            fn take_signals(&mut self) -> Vec<CapturedSignal> {
                let mut out = Vec::new();
                while let Ok(msg) = self.signals_rx.try_recv() {
                    out.push(decode_signal(msg));
                }
                out
            }

            async fn shutdown(mut self) {
                if let Some(tx) = self.daemon_stop.take() {
                    let _ = tx.send(());
                }
                if let Some(handle) = self.daemon_thread.take() {
                    let _ = handle.join();
                }
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn ibus_dbus_e2e_sebeolsik_390_uk_qwerty_and_atomic_literal_signals() {
            let cfg = Config {
                layout: HangulLayout::Sebeolsik390,
                initial_mode: InputMode::Hangul,
                ..Config::default()
            };
            let mut h = DbusHarness::start("390-uk", cfg).await;

            h.call_void("Enable").await;
            assert_eq!(
                h.take_signals(),
                vec![CapturedSignal::RequireSurroundingText]
            );
            h.call_void("FocusIn").await;

            // `k` (ㄱ) -> UpdatePreeditText("ㄱ", cursor=1, visible=true, mode=COMMIT)
            assert!(h.process_key(b'k' as u32, KEY_K, 0).await);
            assert_eq!(
                h.take_signals(),
                vec![CapturedSignal::UpdatePreeditText {
                    text: "ㄱ".into(),
                    cursor_pos: 1,
                    visible: true,
                    mode: IBUS_ENGINE_PREEDIT_COMMIT,
                }]
            );

            // `f` (ㅏ) -> UpdatePreeditText("가", cursor=1, visible=true, mode=COMMIT)
            assert!(h.process_key(b'f' as u32, KEY_F, 0).await);
            assert_eq!(
                h.take_signals(),
                vec![CapturedSignal::UpdatePreeditText {
                    text: "가".into(),
                    cursor_pos: 1,
                    visible: true,
                    mode: IBUS_ENGINE_PREEDIT_COMMIT,
                }]
            );

            // Shift+G (3-bulsik literal `/`) -> atomic [CommitText("가/"), UpdatePreeditText("", 0, false, CLEAR)]
            assert!(h.process_key(b'G' as u32, KEY_G, 1).await);
            assert_eq!(
                h.take_signals(),
                vec![
                    CapturedSignal::CommitText("가/".into()),
                    CapturedSignal::UpdatePreeditText {
                        text: String::new(),
                        cursor_pos: 0,
                        visible: false,
                        mode: IBUS_ENGINE_PREEDIT_CLEAR,
                    },
                ]
            );

            // UK QWERTY Shift+2 (`"`) with empty preedit -> ONLY CommitText("@"), no extra preedit clear!
            assert!(h.process_key(b'"' as u32, KEY_2, 1).await);
            assert_eq!(
                h.take_signals(),
                vec![CapturedSignal::CommitText("@".into())]
            );

            // PASSWORD content type (purpose=8) bypasses immediately with zero signals.
            h.set_content_type(8, 0).await;
            assert!(!h.process_key(b'k' as u32, KEY_K, 0).await);
            assert!(h.take_signals().is_empty());

            h.shutdown().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn ibus_dbus_e2e_dubeolsik_identical_repeat_deferred_preedit_and_dvorak() {
            let cfg = Config {
                layout: HangulLayout::Dubeolsik,
                initial_mode: InputMode::Hangul,
                ..Config::default()
            };
            let mut h = DbusHarness::start("dub-repeat", cfg).await;
            h.call_void("FocusIn").await;

            // Dvorak keysym `'p'` on physical KEY_R -> 1st `ㄱ`
            assert!(h.process_key(b'p' as u32, KEY_R, 0).await);
            assert_eq!(
                h.take_signals(),
                vec![CapturedSignal::UpdatePreeditText {
                    text: "ㄱ".into(),
                    cursor_pos: 1,
                    visible: true,
                    mode: IBUS_ENGINE_PREEDIT_COMMIT,
                }]
            );

            // 2nd identical `ㄱ`: synchronously emits CommitText("ㄱ") + empty clear ONLY;
            // new identical `ㄱ` preedit is deferred until SetSurroundingText ack!
            assert!(h.process_key(b'p' as u32, KEY_R, 0).await);
            assert_eq!(
                h.take_signals(),
                vec![
                    CapturedSignal::CommitText("ㄱ".into()),
                    CapturedSignal::UpdatePreeditText {
                        text: String::new(),
                        cursor_pos: 0,
                        visible: false,
                        mode: IBUS_ENGINE_PREEDIT_CLEAR,
                    },
                ]
            );

            // Client SetSurroundingText ack flushes the deferred identical preedit immediately.
            h.set_surrounding_text("ㄱ", 1, 1).await;
            assert_eq!(
                h.take_signals(),
                vec![CapturedSignal::UpdatePreeditText {
                    text: "ㄱ".into(),
                    cursor_pos: 1,
                    visible: true,
                    mode: IBUS_ENGINE_PREEDIT_COMMIT,
                }]
            );

            h.shutdown().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn ibus_dbus_e2e_backspace_hold_repeat_emits_forward_key_event_pair() {
            let cfg = Config {
                layout: HangulLayout::Sebeolsik390,
                initial_mode: InputMode::Hangul,
                ..Config::default()
            };
            let mut h = DbusHarness::start("bksp-repeat", cfg).await;
            h.call_void("FocusIn").await;

            // Compose `ㄱ`, then hold BackSpace past empty preedit.
            assert!(h.process_key(b'k' as u32, KEY_K, 0).await);
            let _ = h.take_signals();

            // BackSpace press #1 clears preedit (handled=true).
            assert!(h.process_key(0xff08, KEY_BACKSPACE, 0).await);
            assert_eq!(
                h.take_signals(),
                vec![CapturedSignal::UpdatePreeditText {
                    text: String::new(),
                    cursor_pos: 0,
                    visible: false,
                    mode: IBUS_ENGINE_PREEDIT_CLEAR,
                }]
            );

            // BackSpace repeat tick #2 transitions handled true->false:
            // emits balanced ForwardKeyEvent(PRESS+RELEASE) with raw evdev keycode 14.
            assert!(h.process_key(0xff08, KEY_BACKSPACE, 0).await);
            assert_eq!(
                h.take_signals(),
                vec![
                    CapturedSignal::ForwardKeyEvent {
                        keyval: 0xff08,
                        keycode: KEY_BACKSPACE,
                        state: IBUS_FORWARD_MASK,
                    },
                    CapturedSignal::ForwardKeyEvent {
                        keyval: 0xff08,
                        keycode: KEY_BACKSPACE,
                        state: IBUS_FORWARD_MASK | IBUS_RELEASE_MASK,
                    },
                ]
            );

            // Forwarded BackSpace re-entering ProcessKeyEvent with IBUS_FORWARD_MASK bypasses.
            assert!(
                !h.process_key(0xff08, KEY_BACKSPACE, IBUS_FORWARD_MASK)
                    .await
            );
            assert!(h.take_signals().is_empty());

            h.shutdown().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn ibus_dbus_e2e_mod3_scrolllock_and_level5_toggle_chord_and_lifecycle_reset() {
            use crate::ibus_types::IBUS_SHIFT_MASK;

            // 1. Raw Mod3 (1 << 5, e.g. ScrollLock) must NOT block Hangul or Shift+Space,
            //    while explicit ISO_Level5_Shift + key flushes & bypasses and resets on lifecycle.
            let cfg_release = Config::from_toml_str(
                r#"
initial_mode = "hangul"
toggle_keys = ["Hangul", "Shift+Space", "ISO_Level5_Shift"]
toggle_modifier_on_release = true
"#,
            )
            .expect("parse Level5 release-toggle config");
            let mut h = DbusHarness::start("level5-mod3-rel", cfg_release).await;
            h.call_void("FocusIn").await;

            // Raw Mod3 (ScrollLock = 1 << 5) active: Hangul still composes and Shift+Space still toggles.
            assert!(h.process_key(b'r' as u32, KEY_R, 1 << 5).await);
            assert_eq!(
                h.take_signals(),
                vec![CapturedSignal::UpdatePreeditText {
                    text: "ㄱ".into(),
                    cursor_pos: 1,
                    visible: true,
                    mode: IBUS_ENGINE_PREEDIT_COMMIT,
                }]
            );
            assert!(
                h.process_key(
                    protocol::keysym::SPACE,
                    KEY_SPACE,
                    IBUS_SHIFT_MASK | (1 << 5)
                )
                .await
            );
            let _ = h.take_signals();
            // Now in Latin mode (r bypasses), toggle back to Hangul via Shift+Space with Mod3 still set.
            assert!(!h.process_key(b'r' as u32, KEY_R, 1 << 5).await);
            assert!(
                h.process_key(
                    protocol::keysym::SPACE,
                    KEY_SPACE,
                    IBUS_SHIFT_MASK | (1 << 5)
                )
                .await
            );
            let _ = h.take_signals();

            // 2. ISO_Level5_Shift + regular key chord flushes "ㄱ" and bypasses.
            assert!(h.process_key(b'r' as u32, KEY_R, 0).await);
            let _ = h.take_signals();
            assert!(
                !h.process_key(protocol::keysym::ISO_LEVEL5_SHIFT, 92, 1 << 5)
                    .await
            );
            assert!(!h.process_key(0x2192, KEY_K, 1 << 5).await);
            assert_eq!(
                h.take_signals(),
                vec![
                    CapturedSignal::CommitText("ㄱ".into()),
                    CapturedSignal::UpdatePreeditText {
                        text: String::new(),
                        cursor_pos: 0,
                        visible: false,
                        mode: IBUS_ENGINE_PREEDIT_CLEAR,
                    },
                ]
            );
            assert!(
                !h.process_key(protocol::keysym::ISO_LEVEL5_SHIFT, 92, IBUS_RELEASE_MASK)
                    .await
            );
            // Still in Hangul (chord cancelled pending release toggle) and level5_held is cleared.
            assert!(h.process_key(b'r' as u32, KEY_R, 0).await);
            let _ = h.take_signals();

            // 3. Solo ISO_Level5_Shift press + release toggles Hangul -> Latin -> Hangul.
            assert!(
                !h.process_key(protocol::keysym::ISO_LEVEL5_SHIFT, 92, 1 << 5)
                    .await
            );
            assert!(
                !h.process_key(protocol::keysym::ISO_LEVEL5_SHIFT, 92, IBUS_RELEASE_MASK)
                    .await
            );
            let _ = h.take_signals();
            assert!(!h.process_key(b'r' as u32, KEY_R, 0).await);
            assert!(
                !h.process_key(protocol::keysym::ISO_LEVEL5_SHIFT, 92, 1 << 5)
                    .await
            );
            assert!(
                !h.process_key(protocol::keysym::ISO_LEVEL5_SHIFT, 92, IBUS_RELEASE_MASK)
                    .await
            );
            assert!(h.process_key(b'r' as u32, KEY_R, 0).await);
            let _ = h.take_signals();

            // 4. Missed ISO_Level5_Shift Release is cleared by FocusOut, Reset, Disable, and FocusIn.
            for lifecycle_method in ["FocusOut", "Reset", "Disable", "FocusIn"] {
                assert!(
                    !h.process_key(protocol::keysym::ISO_LEVEL5_SHIFT, 92, 1 << 5)
                        .await
                );
                h.call_void(lifecycle_method).await;
                let _ = h.take_signals();
                assert!(
                    h.process_key(b'r' as u32, KEY_R, 0).await,
                    "level5_held should be cleared by {lifecycle_method}"
                );
                let _ = h.take_signals();
            }

            h.shutdown().await;

            // 5. ISO_Level5_Shift as immediate Press toggle (toggle_modifier_on_release = false).
            let cfg_press = Config::from_toml_str(
                r#"
initial_mode = "latin"
toggle_keys = ["ISO_Level5_Shift"]
toggle_modifier_on_release = false
"#,
            )
            .expect("parse Level5 press-toggle config");
            let h_press = DbusHarness::start("level5-mod3-press", cfg_press).await;
            h_press.call_void("FocusIn").await;

            assert!(
                h_press
                    .process_key(protocol::keysym::ISO_LEVEL5_SHIFT, 92, 1 << 5)
                    .await
            );
            assert!(
                !h_press
                    .process_key(protocol::keysym::ISO_LEVEL5_SHIFT, 92, IBUS_RELEASE_MASK)
                    .await
            );
            assert!(h_press.process_key(b'r' as u32, KEY_R, 0).await);

            h_press.shutdown().await;
        }
    }
}
