//! `my-ime-wayland`: Thin-client Wayland frontend supporting both
//! `zwp_input_method_v2` (wlroots/Hyprland/Sway) and `zwp_input_method_v1` (KDE KWin).

mod log;
mod repeat;
mod v1;
mod v2;
mod xkb;

use std::env;
use std::io::ErrorKind;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use client_sdk::InputClient;
use protocol::ProtocolKind;
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use wayland_client::backend::WaylandError;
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

use crate::log::{log_error, log_info, log_warn};
use crate::repeat::{should_repeat_response, RepeatController, RepeatTick};
use crate::v1::V1State;
use crate::v2::V2State;
use crate::xkb::XkbHandler;

const ENV_PROTOCOL: &str = "MY_IME_WAYLAND_PROTOCOL";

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
}

enum ActiveBackend {
    None,
    V1(V1State),
    V2(V2State),
}

pub(crate) struct AppState {
    globals: DiscoveredGlobals,
    backend: ActiveBackend,
    xkb: XkbHandler,
    repeat: RepeatController,
    client: InputClient,
    should_exit: bool,
}

impl AppState {
    fn new() -> Self {
        Self {
            globals: DiscoveredGlobals::default(),
            backend: ActiveBackend::None,
            xkb: XkbHandler::new(),
            repeat: RepeatController::new(),
            client: InputClient::new(ProtocolKind::Wayland),
            should_exit: false,
        }
    }

    fn init_backend(
        &mut self,
        pref: ProtocolPreference,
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
                        "MY_IME_WAYLAND_PROTOCOL=v2 requested, but compositor lacks wl_seat / zwp_input_method_manager_v2 / zwp_virtual_keyboard_manager_v1"
                            .to_string(),
                    );
                }
                true
            }
            ProtocolPreference::ForceV1 => {
                if !has_v1 {
                    return Err(
                        "MY_IME_WAYLAND_PROTOCOL=v1 requested, but compositor lacks zwp_input_method_v1"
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
            Ok("zwp_input_method_v2")
        } else {
            let Some(im_v1) = self.globals.im_v1.take() else {
                return Err("missing zwp_input_method_v1 global".to_string());
            };
            self.backend = ActiveBackend::V1(V1State::new(im_v1));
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

    /// Cancels any active key repeat and emits a balancing `KeyState::Released`
    /// if a previous repeat tick had already emitted a synthetic bypassed `Pressed`.
    fn cancel_repeat(&mut self) {
        if let Some(rel) = self.repeat.cancel(Instant::now()) {
            self.forward_bypass_key(rel.time, rel.keycode, KeyState::Released as u32);
        }
    }

    fn handle_key_event(&mut self, time: u32, wayland_keycode: u32, key_state: WEnum<KeyState>) {
        let raw_state = u32::from(key_state);
        // KeyState::Pressed = 1, KeyState::Repeated = 2 (in newer wl_keyboard versions).
        let is_compositor_repeat = raw_state == 2;
        let pressed = matches!(key_state, WEnum::Value(KeyState::Pressed)) || is_compositor_repeat;
        // Never forward raw KeyState::Repeated(2) to v1 context.key or v2 virtual_keyboard_v1
        // (which only accept Released=0 / Pressed=1).
        let forward_state = if is_compositor_repeat {
            KeyState::Pressed as u32
        } else {
            raw_state
        };

        if !pressed {
            self.repeat.on_release(wayland_keycode);
        }

        if !self.is_active() || self.is_sensitive() {
            if pressed {
                self.cancel_repeat();
            }
            self.forward_bypass_key(time, wayland_keycode, forward_state);
            return;
        }

        let Some(translated) = self.xkb.translate_key(wayland_keycode, pressed) else {
            if pressed {
                self.cancel_repeat();
            }
            self.forward_bypass_key(time, wayland_keycode, forward_state);
            return;
        };

        let resp = self.client.key_event(
            translated.keycode,
            translated.keysym,
            translated.modifiers,
            translated.pressed,
        );

        match self.backend {
            ActiveBackend::V1(ref mut v1) => {
                v1.apply_response(&resp);
                if !resp.handled {
                    v1.forward_key(time, wayland_keycode, forward_state);
                }
            }
            ActiveBackend::V2(ref mut v2) => {
                v2.apply_response(&resp);
                if !resp.handled {
                    v2.forward_key(time, wayland_keycode, forward_state);
                }
            }
            ActiveBackend::None => {}
        }

        if pressed {
            if !is_compositor_repeat {
                if should_repeat_response(&resp) && self.xkb.key_repeats(wayland_keycode) {
                    if let Some(rel) =
                        self.repeat
                            .on_handled_press(wayland_keycode, time, Instant::now())
                    {
                        self.forward_bypass_key(rel.time, rel.keycode, KeyState::Released as u32);
                    }
                } else {
                    self.cancel_repeat();
                }
            } else if !should_repeat_response(&resp) {
                self.cancel_repeat();
            }
        }
    }

    /// Processes a client-side repeat timer tick for a held key.
    fn handle_repeat_tick(&mut self, tick: RepeatTick) {
        if !self.is_active() || self.is_sensitive() {
            self.cancel_repeat();
            return;
        }

        let Some(translated) = self.xkb.translate_key(tick.keycode, true) else {
            self.cancel_repeat();
            return;
        };

        let resp = self.client.key_event(
            translated.keycode,
            translated.keysym,
            translated.modifiers,
            true,
        );

        match self.backend {
            ActiveBackend::V1(ref mut v1) => v1.apply_response(&resp),
            ActiveBackend::V2(ref mut v2) => v2.apply_response(&resp),
            ActiveBackend::None => {}
        }

        if !resp.handled {
            // Engine stopped consuming repeats (e.g. BackSpace emptied preedit):
            // forward synthetic Release+Press using original Wayland keycode (no +8)
            // so the app deletes one character per tick instead of stalling.
            if tick.was_bypassed {
                self.forward_bypass_key(tick.time, tick.keycode, KeyState::Released as u32);
            }
            self.forward_bypass_key(tick.time, tick.keycode, KeyState::Pressed as u32);
            self.repeat.mark_bypassed();
        }
    }

    fn forward_bypass_key(&self, time: u32, wayland_keycode: u32, raw_state: u32) {
        match self.backend {
            ActiveBackend::V1(ref v1) => v1.forward_key(time, wayland_keycode, raw_state),
            ActiveBackend::V2(ref v2) => v2.forward_key(time, wayland_keycode, raw_state),
            ActiveBackend::None => {}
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
                _ => {}
            }
        }
    }
}

impl Dispatch<WlSeat, ()> for AppState {
    fn event(
        _state: &mut Self,
        _proxy: &WlSeat,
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
                    v1.on_activate(id, qh, &mut state.client);
                }
            }
            zwp_input_method_v1::Event::Deactivate { context } => {
                state.cancel_repeat();
                if let ActiveBackend::V1(ref mut v1) = state.backend {
                    v1.on_deactivate(context, &mut state.client);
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
                state.cancel_repeat();
                if let ActiveBackend::V1(ref mut v1) = state.backend {
                    v1.on_reset(&mut state.client);
                }
            }
            zwp_input_method_context_v1::Event::ContentType { hint, purpose } => {
                let became_sensitive = if let ActiveBackend::V1(ref mut v1) = state.backend {
                    v1.on_content_type(hint, purpose, &mut state.client)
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
                if let Some(rel) = state.repeat.set_info(rate, delay, Instant::now()) {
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
            zwp_input_method_v2::Event::Done => {
                let should_cancel = if let ActiveBackend::V2(ref mut v2) = state.backend {
                    v2.on_done(&mut state.client)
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
                if let Some(rel) = state.repeat.set_info(rate, delay, Instant::now()) {
                    state.forward_bypass_key(rel.time, rel.keycode, KeyState::Released as u32);
                }
            }
            _ => {}
        }
    }
}

fn duration_to_timespec(d: Duration) -> Timespec {
    Timespec {
        tv_sec: d.as_secs() as i64,
        tv_nsec: i64::from(d.subsec_nanos()),
    }
}

/// Runs the synchronous Wayland dispatch + client-side key-repeat poll loop.
///
/// Uses an infinite `poll` timeout when no repeatable key is held (0% idle CPU)
/// and wakes up at the exact repeat deadline while a handled key is held.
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

        if let Some(tick) = state.repeat.poll_due(Instant::now()) {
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

        let timeout = state
            .repeat
            .time_until_next(Instant::now())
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
    log_info!("my-ime-wayland starting");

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
    let _registry = display.get_registry(&qh, ());

    if let Err(err) = event_queue.roundtrip(&mut state) {
        log_error!("initial Wayland registry roundtrip failed: {err}");
        return ExitCode::FAILURE;
    }

    let pref = ProtocolPreference::from_env();
    match state.init_backend(pref, &qh) {
        Ok(protocol_name) => {
            log_info!("selected Wayland backend: {protocol_name} (pref={pref:?})");
        }
        Err(err) => {
            log_error!("{err}");
            return ExitCode::FAILURE;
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

    log_info!("my-ime-wayland exiting cleanly");
    ExitCode::SUCCESS
}
