//! Dynamic `/org/freedesktop/IBus/Engine/<N>` interfaces backed by `client-sdk::InputClient`.
//!
//! Each engine object path registers TWO interfaces per official IBus D-Bus spec:
//! - `org.freedesktop.IBus.Engine` (key/focus/preedit/cursor methods + signals)
//! - `org.freedesktop.IBus.Service` (`Destroy` lifecycle method)

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

use client_sdk::InputClient;
use protocol::{KeyResponse, ProtocolKind};
use tokio::sync::Mutex as AsyncMutex;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedObjectPath, Value};
use zbus::{interface, ObjectServer};

use crate::ibus_types::{
    build_ibus_text, is_sensitive_purpose, parse_ibus_state, plan_engine_actions,
    plan_fail_open_clear, plan_silent_reset_actions, EngineAction,
};
use crate::log::{log_info, log_warn};

/// Shared per-engine state accessed by both `org.freedesktop.IBus.Engine`
/// and `org.freedesktop.IBus.Service` registered at `/org/freedesktop/IBus/Engine/<N>`.
#[derive(Clone)]
pub struct SharedEngineState {
    path: OwnedObjectPath,
    /// Async mutex guarantees strict FIFO ordering across overlapping D-Bus calls.
    client: Arc<AsyncMutex<Option<InputClient>>>,
    /// Tracks `IBusInputPurpose` from `SetContentType` to bypass PASSWORD(5)/PIN(6) fields.
    content_purpose: Arc<AtomicU32>,
    /// Tracks whether a non-empty preedit is currently displayed on the client.
    preedit_visible: Arc<AtomicBool>,
}

impl SharedEngineState {
    pub fn new(path: OwnedObjectPath) -> Self {
        Self {
            path,
            client: Arc::new(AsyncMutex::new(Some(InputClient::new(ProtocolKind::Ibus)))),
            content_purpose: Arc::new(AtomicU32::new(0)),
            preedit_visible: Arc::new(AtomicBool::new(false)),
        }
    }

    async fn destroy_engine(&self, object_server: &ObjectServer) {
        let removed_client = {
            let mut guard = self.client.lock().await;
            guard.take()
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

/// `org.freedesktop.IBus.Engine` interface.
pub struct IBusEngine {
    state: SharedEngineState,
}

impl IBusEngine {
    pub fn new(state: SharedEngineState) -> Self {
        Self { state }
    }

    async fn emit_actions(
        &self,
        emitter: &SignalEmitter<'_>,
        actions: Vec<EngineAction>,
    ) -> zbus::fdo::Result<()> {
        for action in actions {
            match action {
                EngineAction::Commit(text) => {
                    let val = build_ibus_text(&text, false).map_err(|err| {
                        zbus::fdo::Error::Failed(format!("failed to encode CommitText: {err}"))
                    })?;
                    Self::commit_text(emitter, val).await?;
                }
                EngineAction::UpdatePreedit {
                    text,
                    cursor_pos,
                    visible,
                    mode,
                } => {
                    let val = build_ibus_text(&text, visible).map_err(|err| {
                        zbus::fdo::Error::Failed(format!(
                            "failed to encode UpdatePreeditText: {err}"
                        ))
                    })?;
                    Self::update_preedit_text(emitter, val, cursor_pos, visible, mode).await?;
                }
                EngineAction::HidePreedit => {
                    Self::hide_preedit_text(emitter).await?;
                }
            }
        }
        Ok(())
    }

    async fn emit_response_signals(
        &self,
        emitter: &SignalEmitter<'_>,
        resp: &KeyResponse,
        daemon_disconnected: bool,
    ) -> zbus::fdo::Result<()> {
        let was_visible = self.state.preedit_visible.load(Ordering::Relaxed);
        let (actions, next_visible) = if daemon_disconnected {
            plan_fail_open_clear(was_visible)
        } else {
            plan_engine_actions(resp, was_visible)
        };
        self.emit_actions(emitter, actions).await?;
        self.state
            .preedit_visible
            .store(next_visible, Ordering::Relaxed);
        Ok(())
    }

    async fn emit_silent_reset_signals(
        &self,
        emitter: &SignalEmitter<'_>,
        resp: &KeyResponse,
    ) -> zbus::fdo::Result<()> {
        let was_visible = self.state.preedit_visible.load(Ordering::Relaxed);
        let (actions, next_visible) = plan_silent_reset_actions(resp, was_visible);
        self.emit_actions(emitter, actions).await?;
        self.state
            .preedit_visible
            .store(next_visible, Ordering::Relaxed);
        Ok(())
    }

    async fn silent_reset(&self, emitter: &SignalEmitter<'_>) -> zbus::fdo::Result<()> {
        let mut guard = self.state.client.lock().await;
        let resp = match guard.take() {
            Some(mut client) => {
                let (client, resp) = tokio::task::spawn_blocking(move || {
                    let resp = client.reset();
                    (client, resp)
                })
                .await
                .map_or_else(|_| (None, KeyResponse::bypass()), |(c, r)| (Some(c), r));
                *guard = client;
                resp
            }
            None => KeyResponse::bypass(),
        };

        self.emit_silent_reset_signals(emitter, &resp).await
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
        // Password (5) and PIN (6) fields MUST always bypass IME processing immediately.
        if is_sensitive_purpose(self.state.content_purpose.load(Ordering::Relaxed)) {
            return Ok(false);
        }

        let (modifiers, pressed) = parse_ibus_state(state);

        // Hold async lock across IPC + signal emission to guarantee FIFO signal order.
        let mut guard = self.state.client.lock().await;
        let (resp, daemon_disconnected) = match guard.take() {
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
                *guard = client;
                (resp, disconnected)
            }
            None => (KeyResponse::bypass(), true),
        };

        // Emit CommitText / UpdatePreeditText / HidePreeditText BEFORE returning `handled`.
        self.emit_response_signals(&emitter, &resp, daemon_disconnected)
            .await?;
        Ok(resp.handled)
    }

    #[zbus(name = "FocusIn")]
    async fn focus_in(&self) {
        let mut guard = self.state.client.lock().await;
        if let Some(mut client) = guard.take() {
            if let Ok(c) = tokio::task::spawn_blocking(move || {
                client.focus_in();
                client
            })
            .await
            {
                *guard = Some(c);
            }
        }
    }

    #[zbus(name = "FocusOut")]
    async fn focus_out(
        &self,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        // Reset content purpose on focus loss so a password widget cannot taint the next widget.
        self.state.content_purpose.store(0, Ordering::Relaxed);

        let mut guard = self.state.client.lock().await;
        let resp = match guard.take() {
            Some(mut client) => {
                let (client, resp) = tokio::task::spawn_blocking(move || {
                    let resp = client.focus_out();
                    (client, resp)
                })
                .await
                .map_or_else(|_| (None, KeyResponse::bypass()), |(c, r)| (Some(c), r));
                *guard = client;
                resp
            }
            None => KeyResponse::bypass(),
        };

        self.emit_silent_reset_signals(&emitter, &resp).await
    }

    #[zbus(name = "Reset")]
    async fn reset(
        &self,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        self.silent_reset(&emitter).await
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
        self.silent_reset(&emitter).await?;
        log_info!("disabled IBus Engine {}", self.state.path);
        Ok(())
    }

    #[zbus(name = "SetCapabilities")]
    async fn set_capabilities(&self, _caps: u32) {}

    #[zbus(name = "SetCursorLocation")]
    async fn set_cursor_location(&self, x: i32, y: i32, w: i32, h: i32) {
        let mut guard = self.state.client.lock().await;
        if let Some(mut client) = guard.take() {
            if let Ok(c) = tokio::task::spawn_blocking(move || {
                client.set_cursor_rect(x, y, w, h);
                client
            })
            .await
            {
                *guard = Some(c);
            }
        }
    }

    #[zbus(name = "SetContentType")]
    async fn set_content_type(
        &self,
        purpose: u32,
        _hints: u32,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) {
        let prev = self.state.content_purpose.swap(purpose, Ordering::Relaxed);
        if !is_sensitive_purpose(prev) && is_sensitive_purpose(purpose) {
            let _ = self.silent_reset(&emitter).await;
        }
    }

    #[zbus(name = "SetSurroundingText")]
    async fn set_surrounding_text(&self, _text: Value<'_>, _cursor_pos: u32, _anchor_pos: u32) {}

    #[zbus(name = "PropertyActivate")]
    async fn property_activate(&self, _prop_name: &str, _prop_state: u32) {}

    #[zbus(signal, name = "CommitText")]
    async fn commit_text(emitter: &SignalEmitter<'_>, text: Value<'_>) -> zbus::Result<()>;

    /// Official `org.freedesktop.IBus.Engine.UpdatePreeditText` MUST be 4 args `(vubu)`.
    #[zbus(signal, name = "UpdatePreeditText")]
    async fn update_preedit_text(
        emitter: &SignalEmitter<'_>,
        text: Value<'_>,
        cursor_pos: u32,
        visible: bool,
        mode: u32,
    ) -> zbus::Result<()>;

    #[zbus(signal, name = "HidePreeditText")]
    async fn hide_preedit_text(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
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

        let service_xml = introspect_xml(&service);
        assert!(service_xml.contains(r#"interface name="org.freedesktop.IBus.Service""#));
        assert!(service_xml.contains(r#"method name="Destroy""#));
    }
}
