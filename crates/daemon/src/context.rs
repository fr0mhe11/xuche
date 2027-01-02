//! Central `ContextManager` owning per-context `HangulEngine` instances and mode scope.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use config::{Config, ModeScope};
use engine::HangulEngine;
use protocol::{
    ContextId, DaemonStatus, InputMode, InputRequest, InputResponse, KeyResponse, OutputEvent,
};

/// Cross-context duplicate-toggle guard window (covers dual-frontend forwarding
/// jitter ~0.5-5ms while never blocking intentional cross-window toggles).
pub const DUPLICATE_TOGGLE_WINDOW: Duration = Duration::from_millis(30);

/// Monotonic time source injected into `ContextManager` for deterministic tests.
pub trait Clock: Send + Sync + std::fmt::Debug {
    fn now(&self) -> Instant;
}

/// Production monotonic clock backed by `std::time::Instant::now`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LastToggle {
    context_id: ContextId,
    keysym: u32,
    pressed: bool,
    at: Instant,
}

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
    clock: Arc<dyn Clock>,
    last_toggle: Option<LastToggle>,
}

impl ContextManager {
    pub fn new(config: Config) -> Self {
        Self::with_clock(config, Arc::new(SystemClock))
    }

    pub fn with_clock(config: Config, clock: Arc<dyn Clock>) -> Self {
        let initial_mode = config.initial_mode;
        Self {
            config,
            next_id: 1,
            global_mode: initial_mode,
            last_broadcast_mode: initial_mode,
            focused_id: None,
            contexts: HashMap::new(),
            clock,
            last_toggle: None,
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
        self.last_toggle = None;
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

        // Guard against stuck `held_toggle_key` / `pending_release_toggle` when
        // both `FocusOut` and `KeyRelease` were missed before re-focusing.
        eng.clear_transient_key_state();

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

    fn is_duplicate_cross_context_toggle(
        &self,
        id: ContextId,
        keysym: u32,
        pressed: bool,
        now: Instant,
    ) -> bool {
        let Some(last) = self.last_toggle else {
            return false;
        };
        last.context_id != id
            && last.keysym == keysym
            && last.pressed == pressed
            && now.saturating_duration_since(last.at) <= DUPLICATE_TOGGLE_WINDOW
    }

    fn key_event(
        &mut self,
        id: ContextId,
        keycode: u32,
        keysym: u32,
        modifiers: protocol::Modifiers,
        pressed: bool,
    ) -> HandleResult {
        let now = self.clock.now();
        let is_dup_candidate = self.is_duplicate_cross_context_toggle(id, keysym, pressed, now);

        let Some(eng) = self.contexts.get_mut(&id) else {
            return HandleResult::response_only(unknown_context(id));
        };

        // Step 1: Sync this context with Global mode FIRST.
        // - In `Global + toggle_modifier_on_release = true`, when ctx_A just toggled on
        //   Alt_R Release and ctx_B receives the forwarded Alt_R Release ~1-5ms later,
        //   `set_mode(global_mode)` BOTH aligns ctx_B's mode (flushing any stale preedit
        //   on Hangul -> Latin) AND clears `pending_release_toggle = None`, so Step 2's
        //   `would_toggle()` naturally returns `false` and `process_key()` returns
        //   `KeyResponse::bypass()` (`handled: false`, preserving Press/Release symmetry).
        // - In `Global + toggle_modifier_on_release = false` (duplicate Press), `set_mode()`
        //   aligns ctx_B first, then Step 2 sees `would_toggle() == true` and suppresses
        //   the second toggle via `suppress_duplicate_toggle(..., true)` (`handled: true`
        //   + `held_toggle_key` armed).
        // - In `PerContext`, `sync_flush` is `None`, so both Press and Release duplicate
        //   toggles keep `would_toggle() == true` and are cleanly suppressed by Step 2
        //   without mutating ctx_B's mode, preedit, focus, or broadcasting `ModeChanged`.
        let sync_flush =
            if self.config.mode_scope == ModeScope::Global && eng.mode() != self.global_mode {
                Some(eng.set_mode(self.global_mode))
            } else {
                None
            };

        // Step 2: Suppress cross-context duplicate toggles within `DUPLICATE_TOGGLE_WINDOW`.
        let prev_mode = eng.mode();
        let suppressed_duplicate =
            is_dup_candidate && eng.would_toggle(keycode, keysym, modifiers, pressed);
        let mut key_resp = if suppressed_duplicate {
            eng.suppress_duplicate_toggle(keycode, keysym, pressed)
        } else {
            eng.process_key(keycode, keysym, modifiers, pressed)
        };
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
            self.last_toggle = Some(LastToggle {
                context_id: id,
                keysym,
                pressed,
                at: now,
            });
            self.focused_id = Some(id);
            true
        } else {
            false
        };

        // On active key presses (`pressed == true`) that were not suppressed as a
        // cross-context duplicate toggle, treat the receiving context as focused and
        // reconcile `ModeChanged` if its mode diverges from what output subscribers
        // (e.g. `xuche-tray`) were last shown — covers missed or out-of-order `FocusIn`
        // transitions between multi-window apps. Ignore stray `KeyRelease` from an
        // unfocused window (e.g. Alt+Tab).
        let focus_reconciled_mode = if pressed && !suppressed_duplicate {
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
    use std::sync::atomic::{AtomicU64, Ordering};

    #[derive(Debug)]
    struct ManualClock {
        base: Instant,
        offset_ms: AtomicU64,
    }

    impl ManualClock {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                base: Instant::now(),
                offset_ms: AtomicU64::new(0),
            })
        }

        fn advance_ms(&self, delta_ms: u64) {
            self.offset_ms.fetch_add(delta_ms, Ordering::Relaxed);
        }
    }

    impl Clock for ManualClock {
        fn now(&self) -> Instant {
            self.base + Duration::from_millis(self.offset_ms.load(Ordering::Relaxed))
        }
    }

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

    fn key_full(
        mgr: &mut ContextManager,
        id: ContextId,
        keycode: u32,
        sym: u32,
        modifiers: Modifiers,
        pressed: bool,
    ) -> HandleResult {
        mgr.handle(InputRequest::KeyEvent {
            id,
            keycode,
            keysym: sym,
            modifiers,
            pressed,
        })
    }

    #[test]
    fn global_mode_sync_preserves_commit_and_broadcasts_preedit_clear_on_key_event() {
        let clock = ManualClock::new();
        let mut mgr = ContextManager::with_clock(
            Config {
                mode_scope: ModeScope::Global,
                ..Config::default()
            },
            clock.clone(),
        );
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

        // Advance past cross-context duplicate window before ctx 2 intentionally toggles.
        clock.advance_ms(50);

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
        let clock = ManualClock::new();
        let mut mgr = ContextManager::with_clock(
            Config {
                mode_scope: ModeScope::Global,
                ..Config::default()
            },
            clock.clone(),
        );
        let c1 = create_ctx(&mut mgr);
        let c2 = create_ctx(&mut mgr);

        key(&mut mgr, c1, keysym::HANGUL);
        for ch in ['g', 'k', 's'] {
            key(&mut mgr, c1, ch as u32);
        }

        // Advance past cross-context duplicate window before ctx 2 intentionally toggles.
        clock.advance_ms(50);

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

    #[test]
    fn global_press_duplicate_toggle_suppresses_offset_mismatch_and_recovers_without_release() {
        let clock = ManualClock::new();
        let mut mgr = ContextManager::with_clock(
            Config {
                mode_scope: ModeScope::Global,
                initial_mode: InputMode::Latin,
                toggle_modifier_on_release: false,
                ..Config::default()
            },
            clock.clone(),
        );
        let wayland_ctx = create_ctx(&mut mgr);
        let ibus_ctx = create_ctx(&mut mgr);
        let qt_ctx = create_ctx(&mut mgr);

        // ctx_A toggles Latin -> Hangul with evdev keycode 100 (Alt_R).
        let first = key_full(
            &mut mgr,
            wayland_ctx,
            100,
            keysym::ALT_R,
            Modifiers::ALT,
            true,
        );
        assert_eq!(first.response, InputResponse::Key(KeyResponse::handled()));
        assert_eq!(
            first.events,
            vec![OutputEvent::ModeChanged {
                mode: InputMode::Hangul
            }]
        );
        assert_eq!(mgr.global_mode(), InputMode::Hangul);

        // +5ms: ibus_ctx arrives with mismatched X11 keycode 108 (evdev + 8) -> still suppressed.
        clock.advance_ms(5);
        let dup_ibus = key_full(&mut mgr, ibus_ctx, 108, keysym::ALT_R, Modifiers::ALT, true);
        assert_eq!(
            dup_ibus.response,
            InputResponse::Key(KeyResponse::handled())
        );
        assert!(dup_ibus.events.is_empty());
        assert_eq!(mgr.global_mode(), InputMode::Hangul);

        // +2ms: qt_ctx arrives with fallback keycode 0 -> also suppressed.
        clock.advance_ms(2);
        let dup_qt = key_full(&mut mgr, qt_ctx, 0, keysym::ALT_R, Modifiers::ALT, true);
        assert_eq!(dup_qt.response, InputResponse::Key(KeyResponse::handled()));
        assert!(dup_qt.events.is_empty());
        assert_eq!(mgr.global_mode(), InputMode::Hangul);

        // +300ms: OS auto-repeat on ibus_ctx stays suppressed because held_toggle_key was armed.
        clock.advance_ms(300);
        let repeat_ibus = key_full(&mut mgr, ibus_ctx, 108, keysym::ALT_R, Modifiers::ALT, true);
        assert_eq!(
            repeat_ibus.response,
            InputResponse::Key(KeyResponse::handled())
        );
        assert!(repeat_ibus.events.is_empty());
        assert_eq!(mgr.global_mode(), InputMode::Hangul);

        // Missing KeyRelease recovery via Reset, FocusOut, and FocusIn (no stuck held_toggle_key).
        let _ = mgr.handle(InputRequest::Reset { id: ibus_ctx });
        let after_reset = key_full(&mut mgr, ibus_ctx, 108, keysym::ALT_R, Modifiers::ALT, true);
        assert_eq!(
            after_reset.events,
            vec![OutputEvent::ModeChanged {
                mode: InputMode::Latin
            }]
        );
        assert_eq!(mgr.global_mode(), InputMode::Latin);

        // Re-arm held_toggle_key on qt_ctx via duplicate Shift+Space (must return handled=true
        // so Space never leaks), then recover via FocusIn without prior FocusOut or KeyRelease.
        clock.advance_ms(50);
        let _ = key_full(
            &mut mgr,
            wayland_ctx,
            57,
            keysym::SPACE,
            Modifiers::SHIFT,
            true,
        );
        assert_eq!(mgr.global_mode(), InputMode::Hangul);
        clock.advance_ms(5);
        let dup_space = key_full(&mut mgr, qt_ctx, 0, keysym::SPACE, Modifiers::SHIFT, true);
        assert_eq!(
            dup_space.response,
            InputResponse::Key(KeyResponse::handled())
        );
        assert!(dup_space.events.is_empty());

        clock.advance_ms(50);
        let _ = mgr.handle(InputRequest::FocusIn { id: qt_ctx });
        let after_focus_in = key_full(&mut mgr, qt_ctx, 0, keysym::SPACE, Modifiers::SHIFT, true);
        assert_eq!(
            after_focus_in.events,
            vec![OutputEvent::ModeChanged {
                mode: InputMode::Latin
            }]
        );
        assert_eq!(mgr.global_mode(), InputMode::Latin);

        // Also confirm FocusOut clears held_toggle_key without KeyRelease.
        clock.advance_ms(50);
        let _ = key_full(
            &mut mgr,
            wayland_ctx,
            122,
            keysym::HANGUL,
            Modifiers::empty(),
            true,
        );
        clock.advance_ms(5);
        let _ = key_full(
            &mut mgr,
            ibus_ctx,
            122,
            keysym::HANGUL,
            Modifiers::empty(),
            true,
        );
        assert_eq!(mgr.global_mode(), InputMode::Hangul);
        clock.advance_ms(50);
        let _ = mgr.handle(InputRequest::FocusOut { id: ibus_ctx });
        let after_focus_out = key_full(
            &mut mgr,
            ibus_ctx,
            122,
            keysym::HANGUL,
            Modifiers::empty(),
            true,
        );
        assert_eq!(
            after_focus_out.events,
            vec![OutputEvent::ModeChanged {
                mode: InputMode::Latin
            }]
        );
        assert_eq!(mgr.global_mode(), InputMode::Latin);
    }

    #[test]
    fn global_release_toggle_sync_flush_order_preserves_commit_and_prevents_double_toggle() {
        let clock = ManualClock::new();
        let mut mgr = ContextManager::with_clock(
            Config {
                mode_scope: ModeScope::Global,
                initial_mode: InputMode::Latin,
                toggle_modifier_on_release: true,
                ..Config::default()
            },
            clock.clone(),
        );
        let ctx_a = create_ctx(&mut mgr);
        let ctx_b = create_ctx(&mut mgr);

        // 1. Latin -> Hangul: both contexts receive forwarded Alt_R Press, then ctx_A releases first.
        let _ = key_full(&mut mgr, ctx_a, 100, keysym::ALT_R, Modifiers::ALT, true);
        clock.advance_ms(1);
        let _ = key_full(&mut mgr, ctx_b, 100, keysym::ALT_R, Modifiers::ALT, true);

        clock.advance_ms(80);
        let rel_a = key_full(
            &mut mgr,
            ctx_a,
            100,
            keysym::ALT_R,
            Modifiers::empty(),
            false,
        );
        assert_eq!(rel_a.response, InputResponse::Key(KeyResponse::bypass()));
        assert_eq!(
            rel_a.events,
            vec![OutputEvent::ModeChanged {
                mode: InputMode::Hangul
            }]
        );
        assert_eq!(mgr.global_mode(), InputMode::Hangul);

        // +2ms: forwarded Alt_R Release reaches ctx_B. sync_flush's set_mode(Hangul) aligns ctx_B
        // and clears pending_release_toggle before would_toggle(), returning bypass() with no re-toggle.
        clock.advance_ms(2);
        let rel_b = key_full(
            &mut mgr,
            ctx_b,
            100,
            keysym::ALT_R,
            Modifiers::empty(),
            false,
        );
        assert_eq!(rel_b.response, InputResponse::Key(KeyResponse::bypass()));
        assert!(rel_b.events.is_empty());
        assert_eq!(mgr.global_mode(), InputMode::Hangul);

        // 2. Hangul -> Latin while ctx_B holds active preedit "한": sync_flush must flush "한"
        //    and broadcast PreeditChanged("") while avoiding a second toggle on ctx_B's Release.
        for ch in ['g', 'k', 's'] {
            let _ = key(&mut mgr, ctx_b, ch as u32);
        }
        clock.advance_ms(50);
        let _ = key_full(&mut mgr, ctx_a, 100, keysym::ALT_R, Modifiers::ALT, true);
        clock.advance_ms(1);
        let _ = key_full(&mut mgr, ctx_b, 100, keysym::ALT_R, Modifiers::ALT, true);

        clock.advance_ms(80);
        let rel_a2 = key_full(
            &mut mgr,
            ctx_a,
            100,
            keysym::ALT_R,
            Modifiers::empty(),
            false,
        );
        assert_eq!(
            rel_a2.events,
            vec![OutputEvent::ModeChanged {
                mode: InputMode::Latin
            }]
        );
        assert_eq!(mgr.global_mode(), InputMode::Latin);

        clock.advance_ms(2);
        let rel_b2 = key_full(
            &mut mgr,
            ctx_b,
            100,
            keysym::ALT_R,
            Modifiers::empty(),
            false,
        );
        assert_eq!(
            rel_b2.response,
            InputResponse::Key(KeyResponse::flush_and_bypass("한".into()))
        );
        assert_eq!(
            rel_b2.events,
            vec![OutputEvent::PreeditChanged {
                text: String::new()
            }]
        );
        assert_eq!(mgr.global_mode(), InputMode::Latin);
    }

    #[test]
    fn per_context_release_toggle_suppresses_duplicate_preserving_mode_focus_and_symmetry() {
        let clock = ManualClock::new();
        let mut mgr = ContextManager::with_clock(
            Config {
                mode_scope: ModeScope::PerContext,
                initial_mode: InputMode::Latin,
                toggle_modifier_on_release: true,
                ..Config::default()
            },
            clock.clone(),
        );
        let ctx_a = create_ctx(&mut mgr);
        let ctx_b = create_ctx(&mut mgr);

        // Put ctx_B in Hangul while ctx_A stays Latin (out-of-phase PerContext).
        let _ = key_full(&mut mgr, ctx_b, 100, keysym::ALT_R, Modifiers::ALT, true);
        let _ = key_full(
            &mut mgr,
            ctx_b,
            100,
            keysym::ALT_R,
            Modifiers::empty(),
            false,
        );
        assert_eq!(mgr.active_mode(), InputMode::Hangul);
        clock.advance_ms(100);

        // Dual-forwarded Alt_R Press -> ctx_A then ctx_B.
        let _ = key_full(&mut mgr, ctx_a, 100, keysym::ALT_R, Modifiers::ALT, true);
        clock.advance_ms(1);
        let _ = key_full(&mut mgr, ctx_b, 100, keysym::ALT_R, Modifiers::ALT, true);

        // ctx_A Release toggles Latin -> Hangul, updates focused_id -> ctx_A, and broadcasts Hangul.
        clock.advance_ms(80);
        let rel_a = key_full(
            &mut mgr,
            ctx_a,
            100,
            keysym::ALT_R,
            Modifiers::empty(),
            false,
        );
        assert_eq!(rel_a.response, InputResponse::Key(KeyResponse::bypass()));
        assert_eq!(
            rel_a.events,
            vec![OutputEvent::ModeChanged {
                mode: InputMode::Hangul
            }]
        );
        assert_eq!(mgr.active_mode(), InputMode::Hangul);

        // +2ms: forwarded Alt_R Release hits ctx_B -> MUST be suppressed (no Hangul -> Latin flip,
        // no second ModeChanged, bypass() symmetry preserved, active_mode remains Hangul).
        clock.advance_ms(2);
        let rel_b = key_full(
            &mut mgr,
            ctx_b,
            100,
            keysym::ALT_R,
            Modifiers::empty(),
            false,
        );
        assert_eq!(rel_b.response, InputResponse::Key(KeyResponse::bypass()));
        assert!(rel_b.events.is_empty());
        assert_eq!(mgr.active_mode(), InputMode::Hangul);

        // Confirm ctx_B is still Hangul by typing 'r' -> composes "ㄱ".
        let check_b = key(&mut mgr, ctx_b, b'r' as u32);
        assert_eq!(
            check_b.response,
            InputResponse::Key(KeyResponse {
                handled: true,
                commit: None,
                preedit: Some("ㄱ".into()),
            })
        );

        // In-phase case: create ctx_C (Latin) and ctx_D (Latin); only ctx_C toggles to Hangul.
        clock.advance_ms(100);
        let ctx_c = create_ctx(&mut mgr);
        let ctx_d = create_ctx(&mut mgr);
        let _ = key_full(&mut mgr, ctx_c, 100, keysym::ALT_R, Modifiers::ALT, true);
        clock.advance_ms(1);
        let _ = key_full(&mut mgr, ctx_d, 100, keysym::ALT_R, Modifiers::ALT, true);
        clock.advance_ms(80);
        let rel_c = key_full(
            &mut mgr,
            ctx_c,
            100,
            keysym::ALT_R,
            Modifiers::empty(),
            false,
        );
        assert_eq!(
            rel_c.events,
            vec![OutputEvent::ModeChanged {
                mode: InputMode::Hangul
            }]
        );
        clock.advance_ms(2);
        let rel_d = key_full(
            &mut mgr,
            ctx_d,
            100,
            keysym::ALT_R,
            Modifiers::empty(),
            false,
        );
        assert_eq!(rel_d.response, InputResponse::Key(KeyResponse::bypass()));
        assert!(rel_d.events.is_empty());
        assert_eq!(mgr.active_mode(), InputMode::Hangul);

        // ctx_D remained Latin (unpolluted).
        let check_d = key(&mut mgr, ctx_d, b'r' as u32);
        assert_eq!(check_d.response, InputResponse::Key(KeyResponse::bypass()));
    }

    #[test]
    fn per_context_press_toggle_suppresses_duplicate_without_stealing_focus_or_flipping_mode() {
        let clock = ManualClock::new();
        let mut mgr = ContextManager::with_clock(
            Config {
                mode_scope: ModeScope::PerContext,
                initial_mode: InputMode::Latin,
                toggle_modifier_on_release: false,
                ..Config::default()
            },
            clock.clone(),
        );
        let ctx_a = create_ctx(&mut mgr);
        let ctx_b = create_ctx(&mut mgr);

        let press_a = key_full(&mut mgr, ctx_a, 57, keysym::SPACE, Modifiers::SHIFT, true);
        assert_eq!(press_a.response, InputResponse::Key(KeyResponse::handled()));
        assert_eq!(
            press_a.events,
            vec![OutputEvent::ModeChanged {
                mode: InputMode::Hangul
            }]
        );
        assert_eq!(mgr.active_mode(), InputMode::Hangul);

        // +2ms: duplicate Shift+Space Press on ctx_B (still Latin) must return handled=true,
        // NOT steal focus_id to ctx_B, and NOT broadcast ModeChanged(Latin).
        clock.advance_ms(2);
        let press_b = key_full(&mut mgr, ctx_b, 57, keysym::SPACE, Modifiers::SHIFT, true);
        assert_eq!(press_b.response, InputResponse::Key(KeyResponse::handled()));
        assert!(press_b.events.is_empty());
        assert_eq!(mgr.active_mode(), InputMode::Hangul);
        assert_eq!(mgr.status(1, None).mode, InputMode::Hangul);
    }

    #[test]
    fn duplicate_toggle_guard_boundaries_same_context_window_keysym_and_reload() {
        let clock = ManualClock::new();
        let mut mgr = ContextManager::with_clock(
            Config {
                mode_scope: ModeScope::Global,
                initial_mode: InputMode::Latin,
                toggle_modifier_on_release: false,
                ..Config::default()
            },
            clock.clone(),
        );
        let ctx_a = create_ctx(&mut mgr);
        let ctx_b = create_ctx(&mut mgr);

        // 1. Same context rapid double-tap within 5ms MUST toggle twice (never blocked).
        let _ = key_full(
            &mut mgr,
            ctx_a,
            122,
            keysym::HANGUL,
            Modifiers::empty(),
            true,
        );
        let _ = key_full(
            &mut mgr,
            ctx_a,
            122,
            keysym::HANGUL,
            Modifiers::empty(),
            false,
        );
        assert_eq!(mgr.global_mode(), InputMode::Hangul);

        clock.advance_ms(5);
        let _ = key_full(
            &mut mgr,
            ctx_a,
            122,
            keysym::HANGUL,
            Modifiers::empty(),
            true,
        );
        let _ = key_full(
            &mut mgr,
            ctx_a,
            122,
            keysym::HANGUL,
            Modifiers::empty(),
            false,
        );
        assert_eq!(mgr.global_mode(), InputMode::Latin);

        // 2. Exact boundary: +30ms (inclusive) suppressed, +31ms allowed.
        clock.advance_ms(50);
        let _ = key_full(
            &mut mgr,
            ctx_a,
            122,
            keysym::HANGUL,
            Modifiers::empty(),
            true,
        );
        assert_eq!(mgr.global_mode(), InputMode::Hangul);

        clock.advance_ms(30);
        let at_30 = key_full(
            &mut mgr,
            ctx_b,
            122,
            keysym::HANGUL,
            Modifiers::empty(),
            true,
        );
        assert_eq!(at_30.response, InputResponse::Key(KeyResponse::handled()));
        assert!(at_30.events.is_empty());
        assert_eq!(mgr.global_mode(), InputMode::Hangul);

        // Release on ctx_b, then advance 1ms (total 31ms > 30ms) -> toggle allowed.
        let _ = key_full(
            &mut mgr,
            ctx_b,
            122,
            keysym::HANGUL,
            Modifiers::empty(),
            false,
        );
        clock.advance_ms(1);
        let at_31 = key_full(
            &mut mgr,
            ctx_b,
            122,
            keysym::HANGUL,
            Modifiers::empty(),
            true,
        );
        assert_eq!(
            at_31.events,
            vec![OutputEvent::ModeChanged {
                mode: InputMode::Latin
            }]
        );
        assert_eq!(mgr.global_mode(), InputMode::Latin);

        // 3. Different toggle keysym within 5ms (Hangul vs Shift+Space) -> allowed.
        clock.advance_ms(5);
        let diff_sym = key_full(&mut mgr, ctx_a, 57, keysym::SPACE, Modifiers::SHIFT, true);
        assert_eq!(
            diff_sym.events,
            vec![OutputEvent::ModeChanged {
                mode: InputMode::Hangul
            }]
        );
        assert_eq!(mgr.global_mode(), InputMode::Hangul);

        // 4. After reload_config(), last_toggle is cleared so +5ms cross-context toggle works.
        let _ = mgr.reload_config(Config {
            mode_scope: ModeScope::Global,
            initial_mode: InputMode::Latin,
            toggle_modifier_on_release: false,
            ..Config::default()
        });
        clock.advance_ms(5);
        let after_reload = key_full(&mut mgr, ctx_b, 57, keysym::SPACE, Modifiers::SHIFT, true);
        assert_eq!(
            after_reload.events,
            vec![OutputEvent::ModeChanged {
                mode: InputMode::Latin
            }]
        );
        assert_eq!(mgr.global_mode(), InputMode::Latin);
    }
}
