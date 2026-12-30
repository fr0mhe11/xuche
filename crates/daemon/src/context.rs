//! Central `ContextManager` owning per-context `HangulEngine` instances and mode scope.

use std::collections::HashMap;

use config::{Config, ModeScope};
use engine::HangulEngine;
use protocol::{ContextId, InputMode, InputRequest, InputResponse, OutputEvent};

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
            focused_id: None,
            contexts: HashMap::new(),
        }
    }

    pub fn global_mode(&self) -> InputMode {
        self.global_mode
    }

    pub fn context_count(&self) -> usize {
        self.contexts.len()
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

        if self.config.mode_scope == ModeScope::Global && eng.mode() != self.global_mode {
            let _ = eng.set_mode(self.global_mode);
        }

        self.focused_id = Some(id);
        let events = vec![
            OutputEvent::FocusChanged { active: true },
            OutputEvent::ModeChanged { mode: eng.mode() },
        ];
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

    fn set_cursor_rect(
        &mut self,
        id: ContextId,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) -> HandleResult {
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
        if self.config.mode_scope == ModeScope::Global && eng.mode() != self.global_mode {
            let _ = eng.set_mode(self.global_mode);
        }

        let prev_mode = eng.mode();
        let key_resp = eng.process_key(keycode, keysym, modifiers, pressed);
        let new_mode = eng.mode();

        let mut events = Vec::new();
        if new_mode != prev_mode {
            if self.config.mode_scope == ModeScope::Global {
                self.global_mode = new_mode;
            }
            events.push(OutputEvent::ModeChanged { mode: new_mode });
        }
        if let Some(ref preedit) = key_resp.preedit {
            events.push(OutputEvent::PreeditChanged {
                text: preedit.clone(),
            });
        }

        HandleResult {
            response: InputResponse::Key(key_resp),
            events,
        }
    }
}

fn unknown_context(id: ContextId) -> InputResponse {
    InputResponse::Error {
        message: format!("unknown context id: {id}"),
    }
}
