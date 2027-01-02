//! Dynamic `/org/freedesktop/IBus/InputContext_<N>` D-Bus interfaces backed by `client-sdk::InputClient`.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

use client_sdk::InputClient;
use protocol::{KeyResponse, ProtocolKind};
use tokio::sync::Mutex as AsyncMutex;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use zbus::{interface, ObjectServer};

use crate::ibus_types::{
    apply_level5_modifier, build_ibus_text, encode_post_process_events, is_sensitive_purpose,
    parse_ibus_state, plan_fail_open_clear, plan_flush_signals, plan_signals, ContextSignal,
    IBUS_PREEDIT_CLEAR, IBUS_PREEDIT_COMMIT,
};
use crate::log::{log_debug, log_info, log_warn};

/// Shared per-context state owned by both `org.freedesktop.IBus.InputContext`
/// and `org.freedesktop.IBus.Service` on the same object path.
#[derive(Clone)]
pub struct SharedContextState {
    path: OwnedObjectPath,
    /// Async mutex guarantees strict FIFO ordering when GTK3/Qt sends
    /// overlapping async `ProcessKeyEvent` calls.
    client: Arc<AsyncMutex<Option<InputClient>>>,
    /// Set by GTK3 `im-ibus.so` via D-Bus property `ClientCommitPreedit`.
    /// When true, GTK3 listens to `UpdatePreeditTextWithMode` instead of `UpdatePreeditText`.
    client_commit_preedit: Arc<AtomicBool>,
    effective_post_process: Arc<AtomicBool>,
    /// Tracks `IBusInputPurpose` from `SetContentType`/`ContentType` to bypass PASSWORD(8)/PIN(9).
    content_purpose: Arc<AtomicU32>,
    /// Tracks `ISO_Level5_Shift` (`0xfe11`) hold state without blindly mapping raw `Mod3`.
    level5_held: Arc<AtomicBool>,
    /// Tracks the currently displayed preedit text (`None` when hidden).
    last_preedit: Arc<AsyncMutex<Option<String>>>,
    /// Queued `PostProcessKeyEvent` (`a(yv)`) entries populated during synchronous
    /// `ProcessKeyEvent` when the client enables `EffectivePostProcessKeyEvent` (e.g. GTK4).
    post_process_events: Arc<AsyncMutex<Vec<(u8, OwnedValue)>>>,
}

impl SharedContextState {
    pub fn new(path: OwnedObjectPath) -> Self {
        Self::with_client(path, InputClient::new(ProtocolKind::Ibus))
    }

    fn with_client(path: OwnedObjectPath, client: InputClient) -> Self {
        Self {
            path,
            client: Arc::new(AsyncMutex::new(Some(client))),
            client_commit_preedit: Arc::new(AtomicBool::new(false)),
            effective_post_process: Arc::new(AtomicBool::new(false)),
            content_purpose: Arc::new(AtomicU32::new(0)),
            level5_held: Arc::new(AtomicBool::new(false)),
            last_preedit: Arc::new(AsyncMutex::new(None)),
            post_process_events: Arc::new(AsyncMutex::new(Vec::new())),
        }
    }

    fn is_sensitive(&self) -> bool {
        is_sensitive_purpose(self.content_purpose.load(Ordering::Relaxed))
    }

    async fn clear_post_process_events(&self) {
        self.post_process_events.lock().await.clear();
    }

    async fn focus_out_client(&self) -> KeyResponse {
        // Do NOT reset `content_purpose` here: `IBus.InputContext.ContentType` is a
        // persistent per-context property (GTK3 `im-ibus.so` writes it once per widget
        // and does not resend on subsequent FocusIn).
        let mut guard = self.client.lock().await;
        self.level5_held.store(false, Ordering::Relaxed);
        match guard.take() {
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
        }
    }

    async fn destroy_context(&self, object_server: &ObjectServer) {
        let removed_client = {
            let mut guard = self.client.lock().await;
            self.level5_held.store(false, Ordering::Relaxed);
            guard.take()
        };
        if let Some(client) = removed_client {
            let _ = tokio::task::spawn_blocking(move || drop(client)).await;
        }

        let _ = object_server.remove::<InputContext, _>(&self.path).await;
        let _ = object_server
            .remove::<InputContextService, _>(&self.path)
            .await;
        log_info!("destroyed InputContext {}", self.path);
    }
}

/// `org.freedesktop.IBus.InputContext` interface.
pub struct InputContext {
    state: SharedContextState,
}

impl InputContext {
    pub fn new(state: SharedContextState) -> Self {
        Self { state }
    }

    async fn emit_signals(
        &self,
        emitter: &SignalEmitter<'_>,
        signals: &[ContextSignal],
    ) -> zbus::fdo::Result<()> {
        let use_with_mode = self.state.client_commit_preedit.load(Ordering::Relaxed);

        for sig in signals {
            match sig {
                ContextSignal::Commit(text) => {
                    let val = build_ibus_text(text, false).map_err(|err| {
                        zbus::fdo::Error::Failed(format!("failed to encode CommitText: {err}"))
                    })?;
                    Self::commit_text(emitter, val).await?;
                }
                ContextSignal::UpdatePreedit {
                    text,
                    cursor_pos,
                    visible,
                } => {
                    let val = build_ibus_text(text, *visible).map_err(|err| {
                        zbus::fdo::Error::Failed(format!(
                            "failed to encode UpdatePreeditText: {err}"
                        ))
                    })?;
                    if use_with_mode {
                        let mode = if *visible {
                            IBUS_PREEDIT_COMMIT
                        } else {
                            IBUS_PREEDIT_CLEAR
                        };
                        Self::update_preedit_text_with_mode(
                            emitter,
                            val,
                            *cursor_pos,
                            *visible,
                            mode,
                        )
                        .await?;
                    } else {
                        Self::update_preedit_text(emitter, val, *cursor_pos, *visible).await?;
                    }
                }
                ContextSignal::HidePreedit => {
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
    ) -> zbus::fdo::Result<(bool, bool, Vec<ContextSignal>, bool)> {
        let mut last_preedit = self.state.last_preedit.lock().await;
        let was_visible = last_preedit.is_some();
        let (signals, next_preedit) = if daemon_disconnected {
            plan_fail_open_clear(last_preedit.as_deref())
        } else {
            plan_signals(resp, last_preedit.as_deref())
        };
        let post_process = self.state.effective_post_process.load(Ordering::Relaxed);
        if post_process {
            let use_with_mode = self.state.client_commit_preedit.load(Ordering::Relaxed);
            let encoded = encode_post_process_events(&signals, use_with_mode).map_err(|err| {
                zbus::fdo::Error::Failed(format!("failed to encode PostProcessKeyEvent: {err}"))
            })?;
            // Replace any stale unconsumed entries so sync callers only receive
            // events produced by this ProcessKeyEvent call.
            *self.state.post_process_events.lock().await = encoded;
        } else {
            self.emit_signals(emitter, &signals).await?;
        }
        let next_visible = next_preedit.is_some();
        *last_preedit = next_preedit;
        Ok((was_visible, next_visible, signals, post_process))
    }

    async fn emit_flush_signals(
        &self,
        emitter: &SignalEmitter<'_>,
        resp: &KeyResponse,
        reason: &str,
    ) -> zbus::fdo::Result<()> {
        // Lifecycle flushes (FocusOut/Reset/SetContentType) are never followed by
        // `PostProcessKeyEvent`, so clear any stale queue and emit regular signals.
        self.state.clear_post_process_events().await;
        let client_commit = self.state.client_commit_preedit.load(Ordering::Relaxed);
        let mut last_preedit = self.state.last_preedit.lock().await;
        let was_visible = last_preedit.is_some();
        let (signals, next_preedit) =
            plan_flush_signals(resp, client_commit, last_preedit.as_deref());
        let next_visible = next_preedit.is_some();
        log_debug!(
            "{} {reason}: client_commit={client_commit} visible={was_visible}->{next_visible} signals={signals:?}",
            self.state.path
        );
        self.emit_signals(emitter, &signals).await?;
        *last_preedit = next_preedit;
        Ok(())
    }

    async fn update_content_purpose(&self, purpose: u32, emitter: &SignalEmitter<'_>) {
        log_debug!("{} SetContentType: purpose={purpose}", self.state.path);
        let prev = self.state.content_purpose.swap(purpose, Ordering::Relaxed);
        if !is_sensitive_purpose(prev) && is_sensitive_purpose(purpose) {
            let mut guard = self.state.client.lock().await;
            self.state.level5_held.store(false, Ordering::Relaxed);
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
            let _ = self
                .emit_flush_signals(emitter, &resp, "SetContentType")
                .await;
        }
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
        // Password (8) and PIN (9) fields MUST always bypass IME processing immediately.
        if self.state.is_sensitive() {
            self.state.level5_held.store(false, Ordering::Relaxed);
            self.state.clear_post_process_events().await;
            let purpose = self.state.content_purpose.load(Ordering::Relaxed);
            log_debug!(
                "{} ProcessKeyEvent: bypassed (sensitive purpose={purpose})",
                self.state.path
            );
            return Ok(false);
        }

        let (mut modifiers, pressed) = parse_ibus_state(state);

        // Hold the async lock across Level5 tracking + IPC roundtrip + signal emission so
        // concurrent async key events from GTK3 never reorder state or signals.
        let mut guard = self.state.client.lock().await;
        let mut held = self.state.level5_held.load(Ordering::Relaxed);
        apply_level5_modifier(&mut held, keyval, pressed, &mut modifiers);
        self.state.level5_held.store(held, Ordering::Relaxed);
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

        // Signals MUST be emitted (or queued for PostProcessKeyEvent) BEFORE ProcessKeyEvent returns `bool`.
        let (was_visible, next_visible, signals, post_process) = self
            .emit_response_signals(&emitter, &resp, daemon_disconnected)
            .await?;
        log_debug!(
            "{} ProcessKeyEvent: keyval=0x{keyval:x} keycode={keycode} state=0x{state:x} mods={modifiers:?} pressed={pressed} disconnected={daemon_disconnected} -> handled={} commit={:?} preedit={:?} visible={was_visible}->{next_visible} post_process={post_process} signals={signals:?}",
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
        let mut guard = self.state.client.lock().await;
        self.state.level5_held.store(false, Ordering::Relaxed);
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
        let resp = self.state.focus_out_client().await;
        self.emit_flush_signals(&emitter, &resp, "FocusOut").await?;
        Ok(())
    }

    #[zbus(name = "Reset")]
    async fn reset(
        &self,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        let mut guard = self.state.client.lock().await;
        self.state.level5_held.store(false, Ordering::Relaxed);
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

        self.emit_flush_signals(&emitter, &resp, "Reset").await?;
        Ok(())
    }

    #[zbus(name = "Destroy")]
    async fn destroy(&self, #[zbus(object_server)] object_server: &ObjectServer) {
        self.state.destroy_context(object_server).await;
    }

    #[zbus(name = "SetCapabilities")]
    async fn set_capabilities(&self, caps: u32) {
        log_debug!("{} SetCapabilities: caps=0x{caps:x}", self.state.path);
    }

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

    #[zbus(name = "SetCursorLocationRelative")]
    async fn set_cursor_location_relative(&self, x: i32, y: i32, w: i32, h: i32) {
        self.set_cursor_location(x, y, w, h).await;
    }

    #[zbus(name = "SetSurroundingText")]
    async fn set_surrounding_text(&self, _text: Value<'_>, _cursor_pos: u32, _anchor_pos: u32) {}

    #[zbus(name = "SetContentType")]
    async fn set_content_type_method(
        &self,
        purpose: u32,
        _hints: u32,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) {
        self.update_content_purpose(purpose, &emitter).await;
    }

    #[zbus(name = "SetClientCommitPreedit")]
    async fn set_client_commit_preedit_method(&self, client_commit: bool) {
        self.state
            .client_commit_preedit
            .store(client_commit, Ordering::Relaxed);
    }

    // Standard libibus D-Bus Properties (used by GTK3 im-ibus.so & GTK4/libibus 1.5.29+).
    #[zbus(property, name = "ClientCommitPreedit")]
    async fn set_client_commit_preedit(&self, value: (bool,)) {
        self.state
            .client_commit_preedit
            .store(value.0, Ordering::Relaxed);
    }

    #[zbus(property, name = "ContentType")]
    async fn set_content_type(
        &self,
        value: (u32, u32),
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) {
        self.update_content_purpose(value.0, &emitter).await;
    }

    #[zbus(
        property(emits_changed_signal = "false"),
        name = "EffectivePostProcessKeyEvent"
    )]
    async fn effective_post_process_key_event(&self) -> (bool,) {
        (self.state.effective_post_process.load(Ordering::Relaxed),)
    }

    #[zbus(property, name = "EffectivePostProcessKeyEvent")]
    async fn set_effective_post_process_key_event(&self, value: (bool,)) {
        log_debug!(
            "{} EffectivePostProcessKeyEvent={}",
            self.state.path,
            value.0
        );
        self.state
            .effective_post_process
            .store(value.0, Ordering::Relaxed);
        if !value.0 {
            self.state.clear_post_process_events().await;
        }
    }

    /// Returns queued `a(yv)` entries populated during synchronous `ProcessKeyEvent`
    /// when `EffectivePostProcessKeyEvent` is enabled (e.g. GTK4 sync mode).
    ///
    /// `libibus` (`ibus_input_context_post_process_key_event`) unwraps the outer
    /// `Properties.Get` `(v)` and iterates the inner value directly as
    /// `G_VARIANT_TYPE_ARRAY` (`a(yv)`), NOT a 1-tuple `(a(yv))`.
    #[zbus(property(emits_changed_signal = "false"), name = "PostProcessKeyEvent")]
    async fn post_process_key_event(&self) -> Vec<(u8, OwnedValue)> {
        let mut queue = self.state.post_process_events.lock().await;
        let drained = std::mem::take(&mut *queue);
        if !drained.is_empty() {
            log_debug!(
                "{} PostProcessKeyEvent: drained {} entries",
                self.state.path,
                drained.len()
            );
        }
        drained
    }

    #[zbus(signal, name = "CommitText")]
    async fn commit_text(emitter: &SignalEmitter<'_>, text: Value<'_>) -> zbus::Result<()>;

    #[zbus(signal, name = "UpdatePreeditText")]
    async fn update_preedit_text(
        emitter: &SignalEmitter<'_>,
        text: Value<'_>,
        cursor_pos: u32,
        visible: bool,
    ) -> zbus::Result<()>;

    #[zbus(signal, name = "UpdatePreeditTextWithMode")]
    async fn update_preedit_text_with_mode(
        emitter: &SignalEmitter<'_>,
        text: Value<'_>,
        cursor_pos: u32,
        visible: bool,
        mode: u32,
    ) -> zbus::Result<()>;

    #[zbus(signal, name = "HidePreeditText")]
    async fn hide_preedit_text(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

/// `org.freedesktop.IBus.Service` interface registered on the same InputContext path
/// because `libibus` calls `org.freedesktop.IBus.Service.Destroy`.
pub struct InputContextService {
    state: SharedContextState,
}

impl InputContextService {
    pub fn new(state: SharedContextState) -> Self {
        Self { state }
    }
}

#[interface(name = "org.freedesktop.IBus.Service")]
impl InputContextService {
    #[zbus(name = "Destroy")]
    async fn destroy(&self, #[zbus(object_server)] object_server: &ObjectServer) {
        self.state.destroy_context(object_server).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[tokio::test]
    async fn focus_out_preserves_persistent_password_content_purpose() {
        let path = OwnedObjectPath::try_from("/org/freedesktop/IBus/InputContext_1")
            .expect("valid object path");
        let isolated_dir = PathBuf::from(format!(
            "/tmp/xuche-ibus-h1-nonexistent-{}",
            std::process::id()
        ));
        let client = InputClient::with_socket_dir(isolated_dir, ProtocolKind::Ibus);
        let state = SharedContextState::with_client(path, client);

        // GTK3 sets ContentType(PASSWORD=8) once when creating a password GtkEntry.
        state.content_purpose.store(
            crate::ibus_types::IBusInputPurpose::Password as u32,
            Ordering::Relaxed,
        );
        assert!(state.is_sensitive());

        // Alt-Tab away (FocusOut) and return to the same widget without another SetContentType.
        let resp = state.focus_out_client().await;
        assert_eq!(resp, KeyResponse::bypass());
        assert!(
            state.is_sensitive(),
            "FocusOut must not clear persistent D-Bus ContentType property"
        );

        // Explicit SetContentType(0) (e.g. Qt shared context switching widgets) clears bypass.
        state.content_purpose.store(0, Ordering::Relaxed);
        assert!(!state.is_sensitive());
    }

    #[tokio::test]
    async fn post_process_key_event_drains_once_and_clears_on_disable() {
        let path = OwnedObjectPath::try_from("/org/freedesktop/IBus/InputContext_2")
            .expect("valid object path");
        let isolated_dir = PathBuf::from(format!(
            "/tmp/xuche-ibus-post-process-nonexistent-{}",
            std::process::id()
        ));
        let client = InputClient::with_socket_dir(isolated_dir, ProtocolKind::Ibus);
        let state = SharedContextState::with_client(path, client);
        let ctx = InputContext::new(state.clone());

        ctx.set_client_commit_preedit((true,)).await;
        ctx.set_effective_post_process_key_event((true,)).await;

        let encoded = encode_post_process_events(
            &[
                ContextSignal::Commit("ㅇ".into()),
                ContextSignal::UpdatePreedit {
                    text: String::new(),
                    cursor_pos: 0,
                    visible: false,
                },
                ContextSignal::HidePreedit,
            ],
            true,
        )
        .expect("encode post process events");
        *state.post_process_events.lock().await = encoded;

        // First read drains all 4 entries ('c', 'm', 'm', 'h').
        let first = ctx.post_process_key_event().await;
        assert_eq!(first.len(), 4);
        assert_eq!(first[0].0, b'c');
        assert_eq!(first[1].0, b'm');
        assert_eq!(first[2].0, b'm');
        assert_eq!(first[3].0, b'h');

        // Second read returns empty.
        assert!(ctx.post_process_key_event().await.is_empty());

        // Disabling EffectivePostProcessKeyEvent drops any unconsumed stale entries.
        *state.post_process_events.lock().await =
            encode_post_process_events(&[ContextSignal::Commit("ㄴ".into())], true)
                .expect("encode stale entry");
        ctx.set_effective_post_process_key_event((false,)).await;
        assert!(ctx.post_process_key_event().await.is_empty());
    }

    #[tokio::test]
    async fn focus_in_and_focus_out_clear_level5_held_state() {
        let path = OwnedObjectPath::try_from("/org/freedesktop/IBus/InputContext_3")
            .expect("valid object path");
        let isolated_dir = PathBuf::from(format!(
            "/tmp/xuche-ibus-level5-nonexistent-{}",
            std::process::id()
        ));
        let client = InputClient::with_socket_dir(isolated_dir, ProtocolKind::Ibus);
        let state = SharedContextState::with_client(path, client);
        let ctx = InputContext::new(state.clone());

        state.level5_held.store(true, Ordering::Relaxed);
        ctx.focus_in().await;
        assert!(!state.level5_held.load(Ordering::Relaxed));

        state.level5_held.store(true, Ordering::Relaxed);
        let _ = state.focus_out_client().await;
        assert!(!state.level5_held.load(Ordering::Relaxed));
    }
}
