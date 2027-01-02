//! Central `ContextManager` owning per-context `HangulEngine` instances and mode scope.

use std::collections::HashMap;

use config::{Config, ModeScope};
use engine::HangulEngine;
use protocol::{
    ContextId, DaemonStatus, InputMode, InputRequest, InputResponse, KeyResponse, OutputEvent,
};

/// Synchronous result of applying an `InputRequest` to `ContextManager`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandleResult {
    pub response: InputResponse,
    pub events: Vec<OutputEvent>,
}

impl HandleResult {
    fn response_only(response: InputResponse) -> Self {
        Self {
            response,
            events: Vec::new(),
        }
    }
}

/// Single source of truth for all active input contexts and global/per-context mode.
#[derive(Debug)]
pub struct ContextManager {
    config: Config,
    next_id: ContextId,
    global_mode: InputMode,
    /// Most recent mode broadcast to output subscribers (keeps `status()` and
    /// `key_event()` reconciliation aligned in `PerContext` mode).
    last_broadcast_mode: InputMode,
    focused_id: Option<ContextId>,
    contexts: HashMap<ContextId, HangulEngine>,
}

impl ContextManager {
    pub fn new(config: Config) -> Self {
        let initial_mode = config.initial_mode;
        Self {
            config,
            next_id: 1,
            global_mode: initial_mode,
            last_broadcast_mode: initial_mode,
            focused_id: None,
            contexts: HashMap::new(),
        }
    }

    pub fn global_mode(&self) -> InputMode {
        self.global_mode
    }

    /// Returns the mode currently in effect for output receivers (`xuche-tray`,
    /// `xuche status`): `global_mode` in `Global` scope, or the focused context's
    /// mode (falling back to `last_broadcast_mode`) in `PerContext` scope.
    pub fn active_mode(&self) -> InputMode {
        match self.config.mode_scope {
            ModeScope::Global => self.global_mode,
            ModeScope::PerContext => self
                .focused_id
                .and_then(|id| self.contexts.get(&id))
                .map(HangulEngine::mode)
                .unwrap_or(self.last_broadcast_mode),
        }
    }

    pub fn context_count(&self) -> usize {
        self.contexts.len()
    }

    /// Returns a live status snapshot of the daemon and its active configuration.
    pub fn status(&self, pid: u32, config_path: Option<String>) -> DaemonStatus {
        DaemonStatus {
            pid,
            layout: self.config.layout.as_str().to_string(),
            mode: self.active_mode(),
            mode_scope: self.config.mode_scope.as_str().to_string(),
            flexible_compose_order: self.config.flexible_compose_order,
            compose_choseong_ssang: self.config.compose_choseong_ssang,
            active_contexts: self.contexts.len(),
            config_path,
        }
    }

    /// Hot-reloads configuration across `ContextManager` and all active engines
    /// without restarting clients or dropping input mode.
    pub fn reload_config(&mut self, new_config: Config) -> Vec<OutputEvent> {
        let prev_active = self.active_mode();
        self.config = new_config.clone();
        if self.config.mode_scope == ModeScope::Global {
            self.global_mode = prev_active;
        }
        let mut events = Vec::new();
        for (&id, eng) in self.contexts.iter_mut() {
            let flush = eng.update_config(new_config.clone());
            if self.focused_id == Some(id) && flush.preedit.is_some() {
                events.push(OutputEvent::PreeditChanged {
                    text: String::new(),
                });
            }
        }
        let next_active = self.active_mode();
        if next_active != self.last_broadcast_mode {
            self.last_broadcast_mode = next_active;
            events.push(OutputEvent::ModeChanged { mode: next_active });
        }
        events
    }

    /// Processes an IPC `InputRequest`, returning the synchronous `InputResponse`
    /// and any `OutputEvent`s to broadcast asynchronously.
    pub fn handle(&mut self, request: InputRequest) -> HandleResult {
        match request {
            InputRequest::CreateContext { protocol: _ } => self.create_context(),
            InputRequest::DestroyContext { id } => self.destroy_context(id),
            InputRequest::FocusIn { id } => self.focus_in(id),
            InputRequest::FocusOut { id } => self.focus_out(id),
            InputRequest::Reset { id } => self.reset(id),
            InputRequest::SetCursorRect { id, x, y, w, h } => self.set_cursor_rect(id, x, y, w, h),
            InputRequest::KeyEvent {
                id,
                keycode,
                keysym,
                modifiers,
                pressed,
            } => self.key_event(id, keycode, keysym, modifiers, pressed),
            InputRequest::Status => HandleResult::response_only(InputResponse::Status(
                self.status(std::process::id(), None),
            )),
            InputRequest::ReloadConfig | InputRequest::Shutdown => {
                HandleResult::response_only(InputResponse::Error {
                    message: "control request must be handled by daemon server".to_string(),
                })
            }
        }
    }

    /// Cleans up a context when a client connection drops without calling `DestroyContext`.
    pub fn cleanup_context(&mut self, id: ContextId) -> Vec<OutputEvent> {
        self.destroy_context(id).events
    }

    fn create_context(&mut self) -> HandleResult {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);

        let initial_mode = match self.config.mode_scope {
            ModeScope::Global => self.global_mode,
            ModeScope::PerContext => self.config.initial_mode,
        };
        let eng = HangulEngine::with_mode(self.config.clone(), initial_mode);
        self.contexts.insert(id, eng);

        HandleResult::response_only(InputResponse::ContextCreated { id })
    }

    fn destroy_context(&mut self, id: ContextId) -> HandleResult {
        let mut events = Vec::new();
        if let Some(eng) = self.contexts.remove(&id) {
            if self.focused_id == Some(id) {
                self.focused_id = None;
                if eng.has_preedit() {
                    events.push(OutputEvent::PreeditChanged {
                        text: String::new(),
                    });
                }
                events.push(OutputEvent::FocusChanged { active: false });
            }
        }
        HandleResult {
            response: InputResponse::Ok,
            events,
        }
    }

    fn focus_in(&mut self, id: ContextId) -> HandleResult {
        let Some(eng) = self.contexts.get_mut(&id) else {
            return HandleResult::response_only(unknown_context(id));
        };

        let mut events = Vec::new();
        if self.config.mode_scope == ModeScope::Global && eng.mode() != self.global_mode {
            let sync_flush = eng.set_mode(self.global_mode);
            if sync_flush.preedit.is_some() {
                events.push(OutputEvent::PreeditChanged {
                    text: String::new(),
                });
            }
        }

        self.focused_id = Some(id);
        let mode = eng.mode();
        self.last_broadcast_mode = mode;
        events.push(OutputEvent::FocusChanged { active: true });
        events.push(OutputEvent::ModeChanged { mode });
        HandleResult {
            response: InputResponse::Ok,
            events,
        }
    }

    fn focus_out(&mut self, id: ContextId) -> HandleResult {
        let Some(eng) = self.contexts.get_mut(&id) else {
            return HandleResult::response_only(unknown_context(id));
        };

        let key_resp = eng.flush();
        let mut events = Vec::new();
        if key_resp.preedit.is_some() {
            events.push(OutputEvent::PreeditChanged {
                text: String::new(),
            });
        }
        if self.focused_id == Some(id) {
            self.focused_id = None;
            events.push(OutputEvent::FocusChanged { active: false });
        }

        HandleResult {
            response: InputResponse::Key(key_resp),
            events,
        }
    }

    fn reset(&mut self, id: ContextId) -> HandleResult {
        let Some(eng) = self.contexts.get_mut(&id) else {
            return HandleResult::response_only(unknown_context(id));
        };

        let key_resp = eng.reset();
        let mut events = Vec::new();
        if key_resp.preedit.is_some() {
            events.push(OutputEvent::PreeditChanged {
                text: String::new(),
            });
        }

        HandleResult {
            response: InputResponse::Key(key_resp),
            events,
        }
    }

    fn set_cursor_rect(&mut self, id: ContextId, x: i32, y: i32, w: i32, h: i32) -> HandleResult {
        if !self.contexts.contains_key(&id) {
            return HandleResult::response_only(unknown_context(id));
        }

        HandleResult {
            response: InputResponse::Ok,
            events: vec![OutputEvent::CursorRectChanged { x, y, w, h }],
        }
    }

    fn key_event(
        &mut self,
        id: ContextId,
        keycode: u32,
        keysym: u32,
        modifiers: protocol::Modifiers,
        pressed: bool,
    ) -> HandleResult {
        let Some(eng) = self.contexts.get_mut(&id) else {
            return HandleResult::response_only(unknown_context(id));
        };

        // Keep this context aligned with Global mode even if another context toggled it.
        let sync_flush =
            if self.config.mode_scope == ModeScope::Global && eng.mode() != self.global_mode {
                Some(eng.set_mode(self.global_mode))
            } else {
                None
            };

        let prev_mode = eng.mode();
        let mut key_resp = eng.process_key(keycode, keysym, modifiers, pressed);
        let new_mode = eng.mode();

        let mut events = Vec::new();
        let mut emitted_sync_clear = false;
        if let Some(flush) = sync_flush {
            if flush.preedit.is_some() {
                events.push(OutputEvent::PreeditChanged {
                    text: String::new(),
                });
                emitted_sync_clear = true;
            }
            key_resp = merge_sync_flush(flush, key_resp);
        }

        let mode_changed = if new_mode != prev_mode {
            if self.config.mode_scope == ModeScope::Global {
                self.global_mode = new_mode;
            }
            true
        } else {
            false
        };

        // On active key presses (`pressed == true`), treat the receiving context
        // as focused and reconcile `ModeChanged` if its mode diverges from what
        // output subscribers (e.g. `xuche-tray`) were last shown — covers missed
        // or out-of-order `FocusIn` transitions between multi-window apps.
        // Ignore stray `KeyRelease` from an unfocused window (e.g. Alt+Tab).
        let focus_reconciled_mode = if pressed {
            self.focused_id = Some(id);
            new_mode != self.last_broadcast_mode
        } else {
            false
        };

        if mode_changed || focus_reconciled_mode {
            self.last_broadcast_mode = new_mode;
            events.push(OutputEvent::ModeChanged { mode: new_mode });
        }
        if let Some(ref preedit) = key_resp.preedit {
            if !(emitted_sync_clear && preedit.is_empty()) {
                events.push(OutputEvent::PreeditChanged {
                    text: preedit.clone(),
                });
            }
        }

        HandleResult {
            response: InputResponse::Key(key_resp),
            events,
        }
    }
}

fn merge_sync_flush(sync_flush: KeyResponse, mut key_resp: KeyResponse) -> KeyResponse {
    key_resp.commit = match (sync_flush.commit, key_resp.commit) {
        (Some(mut flushed), Some(next)) => {
            flushed.push_str(&next);
            Some(flushed)
        }
        (flushed, next) => flushed.or(next),
    };
    key_resp.preedit = key_resp.preedit.or(sync_flush.preedit);
    key_resp
}

fn unknown_context(id: ContextId) -> InputResponse {
    InputResponse::Error {
        message: format!("unknown context id: {id}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{keysym, Modifiers, ProtocolKind};

    fn create_ctx(mgr: &mut ContextManager) -> ContextId {
        match mgr
            .handle(InputRequest::CreateContext {
                protocol: ProtocolKind::Test,
            })
            .response
        {
            InputResponse::ContextCreated { id } => id,
            other => panic!("unexpected response: {other:?}"),
        }
    }

    fn key(mgr: &mut ContextManager, id: ContextId, sym: u32) -> HandleResult {
        mgr.handle(InputRequest::KeyEvent {
            id,
            keycode: 0,
            keysym: sym,
            modifiers: Modifiers::empty(),
            pressed: true,
        })
    }

    #[test]
    fn global_mode_sync_preserves_commit_and_broadcasts_preedit_clear_on_key_event() {
        let mut mgr = ContextManager::new(Config {
            mode_scope: ModeScope::Global,
            ..Config::default()
        });
        let c1 = create_ctx(&mut mgr);
        let c2 = create_ctx(&mut mgr);

        // ctx 1 enters Hangul and composes "한".
        assert_eq!(
            key(&mut mgr, c1, keysym::HANGUL).response,
            InputResponse::Key(KeyResponse::handled())
        );
        for ch in ['g', 'k', 's'] {
            key(&mut mgr, c1, ch as u32);
        }

        // ctx 2 toggles Global mode back to Latin before ctx 1 receives FocusOut.
        assert_eq!(
            key(&mut mgr, c2, keysym::HANGUL).response,
            InputResponse::Key(KeyResponse::handled())
        );
        assert_eq!(mgr.global_mode(), InputMode::Latin);

        // ctx 1 receives 'a': must preserve flushed "한" commit, clear preedit, and broadcast "".
        let res = key(&mut mgr, c1, b'a' as u32);
        assert_eq!(
            res.response,
            InputResponse::Key(KeyResponse {
                handled: false,
                commit: Some("한".into()),
                preedit: Some(String::new()),
            })
        );
        assert_eq!(
            res.events,
            vec![OutputEvent::PreeditChanged {
                text: String::new()
            }]
        );
    }

    #[test]
    fn global_mode_sync_broadcasts_preedit_clear_on_focus_in() {
        let mut mgr = ContextManager::new(Config {
            mode_scope: ModeScope::Global,
            ..Config::default()
        });
        let c1 = create_ctx(&mut mgr);
        let c2 = create_ctx(&mut mgr);

        key(&mut mgr, c1, keysym::HANGUL);
        for ch in ['g', 'k', 's'] {
            key(&mut mgr, c1, ch as u32);
        }

        // ctx 2 toggles Global mode to Latin.
        key(&mut mgr, c2, keysym::HANGUL);

        // ctx 1 receives FocusIn while its local engine still held "한".
        let res = mgr.handle(InputRequest::FocusIn { id: c1 });
        assert_eq!(res.response, InputResponse::Ok);
        assert_eq!(
            res.events,
            vec![
                OutputEvent::PreeditChanged {
                    text: String::new()
                },
                OutputEvent::FocusChanged { active: true },
                OutputEvent::ModeChanged {
                    mode: InputMode::Latin
                },
            ]
        );
    }

    #[test]
    fn merge_sync_flush_concatenates_commits_and_prefers_key_preedit() {
        let flush = KeyResponse {
            handled: false,
            commit: Some("한".into()),
            preedit: Some(String::new()),
        };
        let next = KeyResponse {
            handled: true,
            commit: Some("가".into()),
            preedit: Some("나".into()),
        };
        assert_eq!(
            merge_sync_flush(flush.clone(), next),
            KeyResponse {
                handled: true,
                commit: Some("한가".into()),
                preedit: Some("나".into()),
            }
        );

        let bypass = KeyResponse::bypass();
        assert_eq!(
            merge_sync_flush(flush, bypass),
            KeyResponse {
                handled: false,
                commit: Some("한".into()),
                preedit: Some(String::new()),
            }
        );
    }

    #[test]
    fn per_context_status_and_key_press_reconcile_tray_mode_across_windows() {
        let mut mgr = ContextManager::new(Config {
            mode_scope: ModeScope::PerContext,
            initial_mode: InputMode::Latin,
            ..Config::default()
        });
        let win1 = create_ctx(&mut mgr);
        let win2 = create_ctx(&mut mgr);

        // Window 1 focuses and switches to Hangul.
        let _ = mgr.handle(InputRequest::FocusIn { id: win1 });
        let toggle = key(&mut mgr, win1, keysym::HANGUL);
        assert!(toggle.events.contains(&OutputEvent::ModeChanged {
            mode: InputMode::Hangul
        }));
        // `status()` must report the focused context's mode, not stale `global_mode`.
        assert_eq!(mgr.status(1, None).mode, InputMode::Hangul);

        // Even if Window 2 receives a key press without a winning `FocusIn`
        // (e.g. Chromium focus race), daemon must reconcile focus & broadcast Latin.
        let press_win2 = key(&mut mgr, win2, b'a' as u32);
        assert!(press_win2.events.contains(&OutputEvent::ModeChanged {
            mode: InputMode::Latin
        }));
        assert_eq!(mgr.status(1, None).mode, InputMode::Latin);

        // A stray KeyRelease on unfocused Window 1 (Hangul) must NOT steal focus
        // or flip the tray back to Hangul.
        let stray_release = mgr.handle(InputRequest::KeyEvent {
            id: win1,
            keycode: 0,
            keysym: keysym::ALT_L,
            modifiers: Modifiers::empty(),
            pressed: false,
        });
        assert!(!stray_release
            .events
            .iter()
            .any(|e| matches!(e, OutputEvent::ModeChanged { .. })));
        assert_eq!(mgr.status(1, None).mode, InputMode::Latin);

        // Pressing a key back in Window 1 reconciles focus & broadcasts Hangul.
        let press_win1 = key(&mut mgr, win1, b'r' as u32);
        assert!(press_win1.events.contains(&OutputEvent::ModeChanged {
            mode: InputMode::Hangul
        }));
        assert_eq!(mgr.status(1, None).mode, InputMode::Hangul);

        // Switching PerContext -> Global preserves the active window's mode.
        let _ = mgr.reload_config(Config {
            mode_scope: ModeScope::Global,
            initial_mode: InputMode::Latin,
            ..Config::default()
        });
        assert_eq!(mgr.global_mode(), InputMode::Hangul);
        assert_eq!(mgr.status(1, None).mode, InputMode::Hangul);
    }

    #[test]
    fn per_context_destroy_and_release_toggle_keep_mode_consistent() {
        let mut mgr = ContextManager::new(Config {
            mode_scope: ModeScope::PerContext,
            initial_mode: InputMode::Latin,
            toggle_modifier_on_release: true,
            ..Config::default()
        });
        let win1 = create_ctx(&mut mgr);
        let win2 = create_ctx(&mut mgr);

        // Solo modifier release toggle (`Alt_R` press then release) in win1 must broadcast Hangul.
        let _ = mgr.handle(InputRequest::FocusIn { id: win1 });
        let _ = mgr.handle(InputRequest::KeyEvent {
            id: win1,
            keycode: 0,
            keysym: keysym::ALT_R,
            modifiers: Modifiers::ALT,
            pressed: true,
        });
        let release_toggle = mgr.handle(InputRequest::KeyEvent {
            id: win1,
            keycode: 0,
            keysym: keysym::ALT_R,
            modifiers: Modifiers::empty(),
            pressed: false,
        });
        assert!(release_toggle.events.contains(&OutputEvent::ModeChanged {
            mode: InputMode::Hangul
        }));
        assert_eq!(mgr.status(1, None).mode, InputMode::Hangul);

        // Closing focused win1 clears focus while status keeps last_broadcast_mode,
        // and focusing/typing in win2 immediately switches to win2's Latin mode.
        let _ = mgr.handle(InputRequest::DestroyContext { id: win1 });
        assert_eq!(mgr.status(1, None).mode, InputMode::Hangul);
        let press_win2 = key(&mut mgr, win2, b'x' as u32);
        assert!(press_win2.events.contains(&OutputEvent::ModeChanged {
            mode: InputMode::Latin
        }));
        assert_eq!(mgr.status(1, None).mode, InputMode::Latin);
    }
}
