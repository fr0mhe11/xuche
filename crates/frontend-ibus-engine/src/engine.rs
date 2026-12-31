//! Dynamic `/org/freedesktop/IBus/Engine/<N>` interfaces backed by `client-sdk::InputClient`.
//!
//! Each engine object path registers TWO interfaces per official IBus D-Bus spec:
//! - `org.freedesktop.IBus.Engine` (key/focus/preedit/cursor methods + signals)
//! - `org.freedesktop.IBus.Service` (`Destroy` lifecycle method)

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use client_sdk::InputClient;
use protocol::{KeyResponse, ProtocolKind};
use tokio::sync::Mutex as AsyncMutex;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, Value};
use zbus::{interface, Connection, Message, ObjectServer};

use crate::ibus_types::{
    build_ibus_text, is_sensitive_purpose, parse_ibus_state, plan_engine_actions,
    plan_fail_open_clear, plan_silent_reset_actions, ConsumedRepeatTracker, EngineAction,
    PlannedActions, IBUS_ENGINE_PREEDIT_COMMIT, IBUS_FORWARD_MASK, IBUS_RELEASE_MASK,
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
    deferred_preedit: Option<DeferredPreedit>,
    deferred_gen: u64,
}

/// Shared per-engine state accessed by both `org.freedesktop.IBus.Engine`
/// and `org.freedesktop.IBus.Service` registered at `/org/freedesktop/IBus/Engine/<N>`.
#[derive(Clone)]
pub struct SharedEngineState {
    path: OwnedObjectPath,
    inner: Arc<AsyncMutex<EngineInner>>,
    /// Tracks `IBusInputPurpose` from `SetContentType` to bypass PASSWORD(5)/PIN(6) fields.
    content_purpose: Arc<AtomicU32>,
}

impl SharedEngineState {
    pub fn new(path: OwnedObjectPath) -> Self {
        Self {
            path,
            inner: Arc::new(AsyncMutex::new(EngineInner {
                client: Some(InputClient::new(ProtocolKind::Ibus)),
                last_preedit: None,
                consumed_repeat: ConsumedRepeatTracker::default(),
                deferred_preedit: None,
                deferred_gen: 0,
            })),
            content_purpose: Arc::new(AtomicU32::new(0)),
        }
    }

    async fn flush_deferred_preedit(
        &self,
        conn: &Connection,
        expected_gen: Option<u64>,
        trigger: &str,
    ) {
        let mut inner = self.inner.lock().await;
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

    async fn destroy_engine(&self, object_server: &ObjectServer) {
        let removed_client = {
            let mut inner = self.inner.lock().await;
            inner.last_preedit = None;
            inner.consumed_repeat.reset();
            inner.deferred_preedit = None;
            inner.deferred_gen = inner.deferred_gen.wrapping_add(1);
            inner.client.take()
        };
        if let Some(client) = removed_client {
            let _ = tokio::task::spawn_blocking(move || drop(client)).await;
        }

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
        emitter: &SignalEmitter<'_>,
        messages: &[Message],
    ) -> zbus::fdo::Result<()> {
        let conn = emitter.connection();
        for msg in messages {
            conn.send(msg).await.map_err(|err| {
                zbus::fdo::Error::Failed(format!("failed to send IBus Engine signal: {err}"))
            })?;
        }
        Ok(())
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
        Self::send_messages(emitter, &messages).await?;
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
        Self::send_messages(emitter, &messages).await?;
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
        let resp = match inner.client.take() {
            Some(mut client) => {
                let (client, resp) = tokio::task::spawn_blocking(move || {
                    let resp = client.reset();
                    (client, resp)
                })
                .await
                .map_or_else(|_| (None, KeyResponse::bypass()), |(c, r)| (Some(c), r));
                inner.client = client;
                resp
            }
            None => KeyResponse::bypass(),
        };

        self.emit_silent_reset_signals(emitter, &mut inner, &resp, reason)
            .await
    }
}

#[interface(name = "org.freedesktop.IBus.Engine")]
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

        // Password (5) and PIN (6) fields MUST always bypass IME processing immediately.
        let purpose = self.state.content_purpose.load(Ordering::Relaxed);
        if is_sensitive_purpose(purpose) {
            self.state.inner.lock().await.consumed_repeat.reset();
            log_debug!(
                "{} ProcessKeyEvent: bypassed (sensitive purpose={purpose})",
                self.state.path
            );
            return Ok(false);
        }

        let started_at = is_debug_enabled().then(Instant::now);
        let (modifiers, pressed) = parse_ibus_state(state);

        // Hold single engine lock across IPC + signal emission to guarantee FIFO signal order.
        let mut inner = self.state.inner.lock().await;
        let (resp, daemon_disconnected) = match inner.client.take() {
            Some(mut client) => {
                let (client, resp, disconnected) = tokio::task::spawn_blocking(move || {
                    let resp = client.key_event(keycode, keyval, modifiers, pressed);
                    let disconnected = !client.is_connected();
                    (client, resp, disconnected)
                })
                .await
                .map_or_else(
                    |err| {
                        log_warn!("ProcessKeyEvent task error: {err}");
                        (None, KeyResponse::bypass(), true)
                    },
                    |(c, r, d)| (Some(c), r, d),
                );
                inner.client = client;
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
            Self::send_messages(&emitter, &msgs).await?;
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
        if let Some(mut client) = inner.client.take() {
            if let Ok(c) = tokio::task::spawn_blocking(move || {
                client.focus_in();
                client
            })
            .await
            {
                inner.client = Some(c);
            }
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
        let resp = match inner.client.take() {
            Some(mut client) => {
                let (client, resp) = tokio::task::spawn_blocking(move || {
                    let resp = client.focus_out();
                    (client, resp)
                })
                .await
                .map_or_else(|_| (None, KeyResponse::bypass()), |(c, r)| (Some(c), r));
                inner.client = client;
                resp
            }
            None => KeyResponse::bypass(),
        };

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
    async fn enable(&self) {
        log_info!("enabled IBus Engine {}", self.state.path);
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
        self.state
            .flush_deferred_preedit(emitter.connection(), None, "SetCursorLocation")
            .await;
        let mut inner = self.state.inner.lock().await;
        if let Some(mut client) = inner.client.take() {
            if let Ok(c) = tokio::task::spawn_blocking(move || {
                client.set_cursor_rect(x, y, w, h);
                client
            })
            .await
            {
                inner.client = Some(c);
            }
        }
    }

    #[zbus(name = "SetContentType")]
    async fn set_content_type(
        &self,
        purpose: u32,
        hints: u32,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) {
        log_debug!(
            "{} SetContentType: purpose={purpose} hints=0x{hints:x}",
            self.state.path
        );
        let prev = self.state.content_purpose.swap(purpose, Ordering::Relaxed);
        if !is_sensitive_purpose(prev) && is_sensitive_purpose(purpose) {
            let _ = self.silent_reset(&emitter, "SetContentType").await;
        }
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

#[interface(name = "org.freedesktop.IBus.Service")]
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
        let state = SharedEngineState::new(path);
        let engine = IBusEngine::new(state.clone());
        let service = IBusEngineService::new(state);

        let engine_xml = introspect_xml(&engine);
        assert!(engine_xml.contains(r#"interface name="org.freedesktop.IBus.Engine""#));
        assert!(engine_xml.contains(r#"method name="ProcessKeyEvent""#));
        assert!(engine_xml.contains(r#"method name="SetContentType""#));
        assert!(engine_xml.contains(r#"method name="SetSurroundingText""#));
        assert!(engine_xml.contains(r#"method name="PropertyActivate""#));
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
        assert_eq!(msgs[0].header().member().map(|m| m.as_str()), Some("CommitText"));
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
}
