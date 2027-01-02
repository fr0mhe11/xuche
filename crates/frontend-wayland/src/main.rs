//! `xuche-wayland`: Thin-client Wayland frontend supporting both
//! `zwp_input_method_v2` (wlroots/Hyprland/Sway) and `zwp_input_method_v1` (KDE KWin).

mod log;
mod repeat;
mod toplevel;
mod v1;
mod v2;
mod xkb;

use std::collections::HashMap;
use std::env;
use std::io::ErrorKind;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use client_sdk::MultiContextClient;
use protocol::{KeyResponse, ProtocolKind};
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use wayland_client::backend::{ObjectId, WaylandError};
use wayland_client::protocol::wl_keyboard::{self, KeyState, KeymapFormat, WlKeyboard};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::{self, WlSeat};
use wayland_client::{
    event_created_child, Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
};
use wayland_protocols::wp::input_method::zv1::client::zwp_input_method_context_v1::{
    self, ZwpInputMethodContextV1,
};
use wayland_protocols::wp::input_method::zv1::client::zwp_input_method_v1::{
    self, ZwpInputMethodV1,
};
use wayland_protocols_misc::zwp_input_method_v2::client::zwp_input_method_keyboard_grab_v2::{
    self, ZwpInputMethodKeyboardGrabV2,
};
use wayland_protocols_misc::zwp_input_method_v2::client::zwp_input_method_manager_v2::ZwpInputMethodManagerV2;
use wayland_protocols_misc::zwp_input_method_v2::client::zwp_input_method_v2::{
    self, ZwpInputMethodV2,
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1;
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1;
use wayland_protocols_plasma::plasma_window_management::client::org_kde_plasma_window::{
    self, OrgKdePlasmaWindow,
};
use wayland_protocols_plasma::plasma_window_management::client::org_kde_plasma_window_management::{
    self, OrgKdePlasmaWindowManagement,
};
use wayland_protocols_wlr::foreign_toplevel::v1::client::zwlr_foreign_toplevel_handle_v1::{
    self, ZwlrForeignToplevelHandleV1,
};
use wayland_protocols_wlr::foreign_toplevel::v1::client::zwlr_foreign_toplevel_manager_v1::{
    self, ZwlrForeignToplevelManagerV1,
};

use crate::log::{log_debug, log_error, log_info, log_warn};
use crate::repeat::{plan_key_repeat, RepeatAction, RepeatController, RepeatTick};
use crate::toplevel::{
    parse_activated_state, parse_plasma_active_state, ContextRouter, ToplevelId,
};
use crate::v1::V1State;
use crate::v2::V2State;
use crate::xkb::XkbHandler;

const ENV_PROTOCOL: &str = "XUCHE_WAYLAND_PROTOCOL";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProtocolPreference {
    Auto,
    ForceV1,
    ForceV2,
}

impl ProtocolPreference {
    fn from_env() -> Self {
        match env::var(ENV_PROTOCOL)
            .ok()
            .as_deref()
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("v1") => Self::ForceV1,
            Some("v2") => Self::ForceV2,
            Some("") | None => Self::Auto,
            Some(other) => {
                log_warn!(
                    "ignoring unknown {ENV_PROTOCOL}='{other}' (expected 'v1' or 'v2'); using auto"
                );
                Self::Auto
            }
        }
    }
}

#[derive(Default)]
struct DiscoveredGlobals {
    seat: Option<WlSeat>,
    im_v1: Option<ZwpInputMethodV1>,
    im_manager_v2: Option<ZwpInputMethodManagerV2>,
    vk_manager_v1: Option<ZwpVirtualKeyboardManagerV1>,
    foreign_toplevel_global: Option<(u32, u32)>,
    plasma_window_mgmt_global: Option<(u32, u32)>,
}

enum ActiveBackend {
    None,
    V1(V1State),
    V2(V2State),
}

pub(crate) struct AppState {
    globals: DiscoveredGlobals,
    backend: ActiveBackend,
    foreign_toplevel_mgr: Option<ZwlrForeignToplevelManagerV1>,
    toplevel_handles: HashMap<ObjectId, (ToplevelId, ZwlrForeignToplevelHandleV1)>,
    plasma_window_mgmt: Option<OrgKdePlasmaWindowManagement>,
    plasma_windows: HashMap<ObjectId, (ToplevelId, OrgKdePlasmaWindow)>,
    xkb: XkbHandler,
    repeat: RepeatController,
    router: ContextRouter<MultiContextClient>,
    should_exit: bool,
}

impl AppState {
    fn new() -> Self {
        Self {
            globals: DiscoveredGlobals::default(),
            backend: ActiveBackend::None,
            foreign_toplevel_mgr: None,
            toplevel_handles: HashMap::new(),
            plasma_window_mgmt: None,
            plasma_windows: HashMap::new(),
            xkb: XkbHandler::new(),
            repeat: RepeatController::new(),
            router: ContextRouter::new(MultiContextClient::new(ProtocolKind::Wayland)),
            should_exit: false,
        }
    }

    fn bind_plasma_window_mgmt(
        &mut self,
        backend_tag: &str,
        registry: &WlRegistry,
        qh: &QueueHandle<Self>,
    ) -> bool {
        let Some((name, version)) = self.globals.plasma_window_mgmt_global else {
            return false;
        };
        let bound_version = version.min(OrgKdePlasmaWindowManagement::interface().version);
        let mgr = registry.bind::<OrgKdePlasmaWindowManagement, _, _>(name, bound_version, qh, ());
        self.plasma_window_mgmt = Some(mgr);
        log_info!(
            "{backend_tag}: bound org_kde_plasma_window_management (v{bound_version}) for per-window contexts"
        );
        true
    }

    fn init_backend(
        &mut self,
        pref: ProtocolPreference,
        registry: &WlRegistry,
        qh: &QueueHandle<Self>,
    ) -> Result<&'static str, String> {
        let has_v2 = self.globals.seat.is_some()
            && self.globals.im_manager_v2.is_some()
            && self.globals.vk_manager_v1.is_some();
        let has_v1 = self.globals.im_v1.is_some();

        let use_v2 = match pref {
            ProtocolPreference::ForceV2 => {
                if !has_v2 {
                    return Err(
                        "XUCHE_WAYLAND_PROTOCOL=v2 requested, but compositor lacks wl_seat / zwp_input_method_manager_v2 / zwp_virtual_keyboard_manager_v1"
                            .to_string(),
                    );
                }
                true
            }
            ProtocolPreference::ForceV1 => {
                if !has_v1 {
                    return Err(
                        "XUCHE_WAYLAND_PROTOCOL=v1 requested, but compositor lacks zwp_input_method_v1"
                            .to_string(),
                    );
                }
                false
            }
            ProtocolPreference::Auto => {
                if has_v2 {
                    true
                } else if has_v1 {
                    false
                } else {
                    return Err(
                        "compositor advertises neither zwp_input_method_v2 (+ virtual_keyboard_v1) nor zwp_input_method_v1"
                            .to_string(),
                    );
                }
            }
        };

        if use_v2 {
            let (Some(seat), Some(im_mgr), Some(vk_mgr)) = (
                self.globals.seat.as_ref(),
                self.globals.im_manager_v2.as_ref(),
                self.globals.vk_manager_v1.as_ref(),
            ) else {
                return Err("missing v2 globals".to_string());
            };
            self.backend = ActiveBackend::V2(V2State::new(seat, im_mgr, vk_mgr, qh));
            if let Some((name, version)) = self.globals.foreign_toplevel_global {
                let bound_version = version.min(3);
                let mgr = registry.bind::<ZwlrForeignToplevelManagerV1, _, _>(
                    name,
                    bound_version,
                    qh,
                    (),
                );
                self.foreign_toplevel_mgr = Some(mgr);
                log_info!(
                    "v2: bound zwlr_foreign_toplevel_manager_v1 (v{bound_version}) for per-window contexts"
                );
            } else if !self.bind_plasma_window_mgmt("v2", registry, qh) {
                log_info!(
                    "v2: zwlr_foreign_toplevel_manager_v1 unavailable; using single fallback context"
                );
            }
            Ok("zwp_input_method_v2")
        } else {
            let Some(im_v1) = self.globals.im_v1.take() else {
                return Err("missing zwp_input_method_v1 global".to_string());
            };
            self.backend = ActiveBackend::V1(V1State::new(im_v1));
            if !self.bind_plasma_window_mgmt("v1", registry, qh) {
                log_info!(
                    "v1: org_kde_plasma_window_management unavailable (launch via KDE Virtual Keyboard with xuche-kde.desktop for per-window contexts); using single fallback context"
                );
            }
            Ok("zwp_input_method_v1")
        }
    }

    fn is_active(&self) -> bool {
        match self.backend {
            ActiveBackend::V1(ref v1) => v1.is_active(),
            ActiveBackend::V2(ref v2) => v2.is_active(),
            ActiveBackend::None => false,
        }
    }

    fn is_sensitive(&self) -> bool {
        match self.backend {
            ActiveBackend::V1(ref v1) => v1.is_sensitive(),
            ActiveBackend::V2(ref v2) => v2.is_sensitive(),
            ActiveBackend::None => false,
        }
    }

    /// Reconciles active daemon context after toplevel/window focus changes while IM is active.
    fn reconcile_context(&mut self) {
        if let Some(flush) = self.router.reconcile_context() {
            match self.backend {
                ActiveBackend::V1(ref mut v1) => {
                    if !v1.is_sensitive() {
                        v1.apply_response(&flush);
                    }
                }
                ActiveBackend::V2(ref mut v2) => {
                    if !v2.is_sensitive() {
                        v2.apply_response(&flush);
                    }
                }
                ActiveBackend::None => {}
            }
        }
    }

    /// Cancels any active local repeat timer and emits a balancing `KeyState::Released`
    /// if a bypassed repeat tick left an outstanding synthetic `Pressed`.
    fn cancel_repeat(&mut self) {
        if let Some(rel) = self.repeat.cancel() {
            self.forward_bypass_key(rel.time, rel.keycode, KeyState::Released as u32);
        }
    }

    fn handle_key_event(&mut self, time: u32, wayland_keycode: u32, key_state: WEnum<KeyState>) {
        let raw_state = u32::from(key_state);
        // KeyState::Pressed = 1, KeyState::Repeated = 2 (wl_keyboard v10+).
        // Forward `raw_state` (0/1/2) verbatim when bypassed (matching `reference/kime`).
        let pressed = is_key_pressed(raw_state);

        if !pressed {
            self.repeat.on_release(wayland_keycode);
        }

        if !self.is_active() {
            if pressed {
                self.cancel_repeat();
            }
            self.forward_bypass_key(time, wayland_keycode, raw_state);
            return;
        }

        // Ensure any toplevel switch queued earlier in this dispatch batch takes effect
        // before sending this key event to `xuche-daemon`.
        self.reconcile_context();

        let Some(translated) = self.xkb.translate_key(wayland_keycode, pressed) else {
            if pressed {
                self.cancel_repeat();
            }
            self.forward_bypass_key(time, wayland_keycode, raw_state);
            return;
        };

        let sensitive = self.is_sensitive();
        // Security invariant: in password/PIN/hidden-text fields, NEVER send key
        // events to `xuche-daemon`; treat as `KeyResponse::bypass()` and forward
        // `raw_state` verbatim without starting local repeat.
        let (resp, daemon_disconnected) = resolve_key_response(sensitive, || {
            let resp = self.router.key_event(
                translated.keycode,
                translated.keysym,
                translated.modifiers,
                translated.pressed,
            );
            // Clear stale preedit ONLY on actual daemon disconnect (Fail-Open),
            // never on normal modifier-only bypasses (e.g. Shift for ㄲ).
            (resp, !self.router.is_connected())
        });

        if !sensitive {
            log_debug!(
                "key: kc={} raw_state={} mods={:?} handled={} commit={} preedit={}",
                wayland_keycode,
                raw_state,
                translated.modifiers,
                resp.handled,
                resp.commit.is_some(),
                resp.preedit.is_some(),
            );
        }

        match self.backend {
            ActiveBackend::V1(ref mut v1) => {
                if !sensitive {
                    if daemon_disconnected {
                        v1.clear_stale_preedit();
                    } else {
                        v1.apply_response(&resp);
                    }
                }
                if !resp.handled {
                    v1.forward_key(time, wayland_keycode, raw_state);
                }
            }
            ActiveBackend::V2(ref mut v2) => {
                if !sensitive {
                    if daemon_disconnected {
                        v2.clear_stale_preedit();
                    } else {
                        v2.apply_response(&resp);
                    }
                }
                if !resp.handled {
                    v2.forward_key(time, wayland_keycode, raw_state);
                }
            }
            ActiveBackend::None => {}
        }

        if pressed {
            match plan_key_repeat(&resp, raw_state, self.xkb.key_repeats(wayland_keycode)) {
                RepeatAction::StartHandled => {
                    if let Some(rel) =
                        self.repeat
                            .on_handled_press(wayland_keycode, time, Instant::now())
                    {
                        self.forward_bypass_key(rel.time, rel.keycode, KeyState::Released as u32);
                    }
                }
                RepeatAction::Cancel => {
                    self.cancel_repeat();
                }
            }
        }
    }

    /// Processes a client-side repeat timer tick for a held IME-consumed key.
    fn handle_repeat_tick(&mut self, tick: RepeatTick) {
        if !self.is_active() || self.is_sensitive() {
            self.cancel_repeat();
            return;
        }

        self.reconcile_context();

        let Some(translated) = self.xkb.translate_key(tick.keycode, true) else {
            self.cancel_repeat();
            return;
        };

        let resp = self.router.key_event(
            translated.keycode,
            translated.keysym,
            translated.modifiers,
            true,
        );
        let daemon_disconnected = !self.router.is_connected();

        match self.backend {
            ActiveBackend::V1(ref mut v1) => {
                if daemon_disconnected {
                    v1.clear_stale_preedit();
                } else {
                    v1.apply_response(&resp);
                }
            }
            ActiveBackend::V2(ref mut v2) => {
                if daemon_disconnected {
                    v2.clear_stale_preedit();
                } else {
                    v2.apply_response(&resp);
                }
            }
            ActiveBackend::None => {}
        }

        if !resp.handled {
            // Engine stopped consuming repeats (e.g. BackSpace finished 닭→달→다→ㄷ→""
            // and hit empty preedit): keep local timer running; emit Pressed(1) on
            // the first bypassed tick and Released(0) -> Pressed(1) on every subsequent
            // tick until physical Release or Deactivate (matching `reference/kime`).
            if self.repeat.on_bypassed_tick(tick.time) {
                self.forward_bypass_key(tick.time, tick.keycode, KeyState::Released as u32);
            }
            self.forward_bypass_key(tick.time, tick.keycode, KeyState::Pressed as u32);
        }
    }

    fn forward_bypass_key(&self, time: u32, wayland_keycode: u32, raw_state: u32) {
        match self.backend {
            ActiveBackend::V1(ref v1) => v1.forward_key(time, wayland_keycode, raw_state),
            ActiveBackend::V2(ref v2) => v2.forward_key(time, wayland_keycode, raw_state),
            ActiveBackend::None => {}
        }
    }

    fn poll_deferred_preedit(&mut self, now: Instant) {
        if let ActiveBackend::V2(ref mut v2) = self.backend {
            v2.poll_deferred_preedit(now);
        }
    }

    fn deferred_preedit_timeout(&self, now: Instant) -> Option<Duration> {
        match self.backend {
            ActiveBackend::V2(ref v2) => v2.deferred_preedit_timeout(now),
            ActiveBackend::V1(_) | ActiveBackend::None => None,
        }
    }
}

impl Dispatch<WlRegistry, ()> for AppState {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                s if s == WlSeat::interface().name && state.globals.seat.is_none() => {
                    let seat = registry.bind::<WlSeat, _, _>(name, version.min(7), qh, ());
                    state.globals.seat = Some(seat);
                }
                s if s == ZwpInputMethodManagerV2::interface().name
                    && state.globals.im_manager_v2.is_none() =>
                {
                    let mgr = registry.bind::<ZwpInputMethodManagerV2, _, _>(
                        name,
                        version.min(1),
                        qh,
                        (),
                    );
                    state.globals.im_manager_v2 = Some(mgr);
                }
                s if s == ZwpVirtualKeyboardManagerV1::interface().name
                    && state.globals.vk_manager_v1.is_none() =>
                {
                    let mgr = registry.bind::<ZwpVirtualKeyboardManagerV1, _, _>(
                        name,
                        version.min(1),
                        qh,
                        (),
                    );
                    state.globals.vk_manager_v1 = Some(mgr);
                }
                s if s == ZwpInputMethodV1::interface().name && state.globals.im_v1.is_none() => {
                    let im = registry.bind::<ZwpInputMethodV1, _, _>(name, version.min(1), qh, ());
                    state.globals.im_v1 = Some(im);
                }
                s if s == ZwlrForeignToplevelManagerV1::interface().name
                    && state.globals.foreign_toplevel_global.is_none() =>
                {
                    state.globals.foreign_toplevel_global = Some((name, version));
                }
                s if s == OrgKdePlasmaWindowManagement::interface().name
                    && state.globals.plasma_window_mgmt_global.is_none() =>
                {
                    state.globals.plasma_window_mgmt_global = Some((name, version));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<WlSeat, ()> for AppState {
    fn event(
        _state: &mut Self,
        _seat: &WlSeat,
        _event: wl_seat::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpInputMethodManagerV2, ()> for AppState {
    fn event(
        _state: &mut Self,
        _proxy: &ZwpInputMethodManagerV2,
        _event: <ZwpInputMethodManagerV2 as Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpVirtualKeyboardManagerV1, ()> for AppState {
    fn event(
        _state: &mut Self,
        _proxy: &ZwpVirtualKeyboardManagerV1,
        _event: <ZwpVirtualKeyboardManagerV1 as Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpVirtualKeyboardV1, ()> for AppState {
    fn event(
        _state: &mut Self,
        _proxy: &ZwpVirtualKeyboardV1,
        _event: <ZwpVirtualKeyboardV1 as Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

// --- zwlr_foreign_toplevel_manager_v1 (per-window context routing for v2) ---

impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for AppState {
    event_created_child!(AppState, ZwlrForeignToplevelManagerV1, [
        zwlr_foreign_toplevel_manager_v1::EVT_TOPLEVEL_OPCODE => (ZwlrForeignToplevelHandleV1, ())
    ]);

    fn event(
        state: &mut Self,
        _proxy: &ZwlrForeignToplevelManagerV1,
        event: zwlr_foreign_toplevel_manager_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_foreign_toplevel_manager_v1::Event::Toplevel { toplevel } => {
                let tid = state.router.on_toplevel_created();
                state
                    .toplevel_handles
                    .insert(toplevel.id(), (tid, toplevel));
            }
            zwlr_foreign_toplevel_manager_v1::Event::Finished => {
                log_info!(
                    "v2: zwlr_foreign_toplevel_manager_v1 finished; falling back to single context"
                );
                for (_, (_, handle)) in state.toplevel_handles.drain() {
                    handle.destroy();
                }
                state.foreign_toplevel_mgr = None;
                state.router.on_manager_finished();
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrForeignToplevelHandleV1, ()> for AppState {
    fn event(
        state: &mut Self,
        proxy: &ZwlrForeignToplevelHandleV1,
        event: zwlr_foreign_toplevel_handle_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_foreign_toplevel_handle_v1::Event::AppId { app_id } => {
                if let Some(&(tid, _)) = state.toplevel_handles.get(&proxy.id()) {
                    state.router.on_toplevel_app_id(tid, app_id);
                }
            }
            zwlr_foreign_toplevel_handle_v1::Event::State { state: raw_states } => {
                if let Some(&(tid, _)) = state.toplevel_handles.get(&proxy.id()) {
                    state
                        .router
                        .on_toplevel_state(tid, parse_activated_state(&raw_states));
                }
            }
            zwlr_foreign_toplevel_handle_v1::Event::Done => {
                if let Some(&(tid, _)) = state.toplevel_handles.get(&proxy.id()) {
                    state.router.on_toplevel_done(tid);
                }
            }
            zwlr_foreign_toplevel_handle_v1::Event::Closed => {
                if let Some((tid, handle)) = state.toplevel_handles.remove(&proxy.id()) {
                    handle.destroy();
                    state.router.on_toplevel_closed(tid);
                } else {
                    proxy.destroy();
                }
            }
            _ => {}
        }
    }
}

// --- org_kde_plasma_window_management (per-window context routing for KDE KWin) ---

impl Dispatch<OrgKdePlasmaWindowManagement, ()> for AppState {
    fn event(
        state: &mut Self,
        proxy: &OrgKdePlasmaWindowManagement,
        event: org_kde_plasma_window_management::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let use_uuid =
            proxy.version() >= org_kde_plasma_window_management::EVT_WINDOW_WITH_UUID_SINCE;
        match event {
            org_kde_plasma_window_management::Event::WindowWithUuid { uuid, .. } if use_uuid => {
                let tid = state.router.on_toplevel_created();
                let window = proxy.get_window_by_uuid(uuid, qh, ());
                state.plasma_windows.insert(window.id(), (tid, window));
            }
            org_kde_plasma_window_management::Event::Window { id } if !use_uuid => {
                let tid = state.router.on_toplevel_created();
                let window = proxy.get_window(id, qh, ());
                state.plasma_windows.insert(window.id(), (tid, window));
            }
            _ => {}
        }
    }
}

impl Dispatch<OrgKdePlasmaWindow, ()> for AppState {
    fn event(
        state: &mut Self,
        proxy: &OrgKdePlasmaWindow,
        event: org_kde_plasma_window::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            org_kde_plasma_window::Event::AppIdChanged { app_id } => {
                if let Some(&(tid, _)) = state.plasma_windows.get(&proxy.id()) {
                    state.router.on_toplevel_app_id(tid, app_id);
                }
            }
            org_kde_plasma_window::Event::StateChanged { flags } => {
                if let Some(&(tid, _)) = state.plasma_windows.get(&proxy.id()) {
                    state
                        .router
                        .on_toplevel_state_immediate(tid, parse_plasma_active_state(flags));
                }
            }
            org_kde_plasma_window::Event::InitialState => {
                if let Some(&(tid, _)) = state.plasma_windows.get(&proxy.id()) {
                    state.router.on_toplevel_done(tid);
                }
            }
            org_kde_plasma_window::Event::Unmapped => {
                if let Some((tid, window)) = state.plasma_windows.remove(&proxy.id()) {
                    if window.version() >= org_kde_plasma_window::REQ_DESTROY_SINCE {
                        window.destroy();
                    }
                    state.router.on_toplevel_closed(tid);
                } else if proxy.version() >= org_kde_plasma_window::REQ_DESTROY_SINCE {
                    proxy.destroy();
                }
            }
            _ => {}
        }
    }
}

// --- zwp_input_method_v1 (KDE KWin) ---

impl Dispatch<ZwpInputMethodV1, ()> for AppState {
    event_created_child!(AppState, ZwpInputMethodV1, [
        zwp_input_method_v1::EVT_ACTIVATE_OPCODE => (ZwpInputMethodContextV1, ())
    ]);

    fn event(
        state: &mut Self,
        _proxy: &ZwpInputMethodV1,
        event: zwp_input_method_v1::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            zwp_input_method_v1::Event::Activate { id } => {
                state.cancel_repeat();
                if let ActiveBackend::V1(ref mut v1) = state.backend {
                    v1.on_activate(id, qh, &mut state.router);
                }
            }
            zwp_input_method_v1::Event::Deactivate { context } => {
                state.cancel_repeat();
                if let ActiveBackend::V1(ref mut v1) = state.backend {
                    v1.on_deactivate(context, &mut state.router);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwpInputMethodContextV1, ()> for AppState {
    fn event(
        state: &mut Self,
        _proxy: &ZwpInputMethodContextV1,
        event: zwp_input_method_context_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            zwp_input_method_context_v1::Event::CommitState { serial } => {
                if let ActiveBackend::V1(ref mut v1) = state.backend {
                    v1.on_commit_state(serial);
                }
            }
            zwp_input_method_context_v1::Event::Reset => {
                // Do NOT cancel key repeat here: KWin sends Reset ~2ms after an app
                // deletes a character on BackSpace/Arrow, which would kill key repeat
                // before the repeat delay elapses (matching `reference/kime`).
                if let ActiveBackend::V1(ref mut v1) = state.backend {
                    v1.on_reset(&mut state.router);
                }
            }
            zwp_input_method_context_v1::Event::ContentType { hint, purpose } => {
                let became_sensitive = if let ActiveBackend::V1(ref mut v1) = state.backend {
                    v1.on_content_type(hint, purpose, &mut state.router)
                } else {
                    false
                };
                if became_sensitive {
                    state.cancel_repeat();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlKeyboard, ()> for AppState {
    fn event(
        state: &mut Self,
        _proxy: &WlKeyboard,
        event: wl_keyboard::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Keymap { format, fd, size } => {
                if matches!(format, WEnum::Value(KeymapFormat::XkbV1)) && size > 0 {
                    if let Err(err) = state.xkb.load_keymap_from_fd(fd, size) {
                        log_warn!("v1: failed to load keymap: {err}");
                    }
                } else {
                    log_warn!("v1: ignoring keymap (format={format:?}, size={size})");
                }
            }
            wl_keyboard::Event::Key {
                time,
                key,
                state: key_state,
                ..
            } => {
                state.handle_key_event(time, key, key_state);
            }
            wl_keyboard::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                state
                    .xkb
                    .update_mask(mods_depressed, mods_latched, mods_locked, group);
                if let ActiveBackend::V1(ref v1) = state.backend {
                    v1.forward_modifiers(mods_depressed, mods_latched, mods_locked, group);
                }
            }
            wl_keyboard::Event::RepeatInfo { rate, delay } => {
                let prev = state.repeat.info();
                let rel = state.repeat.set_info(rate, delay);
                if state.repeat.info() != prev {
                    log_info!("v1: RepeatInfo rate={rate}/s delay={delay}ms");
                }
                if let Some(rel) = rel {
                    state.forward_bypass_key(rel.time, rel.keycode, KeyState::Released as u32);
                }
            }
            _ => {}
        }
    }
}

// --- zwp_input_method_v2 (wlroots/Hyprland/Sway) ---

impl Dispatch<ZwpInputMethodV2, ()> for AppState {
    fn event(
        state: &mut Self,
        _proxy: &ZwpInputMethodV2,
        event: zwp_input_method_v2::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            zwp_input_method_v2::Event::Activate => {
                if let ActiveBackend::V2(ref mut v2) = state.backend {
                    v2.on_activate();
                }
            }
            zwp_input_method_v2::Event::Deactivate => {
                if let ActiveBackend::V2(ref mut v2) = state.backend {
                    v2.on_deactivate();
                }
            }
            zwp_input_method_v2::Event::ContentType { hint, purpose } => {
                if let ActiveBackend::V2(ref mut v2) = state.backend {
                    v2.on_content_type(hint, purpose);
                }
            }
            zwp_input_method_v2::Event::SurroundingText {
                text,
                cursor,
                anchor,
            } => {
                if let ActiveBackend::V2(ref mut v2) = state.backend {
                    v2.on_surrounding_text(text.len(), cursor, anchor);
                }
            }
            zwp_input_method_v2::Event::TextChangeCause { cause } => {
                if let ActiveBackend::V2(ref mut v2) = state.backend {
                    v2.on_text_change_cause(cause);
                }
            }
            zwp_input_method_v2::Event::Done => {
                let should_cancel = if let ActiveBackend::V2(ref mut v2) = state.backend {
                    v2.on_done(&mut state.router)
                } else {
                    false
                };
                if should_cancel {
                    state.cancel_repeat();
                }
            }
            zwp_input_method_v2::Event::Unavailable => {
                log_error!(
                    "v2: input method unavailable (another IME is already bound to this seat)"
                );
                state.should_exit = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwpInputMethodKeyboardGrabV2, ()> for AppState {
    fn event(
        state: &mut Self,
        _proxy: &ZwpInputMethodKeyboardGrabV2,
        event: zwp_input_method_keyboard_grab_v2::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            zwp_input_method_keyboard_grab_v2::Event::Keymap { format, fd, size } => {
                if let ActiveBackend::V2(ref mut v2) = state.backend {
                    v2.on_keymap(format, fd, size, &mut state.xkb);
                }
            }
            zwp_input_method_keyboard_grab_v2::Event::Key {
                time,
                key,
                state: key_state,
                ..
            } => {
                state.handle_key_event(time, key, key_state);
            }
            zwp_input_method_keyboard_grab_v2::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                state
                    .xkb
                    .update_mask(mods_depressed, mods_latched, mods_locked, group);
                if let ActiveBackend::V2(ref v2) = state.backend {
                    v2.forward_modifiers(mods_depressed, mods_latched, mods_locked, group);
                }
            }
            zwp_input_method_keyboard_grab_v2::Event::RepeatInfo { rate, delay } => {
                let prev = state.repeat.info();
                let rel = state.repeat.set_info(rate, delay);
                if state.repeat.info() != prev {
                    log_info!("v2: RepeatInfo rate={rate}/s delay={delay}ms");
                }
                if let Some(rel) = rel {
                    state.forward_bypass_key(rel.time, rel.keycode, KeyState::Released as u32);
                }
            }
            _ => {}
        }
    }
}

/// Returns `true` for physical `Pressed` (1) and compositor `Repeated` (2).
const fn is_key_pressed(raw_state: u32) -> bool {
    raw_state == KeyState::Pressed as u32 || raw_state == 2
}

/// Resolves `(KeyResponse, daemon_disconnected)` for an active key event while
/// guaranteeing `call_daemon` is NEVER invoked in sensitive (password/PIN) mode.
fn resolve_key_response<F>(sensitive: bool, call_daemon: F) -> (KeyResponse, bool)
where
    F: FnOnce() -> (KeyResponse, bool),
{
    if sensitive {
        (KeyResponse::bypass(), false)
    } else {
        call_daemon()
    }
}

fn duration_to_timespec(d: Duration) -> Timespec {
    Timespec {
        tv_sec: d.as_secs() as i64,
        tv_nsec: i64::from(d.subsec_nanos()),
    }
}

fn min_timeout(a: Option<Duration>, b: Option<Duration>) -> Option<Duration> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

/// Runs the synchronous Wayland dispatch + client-side key-repeat / deferred-preedit poll loop.
///
/// Uses an infinite `poll` timeout when neither repeat nor deferred preedit is active (0% idle CPU).
fn run_event_loop(
    conn: &Connection,
    event_queue: &mut EventQueue<AppState>,
    state: &mut AppState,
) -> Result<(), String> {
    while !state.should_exit {
        event_queue
            .dispatch_pending(state)
            .map_err(|err| format!("Wayland dispatch error: {err}"))?;

        if state.should_exit {
            break;
        }

        // Batch-boundary context reconciliation: handles reverse-order races where
        // `v2 Activate` arrived before `foreign_toplevel State(Activated) + Done`,
        // while avoiding spurious Fallback hops when `[toplevel switch, v2 Deactivate]`
        // arrive in the same Wayland read batch.
        state.reconcile_context();

        let now = Instant::now();
        state.poll_deferred_preedit(now);
        if let Some(tick) = state.repeat.poll_due(now) {
            state.handle_repeat_tick(tick);
        }

        if let Err(err) = conn.flush() {
            if !matches!(&err, WaylandError::Io(io_err) if io_err.kind() == ErrorKind::WouldBlock) {
                return Err(format!("Wayland flush error: {err}"));
            }
        }

        let Some(read_guard) = conn.prepare_read() else {
            // Pending events already queued; dispatch them on the next iteration.
            continue;
        };

        let now = Instant::now();
        let timeout = min_timeout(
            state.repeat.time_until_next(now),
            state.deferred_preedit_timeout(now),
        )
        .map(duration_to_timespec);

        let conn_fd = read_guard.connection_fd();
        let mut poll_fds = [PollFd::new(&conn_fd, PollFlags::IN)];
        let poll_res = poll(&mut poll_fds, timeout.as_ref());
        let revents = poll_fds[0].revents();
        match poll_res {
            Ok(0) => {
                // Timeout reached: drop read guard and fire repeat tick at top of loop.
                drop(read_guard);
            }
            Ok(_) => {
                if revents.intersects(PollFlags::ERR | PollFlags::HUP)
                    && !revents.contains(PollFlags::IN)
                {
                    drop(read_guard);
                    return Err("Wayland display connection closed".to_string());
                }
                match read_guard.read() {
                    Ok(_) => {}
                    Err(WaylandError::Io(io_err)) if io_err.kind() == ErrorKind::WouldBlock => {}
                    Err(err) => return Err(format!("Wayland read error: {err}")),
                }
            }
            Err(rustix::io::Errno::INTR) => {
                drop(read_guard);
            }
            Err(err) => {
                drop(read_guard);
                return Err(format!("Wayland poll error: {err}"));
            }
        }
    }

    Ok(())
}

fn main() -> ExitCode {
    log_info!("xuche-wayland starting");

    let conn = match Connection::connect_to_env() {
        Ok(c) => c,
        Err(err) => {
            log_error!("failed to connect to Wayland display: {err}");
            return ExitCode::FAILURE;
        }
    };

    let display = conn.display();
    let mut event_queue = conn.new_event_queue::<AppState>();
    let qh = event_queue.handle();

    let mut state = AppState::new();
    let registry = display.get_registry(&qh, ());

    if let Err(err) = event_queue.roundtrip(&mut state) {
        log_error!("initial Wayland registry roundtrip failed: {err}");
        return ExitCode::FAILURE;
    }

    let pref = ProtocolPreference::from_env();
    match state.init_backend(pref, &registry, &qh) {
        Ok(protocol_name) => {
            log_info!("selected Wayland backend: {protocol_name} (pref={pref:?})");
        }
        Err(err) => {
            log_error!("{err}");
            return ExitCode::FAILURE;
        }
    }

    // Populate already-open windows and their initial active state before
    // entering the main loop so the very first IM Activate maps to the active window.
    if state.foreign_toplevel_mgr.is_some() {
        if let Err(err) = event_queue.roundtrip(&mut state) {
            log_error!("initial foreign_toplevel roundtrip failed: {err}");
            return ExitCode::FAILURE;
        }
    } else if state.plasma_window_mgmt.is_some() {
        // Roundtrip 1 receives `window_with_uuid`/`window` and sends `get_window*`;
        // Roundtrip 2 receives each window's `app_id_changed`, `state_changed`, and `initial_state`.
        for step in 1..=2 {
            if let Err(err) = event_queue.roundtrip(&mut state) {
                log_error!("initial plasma_window_management roundtrip #{step} failed: {err}");
                return ExitCode::FAILURE;
            }
        }
    }

    if let Err(err) = conn.flush() {
        log_error!("failed to flush initial Wayland requests: {err}");
        return ExitCode::FAILURE;
    }

    if let Err(err) = run_event_loop(&conn, &mut event_queue, &mut state) {
        log_error!("{err}");
        return ExitCode::FAILURE;
    }

    log_info!("xuche-wayland exiting cleanly");
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repeat::PendingRelease;

    const MINIMAL_KEYMAP: &str = r#"
xkb_keymap {
    xkb_keycodes "test" {
        minimum = 8;
        maximum = 255;
        <BKSP> = 22;
        <AC01> = 38;
        <LFSH> = 50;
    };
    xkb_types "test" {
        type "ONE_LEVEL" {
            modifiers = none;
            level_name[Level1] = "Any";
        };
    };
    xkb_compatibility "test" {};
    xkb_symbols "test" {
        key <BKSP> { [ BackSpace ] };
        key <AC01> { [ a ] };
        key <LFSH> { [ Shift_L ] };
        modifier_map Shift { <LFSH> };
    };
};
"#;

    #[test]
    fn grab_repeat_info_zero_disables_local_timer_and_nonzero_enables() {
        let mut repeat = RepeatController::new();
        let t0 = Instant::now();

        // KWin v10 focused client sends Grab RepeatInfo(rate=0, delay=600) -> local timer disabled.
        assert_eq!(repeat.set_info(0, 600), None);
        assert_eq!(repeat.on_handled_press(14, 1000, t0), None);
        assert_eq!(repeat.time_until_next(t0), None);
        assert_eq!(repeat.poll_due(t0 + Duration::from_secs(2)), None);

        // Switching to a < v10 client sends Grab RepeatInfo(rate=25, delay=600) -> local timer active.
        assert_eq!(repeat.set_info(25, 600), None);
        assert_eq!(repeat.on_handled_press(14, 2000, t0), None);
        assert_eq!(repeat.time_until_next(t0), Some(Duration::from_millis(600)));

        let tick1 = repeat
            .poll_due(t0 + Duration::from_millis(600))
            .expect("first repeat tick at 600ms");
        assert_eq!(tick1.keycode, 14);

        let tick2 = repeat
            .poll_due(t0 + Duration::from_millis(640))
            .expect("second repeat tick at 640ms (25/s)");
        assert_eq!(tick2.keycode, 14);
    }

    #[test]
    fn raw_state_repeated_two_is_treated_as_pressed_forwarded_verbatim_and_never_starts_local_timer(
    ) {
        let xkb = XkbHandler::from_keymap_str(MINIMAL_KEYMAP).expect("compile test keymap");
        let bksp_kc = 14u32;

        // State classification: Released(0) -> false, Pressed(1) -> true, Repeated(2) -> true.
        assert!(!is_key_pressed(u32::from(WEnum::Value(KeyState::Released))));
        assert!(is_key_pressed(u32::from(WEnum::Value(KeyState::Pressed))));
        let repeated_enum: WEnum<KeyState> = WEnum::Value(KeyState::Repeated);
        let raw_repeated = u32::from(repeated_enum);
        assert_eq!(raw_repeated, 2);
        assert!(is_key_pressed(raw_repeated));

        // Password/sensitive bypass: 0 daemon calls, raw_state=2 preserved verbatim, no local timer.
        let mut daemon_calls = 0usize;
        let (resp, disconnected) = resolve_key_response(true, || {
            daemon_calls += 1;
            (KeyResponse::handled(), false)
        });
        assert_eq!(daemon_calls, 0);
        assert_eq!(resp, KeyResponse::bypass());
        assert!(!disconnected);
        assert_eq!(
            plan_key_repeat(&resp, raw_repeated, xkb.key_repeats(bksp_kc)),
            RepeatAction::Cancel
        );

        // Even when daemon consumes Repeated(2) (e.g. Hangul on v10 client), local timer stays off.
        let handled = KeyResponse {
            handled: true,
            commit: None,
            preedit: Some("달".into()),
        };
        assert_eq!(
            plan_key_repeat(&handled, raw_repeated, xkb.key_repeats(bksp_kc)),
            RepeatAction::Cancel
        );

        // Non-sensitive path still invokes daemon normally.
        let (normal_resp, _) = resolve_key_response(false, || {
            daemon_calls += 1;
            (KeyResponse::handled(), false)
        });
        assert_eq!(daemon_calls, 1);
        assert_eq!(normal_resp, KeyResponse::handled());
    }

    #[test]
    fn hangul_backspace_transitions_from_handled_to_bypassed_release_press_ticks() {
        let mut repeat = RepeatController::new();
        let t0 = Instant::now();
        repeat.set_info(25, 600); // 40ms interval, 600ms delay

        let bksp_kc = 14u32;
        // Initial Pressed(1) decomposes 닭 -> 달 (handled=true, preedit="달").
        assert_eq!(
            plan_key_repeat(
                &KeyResponse {
                    handled: true,
                    commit: None,
                    preedit: Some("달".into()),
                },
                KeyState::Pressed as u32,
                true,
            ),
            RepeatAction::StartHandled
        );
        assert_eq!(repeat.on_handled_press(bksp_kc, 100, t0), None);

        // Ticks 1..=3 decompose 달 -> 다 -> ㄷ -> "" (handled=true).
        for step in 0..3u64 {
            let now = t0 + Duration::from_millis(600 + step * 40);
            let tick = repeat.poll_due(now).expect("handled decompose tick");
            assert_eq!(tick.keycode, bksp_kc);
        }

        // Tick 4: preedit empty -> handled=false -> emit Pressed(1) once, keep timer running!
        let mut forwarded_states = Vec::new();
        let t4 = t0 + Duration::from_millis(600 + 3 * 40);
        let tick4 = repeat.poll_due(t4).expect("first bypassed tick");
        if repeat.on_bypassed_tick(tick4.time) {
            forwarded_states.push(KeyState::Released as u32);
        }
        forwarded_states.push(KeyState::Pressed as u32);
        assert_eq!(forwarded_states, vec![KeyState::Pressed as u32]);
        assert_eq!(repeat.time_until_next(t4), Some(Duration::from_millis(40)));

        // Ticks 5 & 6: emit Released(0) -> Pressed(1) on every tick.
        for step in 4..6u64 {
            let now = t0 + Duration::from_millis(600 + step * 40);
            let tick = repeat.poll_due(now).expect("subsequent bypassed tick");
            if repeat.on_bypassed_tick(tick.time) {
                forwarded_states.push(KeyState::Released as u32);
            }
            forwarded_states.push(KeyState::Pressed as u32);
        }
        assert_eq!(
            forwarded_states,
            vec![
                KeyState::Pressed as u32,
                KeyState::Released as u32,
                KeyState::Pressed as u32,
                KeyState::Released as u32,
                KeyState::Pressed as u32,
            ]
        );

        // Deactivate while repeat_bypassed == true emits balancing Released(0).
        let expected_time = 100 + (600 + 5 * 40);
        assert_eq!(
            repeat.cancel(),
            Some(PendingRelease {
                keycode: bksp_kc,
                time: expected_time,
            })
        );
        assert_eq!(repeat.time_until_next(t0 + Duration::from_secs(2)), None);
    }

    #[test]
    fn min_timeout_picks_earliest_deadline() {
        assert_eq!(min_timeout(None, None), None);
        assert_eq!(
            min_timeout(Some(Duration::from_millis(40)), None),
            Some(Duration::from_millis(40))
        );
        assert_eq!(
            min_timeout(None, Some(Duration::from_millis(16))),
            Some(Duration::from_millis(16))
        );
        assert_eq!(
            min_timeout(
                Some(Duration::from_millis(40)),
                Some(Duration::from_millis(16))
            ),
            Some(Duration::from_millis(16))
        );
    }
}
