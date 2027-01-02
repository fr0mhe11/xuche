//! Per-window `ContextId` routing via `zwlr_foreign_toplevel_manager_v1`.
//!
//! Pure state machine decoupled from live Wayland proxies so arrival-order races,
//! compositor fallbacks, layer-shell surfaces, and `Closed` cleanup can be tested
//! deterministically without a running compositor.

use std::collections::HashMap;

use client_sdk::{InputClient, MultiContextClient};
use protocol::{KeyResponse, Modifiers};
use wayland_protocols_plasma::plasma_window_management::client::org_kde_plasma_window_management::State as PlasmaWindowState;
use wayland_protocols_wlr::foreign_toplevel::v1::client::zwlr_foreign_toplevel_handle_v1::State as ToplevelState;

use crate::log::log_debug;

/// Monotonic frontend-local window identifier (`1..`).
///
/// Decoupled from Wayland `ObjectId` so proxy ID reuse after `destroy()` can
/// never collide with stale context slots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ToplevelId(pub u64);

/// Logical input context target resolved from the currently active toplevel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContextKey {
    /// Single fallback context used when `zwlr_foreign_toplevel_manager_v1` is
    /// unavailable (e.g. KWin `v1`, Weston), after `Finished`, or when no toplevel
    /// is activated (e.g. exclusive layer-shell launchers like `wofi`/`rofi`).
    Fallback,
    /// Dedicated per-window context mapped 1:1 to a live foreign toplevel handle.
    Toplevel(ToplevelId),
}

impl ContextKey {
    /// Slot key passed to [`MultiContextClient`]. `0` is reserved exclusively for
    /// [`ContextKey::Fallback`]; toplevel IDs start at `1`.
    pub const fn slot_id(self) -> u64 {
        match self {
            Self::Fallback => 0,
            Self::Toplevel(ToplevelId(id)) => id,
        }
    }
}

/// Parses the native-endian `u32` array payload of `zwlr_foreign_toplevel_handle_v1::state`
/// and returns `true` if `State::Activated` is present.
pub fn parse_activated_state(raw: &[u8]) -> bool {
    let activated_val = ToplevelState::Activated as u32;
    raw.as_chunks::<4>()
        .0
        .iter()
        .any(|&chunk| u32::from_ne_bytes(chunk) == activated_val)
}

/// Parses the bitfield payload of `org_kde_plasma_window::state_changed`
/// and returns `true` if `org_kde_plasma_window_management::state::active` (`0x1`) is set.
pub const fn parse_plasma_active_state(flags: u32) -> bool {
    (flags & (PlasmaWindowState::Active as u32)) != 0
}

#[derive(Debug, Default)]
struct ToplevelEntry {
    app_id: String,
    pending_app_id: Option<String>,
    activated: bool,
    pending_activated: Option<bool>,
}

/// Tracks double-buffered `zwlr_foreign_toplevel_handle_v1` state across windows.
#[derive(Debug)]
pub struct ToplevelTracker {
    next_id: u64,
    entries: HashMap<ToplevelId, ToplevelEntry>,
    /// Activated toplevels ordered oldest -> most recently activated.
    active_order: Vec<ToplevelId>,
}

impl Default for ToplevelTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl ToplevelTracker {
    pub fn new() -> Self {
        Self {
            next_id: 1,
            entries: HashMap::new(),
            active_order: Vec::new(),
        }
    }

    pub fn register_new(&mut self) -> ToplevelId {
        let id = ToplevelId(self.next_id);
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.entries.insert(id, ToplevelEntry::default());
        id
    }

    pub fn on_app_id(&mut self, id: ToplevelId, app_id: String) {
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.pending_app_id = Some(app_id);
        }
    }

    pub fn on_state(&mut self, id: ToplevelId, activated: bool) {
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.pending_activated = Some(activated);
        }
    }

    /// Commits double-buffered properties on `zwlr_foreign_toplevel_handle_v1::done`.
    ///
    /// Returns `true` ONLY if [`active_toplevel`](Self::active_toplevel) changed.
    pub fn on_done(&mut self, id: ToplevelId) -> bool {
        let prev_active = self.active_toplevel();
        let Some(entry) = self.entries.get_mut(&id) else {
            return false;
        };

        if let Some(app_id) = entry.pending_app_id.take() {
            entry.app_id = app_id;
        }

        if let Some(now_activated) = entry.pending_activated.take() {
            let was_activated = entry.activated;
            entry.activated = now_activated;
            if !was_activated && now_activated {
                self.active_order.retain(|&x| x != id);
                self.active_order.push(id);
            } else if was_activated && !now_activated {
                self.active_order.retain(|&x| x != id);
            }
        }

        let new_active = self.active_toplevel();
        if new_active != prev_active {
            log_debug!(
                "toplevel: done id={} app_id={:?} active={:?}->{:?}",
                id.0,
                self.app_id(id).unwrap_or(""),
                prev_active,
                new_active,
            );
            true
        } else {
            false
        }
    }

    /// Removes a closed toplevel and returns `true` if [`active_toplevel`](Self::active_toplevel)
    /// changed.
    pub fn on_closed(&mut self, id: ToplevelId) -> bool {
        let prev_active = self.active_toplevel();
        let removed_app = self.entries.remove(&id).map(|e| e.app_id);
        self.active_order.retain(|&x| x != id);
        let new_active = self.active_toplevel();
        if removed_app.is_some() {
            log_debug!(
                "toplevel: closed id={} app_id={:?} active={:?}->{:?}",
                id.0,
                removed_app.as_deref().unwrap_or(""),
                prev_active,
                new_active,
            );
        }
        new_active != prev_active
    }

    /// Clears all tracked toplevels (e.g. on `zwlr_foreign_toplevel_manager_v1::finished`)
    /// and returns every removed [`ToplevelId`] for daemon context cleanup.
    pub fn on_finished(&mut self) -> Vec<ToplevelId> {
        self.active_order.clear();
        self.entries.drain().map(|(id, _)| id).collect()
    }

    pub fn active_toplevel(&self) -> Option<ToplevelId> {
        self.active_order.last().copied()
    }

    pub fn desired_context(&self) -> ContextKey {
        self.active_toplevel()
            .map_or(ContextKey::Fallback, ContextKey::Toplevel)
    }

    pub fn app_id(&self, id: ToplevelId) -> Option<&str> {
        self.entries.get(&id).map(|e| e.app_id.as_str())
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Minimal lifecycle interface used by `v1` and `v2` backends so existing
/// `InputClient`-based unit tests continue working unchanged.
pub(crate) trait ImeClient {
    fn focus_in(&mut self) -> bool;
    fn focus_out(&mut self) -> KeyResponse;
    fn reset(&mut self) -> KeyResponse;
}

impl ImeClient for InputClient {
    fn focus_in(&mut self) -> bool {
        InputClient::focus_in(self)
    }

    fn focus_out(&mut self) -> KeyResponse {
        InputClient::focus_out(self)
    }

    fn reset(&mut self) -> KeyResponse {
        InputClient::reset(self)
    }
}

/// Multiplexed daemon IPC backend abstraction (`MultiContextClient` in production,
/// recording mock in unit tests).
pub trait ContextBackend {
    fn is_connected(&self) -> bool;
    fn focus_in(&mut self, slot: u64) -> bool;
    fn focus_out(&mut self, slot: u64) -> KeyResponse;
    fn reset(&mut self, slot: u64) -> KeyResponse;
    fn key_event(
        &mut self,
        slot: u64,
        keycode: u32,
        keysym: u32,
        modifiers: Modifiers,
        pressed: bool,
    ) -> KeyResponse;
    fn destroy_slot(&mut self, slot: u64);
}

impl ContextBackend for MultiContextClient {
    fn is_connected(&self) -> bool {
        MultiContextClient::is_connected(self)
    }

    fn focus_in(&mut self, slot: u64) -> bool {
        MultiContextClient::focus_in(self, slot)
    }

    fn focus_out(&mut self, slot: u64) -> KeyResponse {
        MultiContextClient::focus_out(self, slot)
    }

    fn reset(&mut self, slot: u64) -> KeyResponse {
        MultiContextClient::reset(self, slot)
    }

    fn key_event(
        &mut self,
        slot: u64,
        keycode: u32,
        keysym: u32,
        modifiers: Modifiers,
        pressed: bool,
    ) -> KeyResponse {
        MultiContextClient::key_event(self, slot, keycode, keysym, modifiers, pressed)
    }

    fn destroy_slot(&mut self, slot: u64) {
        MultiContextClient::destroy_slot(self, slot);
    }
}

/// Routes Wayland IM lifecycle and key events to per-window daemon contexts.
///
/// Key invariants:
/// - **Zero IPC while IM inactive (`im_active == false`):** Toplevel changes for
///   XWayland, GTK/Qt direct-plugin, or non-text windows never touch `xuche-daemon`.
/// - **Batch-boundary reconciliation (`reconcile_context`):** Toplevel updates mark
///   `context_dirty` and switch contexts only after `dispatch_pending` drains (or
///   before the next key event), avoiding spurious `Fallback` flashes when a
///   compositor queues `[toplevel A off, toplevel B on, v2 Deactivate]` together.
/// - **Reverse-order race recovery:** When `v2 Activate` arrives before
///   `toplevel B Activated + Done`, `reconcile_context` performs
///   `FocusOut(provisional) -> FocusIn(B)` immediately so mode broadcasts and
///   subsequent keys target Window B cleanly.
pub struct ContextRouter<B: ContextBackend> {
    backend: B,
    tracker: ToplevelTracker,
    im_active: bool,
    focused_ctx: Option<ContextKey>,
    context_dirty: bool,
}

impl<B: ContextBackend> ContextRouter<B> {
    pub fn new(backend: B) -> Self {
        Self {
            backend,
            tracker: ToplevelTracker::new(),
            im_active: false,
            focused_ctx: None,
            context_dirty: false,
        }
    }

    pub fn is_connected(&self) -> bool {
        self.backend.is_connected()
    }

    pub fn on_toplevel_created(&mut self) -> ToplevelId {
        self.tracker.register_new()
    }

    pub fn on_toplevel_app_id(&mut self, id: ToplevelId, app_id: String) {
        self.tracker.on_app_id(id, app_id);
    }

    pub fn on_toplevel_state(&mut self, id: ToplevelId, activated: bool) {
        self.tracker.on_state(id, activated);
    }

    pub fn on_toplevel_done(&mut self, id: ToplevelId) {
        if self.tracker.on_done(id) && self.im_active {
            self.context_dirty = true;
        }
    }

    /// Applies a non-double-buffered window activation update immediately
    /// (used by KDE `org_kde_plasma_window::state_changed`).
    pub fn on_toplevel_state_immediate(&mut self, id: ToplevelId, activated: bool) {
        self.tracker.on_state(id, activated);
        if self.tracker.on_done(id) && self.im_active {
            self.context_dirty = true;
        }
    }

    pub fn on_toplevel_closed(&mut self, id: ToplevelId) {
        let active_changed = self.tracker.on_closed(id);
        let key = ContextKey::Toplevel(id);
        if self.focused_ctx == Some(key) {
            self.focused_ctx = None;
            if self.im_active {
                self.context_dirty = true;
            }
        }
        self.backend.destroy_slot(key.slot_id());
        if active_changed && self.im_active {
            self.context_dirty = true;
        }
    }

    pub fn on_manager_finished(&mut self) {
        for id in self.tracker.on_finished() {
            let key = ContextKey::Toplevel(id);
            if self.focused_ctx == Some(key) {
                self.focused_ctx = None;
            }
            self.backend.destroy_slot(key.slot_id());
        }
        if self.im_active && self.focused_ctx != Some(ContextKey::Fallback) {
            self.context_dirty = true;
        }
    }

    /// Reconciles `focused_ctx` with the latest committed `active_toplevel` when
    /// `im_active == true`.
    ///
    /// Returns the `FocusOut` flush response from the previous context if a switch
    /// occurred (so callers can apply any rare mid-race commit/preedit clear).
    pub fn reconcile_context(&mut self) -> Option<KeyResponse> {
        if !self.context_dirty {
            return None;
        }
        self.context_dirty = false;
        if !self.im_active {
            return None;
        }

        let desired = self.tracker.desired_context();
        if self.focused_ctx == Some(desired) {
            return None;
        }

        log_debug!("router: reconcile {:?} -> {:?}", self.focused_ctx, desired);
        let flush = self
            .focused_ctx
            .take()
            .map(|prev| self.backend.focus_out(prev.slot_id()));
        self.focused_ctx = Some(desired);
        let _ = self.backend.focus_in(desired.slot_id());
        flush
    }

    pub fn key_event(
        &mut self,
        keycode: u32,
        keysym: u32,
        modifiers: Modifiers,
        pressed: bool,
    ) -> KeyResponse {
        let target = self
            .focused_ctx
            .unwrap_or_else(|| self.tracker.desired_context());
        self.backend
            .key_event(target.slot_id(), keycode, keysym, modifiers, pressed)
    }

    #[cfg(test)]
    pub fn backend(&self) -> &B {
        &self.backend
    }

    #[cfg(test)]
    pub fn tracker(&self) -> &ToplevelTracker {
        &self.tracker
    }

    #[cfg(test)]
    pub fn focused_context(&self) -> Option<ContextKey> {
        self.focused_ctx
    }
}

impl<B: ContextBackend> ImeClient for ContextRouter<B> {
    fn focus_in(&mut self) -> bool {
        self.im_active = true;
        self.context_dirty = false;
        let target = self.tracker.desired_context();
        if let Some(prev) = self.focused_ctx {
            if prev != target {
                let _ = self.backend.focus_out(prev.slot_id());
            }
        }
        self.focused_ctx = Some(target);
        log_debug!("router: focus_in {:?}", target);
        self.backend.focus_in(target.slot_id())
    }

    fn focus_out(&mut self) -> KeyResponse {
        self.im_active = false;
        self.context_dirty = false;
        if let Some(prev) = self.focused_ctx.take() {
            log_debug!("router: focus_out {:?}", prev);
            self.backend.focus_out(prev.slot_id())
        } else {
            KeyResponse::bypass()
        }
    }

    fn reset(&mut self) -> KeyResponse {
        let target = self
            .focused_ctx
            .unwrap_or_else(|| self.tracker.desired_context());
        log_debug!("router: reset {:?}", target);
        self.backend.reset(target.slot_id())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use client_sdk::{query_status, OutputSubscriber};
    use config::{Config, ModeScope};
    use protocol::{keysym, InputMode, OutputEvent, ProtocolKind};
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    #[derive(Debug, PartialEq, Eq)]
    enum Op {
        FocusIn(u64),
        FocusOut(u64),
        Reset(u64),
        Key(u64, u32),
        Destroy(u64),
    }

    #[derive(Default)]
    struct MockBackend {
        ops: Vec<Op>,
        next_focus_out: Option<KeyResponse>,
    }

    impl ContextBackend for MockBackend {
        fn is_connected(&self) -> bool {
            true
        }

        fn focus_in(&mut self, slot: u64) -> bool {
            self.ops.push(Op::FocusIn(slot));
            true
        }

        fn focus_out(&mut self, slot: u64) -> KeyResponse {
            self.ops.push(Op::FocusOut(slot));
            self.next_focus_out
                .take()
                .unwrap_or_else(KeyResponse::bypass)
        }

        fn reset(&mut self, slot: u64) -> KeyResponse {
            self.ops.push(Op::Reset(slot));
            KeyResponse::bypass()
        }

        fn key_event(
            &mut self,
            slot: u64,
            _keycode: u32,
            keysym: u32,
            _modifiers: Modifiers,
            _pressed: bool,
        ) -> KeyResponse {
            self.ops.push(Op::Key(slot, keysym));
            KeyResponse::bypass()
        }

        fn destroy_slot(&mut self, slot: u64) {
            self.ops.push(Op::Destroy(slot));
        }
    }

    fn state_bytes(states: &[ToplevelState]) -> Vec<u8> {
        let mut buf = Vec::with_capacity(states.len() * 4);
        for &s in states {
            buf.extend_from_slice(&(s as u32).to_ne_bytes());
        }
        buf
    }

    #[test]
    fn parse_activated_state_decodes_native_endian_array() {
        assert!(!parse_activated_state(&[]));
        assert!(!parse_activated_state(&state_bytes(&[
            ToplevelState::Maximized,
            ToplevelState::Fullscreen,
        ])));
        assert!(parse_activated_state(&state_bytes(&[
            ToplevelState::Maximized,
            ToplevelState::Activated,
        ])));
        // Trailing truncated bytes must not panic.
        assert!(!parse_activated_state(&[2, 0]));
    }

    #[test]
    fn parse_plasma_active_state_checks_active_bit_only() {
        assert!(!parse_plasma_active_state(0));
        assert!(!parse_plasma_active_state(
            PlasmaWindowState::Minimized as u32 | PlasmaWindowState::Maximized as u32
        ));
        assert!(parse_plasma_active_state(PlasmaWindowState::Active as u32));
        assert!(parse_plasma_active_state(
            PlasmaWindowState::Active as u32
                | PlasmaWindowState::Maximized as u32
                | PlasmaWindowState::Skiptaskbar as u32
        ));
    }

    #[test]
    fn plasma_immediate_state_changed_unmapped_before_initial_state_and_consecutive_activate_race()
    {
        let mut router = ContextRouter::new(MockBackend::default());
        let win_a = router.on_toplevel_created();
        let win_b = router.on_toplevel_created();
        let ephemeral = router.on_toplevel_created();

        // Ephemeral window closes (`unmapped`) BEFORE `initial_state`: must clean up cleanly
        // and any subsequent `initial_state` (`on_toplevel_done`) must be a safe no-op.
        router.on_toplevel_closed(ephemeral);
        router.on_toplevel_done(ephemeral);
        assert_eq!(router.tracker().len(), 2);

        // Initial active window A via `state_changed(Active)` + `initial_state`.
        router.on_toplevel_app_id(win_a, "org.kde.kwrite".into());
        router.on_toplevel_state_immediate(win_a, true);
        router.on_toplevel_done(win_a);
        assert!(router.focus_in());
        assert_eq!(router.focused_context(), Some(ContextKey::Toplevel(win_a)));

        // KWin consecutive Activate (without Deactivate -> `transition_activate` calls
        // `focus_out` then `focus_in`) arriving BEFORE plasma `state_changed` for win_b.
        let _ = router.focus_out();
        assert!(router.focus_in()); // Provisional win_a
        router.on_toplevel_app_id(win_b, "firefox".into());
        router.on_toplevel_state_immediate(win_a, false);
        router.on_toplevel_state_immediate(win_b, true);

        // Batch-end reconcile switches win_a -> win_b directly without touching Fallback.
        assert_eq!(router.reconcile_context(), Some(KeyResponse::bypass()));
        assert_eq!(router.focused_context(), Some(ContextKey::Toplevel(win_b)));

        // Same-batch `state_changed` BEFORE KWin consecutive Activate (`focus_out -> focus_in`):
        // must flush win_b and immediately bind win_a with zero extra reconcile.
        router.on_toplevel_state_immediate(win_b, false);
        router.on_toplevel_state_immediate(win_a, true);
        let _ = router.focus_out();
        assert!(router.focus_in());
        assert_eq!(router.reconcile_context(), None);
        assert_eq!(router.focused_context(), Some(ContextKey::Toplevel(win_a)));

        assert_eq!(
            router.backend().ops,
            vec![
                Op::Destroy(ephemeral.0),
                Op::FocusIn(win_a.0),
                Op::FocusOut(win_a.0),
                Op::FocusIn(win_a.0),
                Op::FocusOut(win_a.0),
                Op::FocusIn(win_b.0),
                Op::FocusOut(win_b.0),
                Op::FocusIn(win_a.0),
            ]
        );
    }

    #[test]
    fn fallback_without_manager_and_during_layer_shell_popup() {
        let mut router = ContextRouter::new(MockBackend::default());

        // No foreign_toplevel_manager -> Fallback (slot 0).
        assert!(router.focus_in());
        assert_eq!(router.focused_context(), Some(ContextKey::Fallback));
        let _ = router.key_event(0, b'a' as u32, Modifiers::empty(), true);
        let _ = router.focus_out();

        // Now window A becomes active.
        let win_a = router.on_toplevel_created();
        router.on_toplevel_app_id(win_a, "org.gnome.TextEditor".into());
        router.on_toplevel_state(win_a, true);
        router.on_toplevel_done(win_a);

        assert!(router.focus_in());
        assert_eq!(router.focused_context(), Some(ContextKey::Toplevel(win_a)));

        // Layer-shell launcher (`wofi`) takes focus: win_a loses Activated -> Fallback.
        let _ = router.focus_out();
        router.on_toplevel_state(win_a, false);
        router.on_toplevel_done(win_a);
        assert!(router.focus_in());
        assert_eq!(router.focused_context(), Some(ContextKey::Fallback));

        // Closing launcher restores win_a.
        let _ = router.focus_out();
        router.on_toplevel_state(win_a, true);
        router.on_toplevel_done(win_a);
        assert!(router.focus_in());
        assert_eq!(router.focused_context(), Some(ContextKey::Toplevel(win_a)));

        assert_eq!(
            router.backend().ops,
            vec![
                Op::FocusIn(0),
                Op::Key(0, b'a' as u32),
                Op::FocusOut(0),
                Op::FocusIn(win_a.0),
                Op::FocusOut(win_a.0),
                Op::FocusIn(0),
                Op::FocusOut(0),
                Op::FocusIn(win_a.0),
            ]
        );
    }

    #[test]
    fn reverse_order_v2_activate_before_toplevel_activated_reconciles_cleanly() {
        let mut router = ContextRouter::new(MockBackend::default());
        let win_a = router.on_toplevel_created();
        let win_b = router.on_toplevel_created();

        // Initially focused in win_a.
        router.on_toplevel_state(win_a, true);
        router.on_toplevel_done(win_a);
        router.focus_in();

        // Race: v2 Deactivate -> v2 Activate arrives BEFORE toplevel B Activated + Done.
        router.focus_out();
        router.focus_in(); // Provisionally binds to win_a (still active_toplevel).
        assert_eq!(router.focused_context(), Some(ContextKey::Toplevel(win_a)));

        // Late toplevel switch arrives in same batch: A off, B on.
        router.on_toplevel_state(win_a, false);
        router.on_toplevel_done(win_a);
        router.on_toplevel_state(win_b, true);
        router.on_toplevel_done(win_b);

        // Batch-end reconcile switches directly win_a -> win_b (no Fallback hop).
        assert_eq!(router.reconcile_context(), Some(KeyResponse::bypass()));
        assert_eq!(router.focused_context(), Some(ContextKey::Toplevel(win_b)));
        let _ = router.key_event(0, b'x' as u32, Modifiers::empty(), true);

        assert_eq!(
            router.backend().ops,
            vec![
                Op::FocusIn(win_a.0),
                Op::FocusOut(win_a.0),
                Op::FocusIn(win_a.0),
                Op::FocusOut(win_a.0),
                Op::FocusIn(win_b.0),
                Op::Key(win_b.0, b'x' as u32),
            ]
        );
    }

    #[test]
    fn same_batch_toplevel_switch_before_v2_deactivate_avoids_spurious_focus_in() {
        let mut router = ContextRouter::new(MockBackend::default());
        let win_a = router.on_toplevel_created();
        let win_b = router.on_toplevel_created();

        router.on_toplevel_state(win_a, true);
        router.on_toplevel_done(win_a);
        router.focus_in();

        // Same Wayland read batch: toplevel A off -> toplevel B on (e.g. XWayland app)
        // -> v2 Deactivate arrives right after in the same dispatch_pending().
        router.on_toplevel_state(win_a, false);
        router.on_toplevel_done(win_a);
        router.on_toplevel_state(win_b, true);
        router.on_toplevel_done(win_b);
        router.focus_out();
        assert_eq!(router.reconcile_context(), None);

        // Must ONLY have sent FocusOut(win_a); ZERO FocusIn(0) or FocusIn(win_b)!
        assert_eq!(
            router.backend().ops,
            vec![Op::FocusIn(win_a.0), Op::FocusOut(win_a.0)]
        );
    }

    #[test]
    fn out_of_order_deactivation_and_non_activation_state_updates_preserve_active_window() {
        let mut router = ContextRouter::new(MockBackend::default());
        let win_a = router.on_toplevel_created();
        let win_b = router.on_toplevel_created();

        router.on_toplevel_state(win_a, true);
        router.on_toplevel_done(win_a);
        router.focus_in();

        // B activates BEFORE A deactivates: A's late deactivation MUST NOT clear B.
        router.on_toplevel_state(win_b, true);
        router.on_toplevel_done(win_b);
        router.on_toplevel_state(win_a, false);
        router.on_toplevel_done(win_a);
        assert_eq!(router.tracker().active_toplevel(), Some(win_b));
        assert!(router.reconcile_context().is_some());

        // Non-focus state change (e.g. Maximize while still Activated) produces 0 IPC.
        router.on_toplevel_state(win_b, true);
        router.on_toplevel_done(win_b);
        assert_eq!(router.reconcile_context(), None);

        assert_eq!(
            router.backend().ops,
            vec![
                Op::FocusIn(win_a.0),
                Op::FocusOut(win_a.0),
                Op::FocusIn(win_b.0),
            ]
        );
    }

    #[test]
    fn inactive_im_toplevel_switches_emit_zero_ipc() {
        let mut router = ContextRouter::new(MockBackend::default());
        let win_a = router.on_toplevel_created();
        let win_b = router.on_toplevel_created();

        // Switch between non-v2 windows (e.g. XWayland/XIM or GTK/Qt direct plugins).
        router.on_toplevel_state(win_a, true);
        router.on_toplevel_done(win_a);
        router.on_toplevel_state(win_a, false);
        router.on_toplevel_done(win_a);
        router.on_toplevel_state(win_b, true);
        router.on_toplevel_done(win_b);
        assert_eq!(router.reconcile_context(), None);

        assert!(router.backend().ops.is_empty());
    }

    #[test]
    fn closed_and_manager_finished_clean_up_without_leaks() {
        let mut router = ContextRouter::new(MockBackend::default());
        let win_a = router.on_toplevel_created();
        let win_b = router.on_toplevel_created();
        let win_c = router.on_toplevel_created();

        router.on_toplevel_state(win_a, true);
        router.on_toplevel_done(win_a);
        router.focus_in();

        // Closing focused win_a while im_active destroys win_a and reconciles to Fallback.
        router.on_toplevel_closed(win_a);
        assert_eq!(router.focused_context(), None);
        assert_eq!(router.reconcile_context(), None); // No FocusOut on already-destroyed win_a
        assert_eq!(router.focused_context(), Some(ContextKey::Fallback));
        assert_eq!(router.tracker().len(), 2);

        // Manager Finished destroys remaining toplevels and stays on Fallback.
        router.on_manager_finished();
        assert_eq!(router.tracker().len(), 0);
        assert_eq!(router.focused_context(), Some(ContextKey::Fallback));
        assert!(router.backend().ops.contains(&Op::Destroy(win_a.0)));
        assert!(router.backend().ops.contains(&Op::Destroy(win_b.0)));
        assert!(router.backend().ops.contains(&Op::Destroy(win_c.0)));
    }

    static DAEMON_TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

    struct TempSocketDir(PathBuf);

    impl TempSocketDir {
        fn new(name: &str) -> Self {
            let id = DAEMON_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "xuche-wl-toplevel-{name}-{}-{id}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp socket dir");
            Self(path)
        }
    }

    impl Drop for TempSocketDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn drain_mode_events(sub: &mut OutputSubscriber) -> Vec<InputMode> {
        let mut modes = Vec::new();
        while let Ok(Some(ev)) = sub.next_event() {
            if let OutputEvent::ModeChanged { mode } = ev {
                modes.push(mode);
            }
        }
        modes
    }

    fn wait_subscriber_ready(
        router: &mut ContextRouter<MultiContextClient>,
        sub: &mut OutputSubscriber,
    ) {
        for _ in 0..20 {
            let _ = router.focus_in();
            if matches!(sub.next_event(), Ok(Some(_))) {
                let _ = drain_mode_events(sub);
                let _ = router.focus_out();
                let _ = drain_mode_events(sub);
                return;
            }
        }
        panic!("output subscriber did not become ready");
    }

    #[test]
    fn real_daemon_per_context_isolates_windows_handles_race_and_cleans_up_on_close() {
        let dir = TempSocketDir::new("per-ctx");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio rt");

        let running = rt
            .block_on(async {
                daemon::start_server(
                    &dir.0,
                    Config {
                        mode_scope: ModeScope::PerContext,
                        initial_mode: InputMode::Latin,
                        ..Config::default()
                    },
                )
            })
            .expect("start daemon");

        let socket_dir = dir.0.clone();
        let test_handle = std::thread::spawn(move || {
            let mut sub =
                OutputSubscriber::connect_in_dir(&socket_dir).expect("connect subscriber");
            sub.set_read_timeout(Some(Duration::from_millis(50)))
                .expect("set timeout");

            let client = MultiContextClient::with_socket_dir(&socket_dir, ProtocolKind::Wayland);
            let mut router = ContextRouter::new(client);

            let editor = router.on_toplevel_created();
            let browser = router.on_toplevel_created();
            let unused = router.on_toplevel_created();

            // Synchronize subscriber before testing mode broadcasts (uses editor slot).
            router.on_toplevel_state(editor, true);
            router.on_toplevel_done(editor);
            wait_subscriber_ready(&mut router, &mut sub);

            // Focus GNOME Text Editor -> toggle Hangul -> compose 'ㄱ' ('r').
            assert!(router.focus_in());
            let toggle = router.key_event(0, keysym::HANGUL, Modifiers::empty(), true);
            assert!(toggle.handled);
            let r_editor = router.key_event(0, b'r' as u32, Modifiers::empty(), true);
            assert_eq!(r_editor.preedit.as_deref(), Some("ㄱ"));

            // Switch to Helium (reverse-order race: v2 Deactivate + Activate arrive before
            // toplevel browser Activated + Done).
            let _ = drain_mode_events(&mut sub);
            let flush_editor = router.focus_out();
            assert_eq!(flush_editor.commit.as_deref(), Some("ㄱ"));
            assert!(router.focus_in()); // Provisional editor
            router.on_toplevel_state(editor, false);
            router.on_toplevel_done(editor);
            router.on_toplevel_state(browser, true);
            router.on_toplevel_done(browser);
            let _ = router.reconcile_context();

            // Mode broadcast must reconcile to Latin for Helium before any key press!
            let modes_to_browser = drain_mode_events(&mut sub);
            assert_eq!(modes_to_browser.last().copied(), Some(InputMode::Latin));

            // Typing 'r' in Helium must bypass (Latin).
            let r_browser = router.key_event(0, b'r' as u32, Modifiers::empty(), true);
            assert!(!r_browser.handled);

            // Switch back to GNOME Text Editor (normal order): still Hangul!
            let _ = drain_mode_events(&mut sub);
            let _ = router.focus_out();
            router.on_toplevel_state(browser, false);
            router.on_toplevel_done(browser);
            router.on_toplevel_state(editor, true);
            router.on_toplevel_done(editor);
            assert!(router.focus_in());
            let modes_to_editor = drain_mode_events(&mut sub);
            assert_eq!(modes_to_editor.last().copied(), Some(InputMode::Hangul));
            let r_back = router.key_event(0, b'r' as u32, Modifiers::empty(), true);
            assert_eq!(r_back.preedit.as_deref(), Some("ㄱ"));

            // Verify lazy allocation: only editor + browser created (unused never allocated).
            let status_open = query_status(&socket_dir).expect("status");
            assert_eq!(status_open.active_contexts, 2);

            // Closing all three windows leaves 0 daemon contexts.
            let _ = router.focus_out();
            router.on_toplevel_closed(unused);
            router.on_toplevel_closed(browser);
            router.on_toplevel_closed(editor);
            let status_closed = query_status(&socket_dir).expect("status");
            assert_eq!(status_closed.active_contexts, 0);
        });

        rt.block_on(async {
            while !test_handle.is_finished() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            running.shutdown().await;
        });
        test_handle.join().expect("test thread");
    }

    #[test]
    fn real_daemon_global_mode_non_regression_and_live_reload_scope() {
        let dir = TempSocketDir::new("global");
        let cfg_path = dir.0.join("config.toml");
        fs::write(&cfg_path, "mode_scope = \"global\"\n").expect("write initial config");

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio rt");

        let running = rt
            .block_on(async {
                daemon::start_server_with_config_path(
                    &dir.0,
                    Config {
                        mode_scope: ModeScope::Global,
                        initial_mode: InputMode::Latin,
                        ..Config::default()
                    },
                    Some(cfg_path.clone()),
                )
            })
            .expect("start daemon");

        let socket_dir = dir.0.clone();
        let test_handle = std::thread::spawn(move || {
            let client = MultiContextClient::with_socket_dir(&socket_dir, ProtocolKind::Wayland);
            let mut router = ContextRouter::new(client);

            let win_a = router.on_toplevel_created();
            let win_b = router.on_toplevel_created();

            // Window A toggles Global mode to Hangul.
            router.on_toplevel_state(win_a, true);
            router.on_toplevel_done(win_a);
            assert!(router.focus_in());
            assert!(
                router
                    .key_event(0, keysym::HANGUL, Modifiers::empty(), true)
                    .handled
            );

            // Switching to Window B MUST sync Window B to Hangul cleanly.
            let _ = router.focus_out();
            router.on_toplevel_state(win_a, false);
            router.on_toplevel_done(win_a);
            router.on_toplevel_state(win_b, true);
            router.on_toplevel_done(win_b);
            assert!(router.focus_in());

            let resp = router.key_event(0, b'r' as u32, Modifiers::empty(), true);
            assert!(resp.handled);
            assert_eq!(resp.preedit.as_deref(), Some("ㄱ"));

            // Live hot-reload Global -> PerContext without restarting frontend-wayland:
            // toggling Window B to Latin must leave Window A in Hangul!
            fs::write(&cfg_path, "mode_scope = \"per_context\"\n").expect("write reloaded config");
            let reloaded = client_sdk::reload_config(&socket_dir).expect("reload config");
            assert_eq!(reloaded.mode_scope, "per_context");

            assert!(
                router
                    .key_event(0, keysym::HANGUL, Modifiers::empty(), true)
                    .handled
            );
            assert!(
                !router
                    .key_event(0, b'r' as u32, Modifiers::empty(), true)
                    .handled
            );

            let _ = router.focus_out();
            router.on_toplevel_state(win_b, false);
            router.on_toplevel_done(win_b);
            router.on_toplevel_state(win_a, true);
            router.on_toplevel_done(win_a);
            assert!(router.focus_in());
            let back_a = router.key_event(0, b'r' as u32, Modifiers::empty(), true);
            assert!(back_a.handled);
            assert_eq!(back_a.preedit.as_deref(), Some("ㄱ"));
        });

        rt.block_on(async {
            while !test_handle.is_finished() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            running.shutdown().await;
        });
        test_handle.join().expect("test thread");
    }

    #[test]
    fn real_daemon_kde_v1_consecutive_activate_isolates_per_context_and_cleans_up_on_unmapped() {
        let dir = TempSocketDir::new("kde-v1");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio rt");

        let running = rt
            .block_on(async {
                daemon::start_server(
                    &dir.0,
                    Config {
                        mode_scope: ModeScope::PerContext,
                        initial_mode: InputMode::Latin,
                        ..Config::default()
                    },
                )
            })
            .expect("start daemon");

        let socket_dir = dir.0.clone();
        let test_handle = std::thread::spawn(move || {
            let mut sub =
                OutputSubscriber::connect_in_dir(&socket_dir).expect("connect subscriber");
            sub.set_read_timeout(Some(Duration::from_millis(50)))
                .expect("set timeout");

            let client = MultiContextClient::with_socket_dir(&socket_dir, ProtocolKind::Wayland);
            let mut router = ContextRouter::new(client);

            let kwrite = router.on_toplevel_created();
            let firefox = router.on_toplevel_created();

            router.on_toplevel_state_immediate(kwrite, true);
            wait_subscriber_ready(&mut router, &mut sub);

            // Focus KWrite -> toggle Hangul -> compose 'ㄱ'.
            assert!(router.focus_in());
            assert!(
                router
                    .key_event(0, keysym::HANGUL, Modifiers::empty(), true)
                    .handled
            );
            let r_kwrite = router.key_event(0, b'r' as u32, Modifiers::empty(), true);
            assert_eq!(r_kwrite.preedit.as_deref(), Some("ㄱ"));

            // KWin consecutive Activate (focus_out -> focus_in) before Plasma state_changed:
            let _ = drain_mode_events(&mut sub);
            let flush = router.focus_out();
            assert_eq!(flush.commit.as_deref(), Some("ㄱ"));
            assert!(router.focus_in()); // Provisional kwrite
            router.on_toplevel_state_immediate(kwrite, false);
            router.on_toplevel_state_immediate(firefox, true);
            let _ = router.reconcile_context();

            // Tray mode reconciles to Latin for Firefox before typing.
            assert_eq!(
                drain_mode_events(&mut sub).last().copied(),
                Some(InputMode::Latin)
            );
            assert!(
                !router
                    .key_event(0, b'r' as u32, Modifiers::empty(), true)
                    .handled
            );

            // Close both windows (`unmapped`) -> 0 leaked daemon contexts.
            let _ = router.focus_out();
            router.on_toplevel_closed(firefox);
            router.on_toplevel_closed(kwrite);
            assert_eq!(
                query_status(&socket_dir).expect("status").active_contexts,
                0
            );
        });

        rt.block_on(async {
            while !test_handle.is_finished() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            running.shutdown().await;
        });
        test_handle.join().expect("test thread");
    }
}
