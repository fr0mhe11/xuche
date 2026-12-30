//! Dynamic `/org/freedesktop/IBus/InputContext_<N>` D-Bus interface backed by `client-sdk::InputClient`.

use std::sync::{Arc, Mutex};

use client_sdk::InputClient;
use protocol::{KeyResponse, ProtocolKind};
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedObjectPath, Value};
use zbus::{interface, ObjectServer};

use crate::ibus_types::{build_ibus_text, parse_ibus_state, plan_signals, ContextSignal};
use crate::log::{log_info, log_warn};

/// Thin-client IBus InputContext delegating all Hangul state to `my-ime-daemon`.
pub struct InputContext {
    path: OwnedObjectPath,
    /// `Option<InputClient>` allows `Destroy()` to drop the client (and send
    /// `DestroyContext` to the daemon) immediately even before `ObjectServer`
    /// drops the interface object.
    client: Arc<Mutex<Option<InputClient>>>,
}

impl InputContext {
    pub fn new(path: OwnedObjectPath) -> Self {
        let client = InputClient::new(ProtocolKind::Ibus);
        Self {
            path,
            client: Arc::new(Mutex::new(Some(client))),
        }
    }

    async fn emit_response_signals(
        emitter: &SignalEmitter<'_>,
        resp: &KeyResponse,
    ) -> zbus::fdo::Result<()> {
        for sig in plan_signals(resp) {
            match sig {
                ContextSignal::Commit(text) => {
                    let val = build_ibus_text(&text, false).map_err(|err| {
                        zbus::fdo::Error::Failed(format!("failed to encode CommitText: {err}"))
                    })?;
                    Self::commit_text(emitter, val).await?;
                }
                ContextSignal::UpdatePreedit {
                    text,
                    cursor_pos,
                    visible,
                } => {
                    let val = build_ibus_text(&text, true).map_err(|err| {
                        zbus::fdo::Error::Failed(format!(
                            "failed to encode UpdatePreeditText: {err}"
                        ))
                    })?;
                    Self::update_preedit_text(emitter, val, cursor_pos, visible).await?;
                }
                ContextSignal::HidePreedit => {
                    Self::hide_preedit_text(emitter).await?;
                }
            }
        }
        Ok(())
    }
}

#[interface(name = "org.freedesktop.IBus.InputContext")]
impl InputContext {
    #[zbus(name = "ProcessKeyEvent")]
    async fn process_key_event(
        &self,
        keyval: u32,
        keycode: u32,
        state: u32,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<bool> {
        let (modifiers, pressed) = parse_ibus_state(state);
        let client_arc = Arc::clone(&self.client);

        // Run synchronous UnixStream IPC off the async worker threads.
        let resp = tokio::task::spawn_blocking(move || match client_arc.lock() {
            Ok(mut guard) => match guard.as_mut() {
                Some(client) => client.key_event(keycode, keyval, modifiers, pressed),
                None => KeyResponse::bypass(),
            },
            Err(_) => KeyResponse::bypass(),
        })
        .await
        .unwrap_or_else(|_| KeyResponse::bypass());

        // Signals MUST be emitted in order BEFORE ProcessKeyEvent returns `bool`.
        Self::emit_response_signals(&emitter, &resp).await?;
        Ok(resp.handled)
    }

    #[zbus(name = "FocusIn")]
    async fn focus_in(&self) {
        let client_arc = Arc::clone(&self.client);
        let _ = tokio::task::spawn_blocking(move || {
            if let Ok(mut guard) = client_arc.lock() {
                if let Some(client) = guard.as_mut() {
                    client.focus_in();
                }
            }
        })
        .await;
    }

    #[zbus(name = "FocusOut")]
    async fn focus_out(
        &self,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        let client_arc = Arc::clone(&self.client);
        let resp = tokio::task::spawn_blocking(move || match client_arc.lock() {
            Ok(mut guard) => match guard.as_mut() {
                Some(client) => client.focus_out(),
                None => KeyResponse::bypass(),
            },
            Err(_) => KeyResponse::bypass(),
        })
        .await
        .unwrap_or_else(|_| KeyResponse::bypass());

        Self::emit_response_signals(&emitter, &resp).await?;
        Ok(())
    }

    #[zbus(name = "Reset")]
    async fn reset(
        &self,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        let client_arc = Arc::clone(&self.client);
        let resp = tokio::task::spawn_blocking(move || match client_arc.lock() {
            Ok(mut guard) => match guard.as_mut() {
                Some(client) => client.reset(),
                None => KeyResponse::bypass(),
            },
            Err(_) => KeyResponse::bypass(),
        })
        .await
        .unwrap_or_else(|_| KeyResponse::bypass());

        Self::emit_response_signals(&emitter, &resp).await?;
        Ok(())
    }

    #[zbus(name = "Destroy")]
    async fn destroy(&self, #[zbus(object_server)] object_server: &ObjectServer) {
        let client_arc = Arc::clone(&self.client);
        let _ = tokio::task::spawn_blocking(move || {
            if let Ok(mut guard) = client_arc.lock() {
                // Dropping InputClient sends DestroyContext to daemon.
                let _ = guard.take();
            }
        })
        .await;

        if let Err(err) = object_server.remove::<Self, _>(&self.path).await {
            log_warn!(
                "failed to remove destroyed InputContext {} from ObjectServer: {err}",
                self.path
            );
        } else {
            log_info!("destroyed InputContext {}", self.path);
        }
    }

    #[zbus(name = "SetCapabilities")]
    async fn set_capabilities(&self, _caps: u32) {}

    #[zbus(name = "SetCursorLocation")]
    async fn set_cursor_location(&self, x: i32, y: i32, w: i32, h: i32) {
        let client_arc = Arc::clone(&self.client);
        let _ = tokio::task::spawn_blocking(move || {
            if let Ok(mut guard) = client_arc.lock() {
                if let Some(client) = guard.as_mut() {
                    client.set_cursor_rect(x, y, w, h);
                }
            }
        })
        .await;
    }

    #[zbus(name = "SetCursorLocationRelative")]
    async fn set_cursor_location_relative(&self, x: i32, y: i32, w: i32, h: i32) {
        self.set_cursor_location(x, y, w, h).await;
    }

    // GTK4/GNOME compatibility no-op stubs to avoid D-Bus UnknownMethod errors.
    #[zbus(name = "SetContentType")]
    async fn set_content_type(&self, _purpose: u32, _hints: u32) {}

    #[zbus(name = "SetClientCommitPreedit")]
    async fn set_client_commit_preedit(&self, _client_commit: bool) {}

    #[zbus(signal, name = "CommitText")]
    async fn commit_text(emitter: &SignalEmitter<'_>, text: Value<'_>) -> zbus::Result<()>;

    #[zbus(signal, name = "UpdatePreeditText")]
    async fn update_preedit_text(
        emitter: &SignalEmitter<'_>,
        text: Value<'_>,
        cursor_pos: u32,
        visible: bool,
    ) -> zbus::Result<()>;

    #[zbus(signal, name = "HidePreeditText")]
    async fn hide_preedit_text(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}
