//! Client-side Wayland key-repeat state machine.
//!
//! Per the Wayland `wl_keyboard` specification, compositors send only a single
//! `Pressed` event, `RepeatInfo(rate, delay)`, and a final `Released` event.
//! Clients holding a keyboard grab must synthesize repeat ticks for keys they
//! consume (such as Hangul composition and BackSpace).

use std::time::{Duration, Instant};

use protocol::KeyResponse;

const DEFAULT_REPEAT_RATE: u32 = 25;
const DEFAULT_REPEAT_DELAY_MS: u32 = 400;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepeatInfo {
    /// Repeat rate in keys per second (`0` disables key repeat).
    pub rate: u32,
    /// Initial delay before repeating starts, in milliseconds.
    pub delay_ms: u32,
}

impl Default for RepeatInfo {
    fn default() -> Self {
        Self {
            rate: DEFAULT_REPEAT_RATE,
            delay_ms: DEFAULT_REPEAT_DELAY_MS,
        }
    }
}

impl RepeatInfo {
    pub fn interval(self) -> Option<Duration> {
        if self.rate == 0 {
            None
        } else {
            Some(Duration::from_secs_f64(1.0 / f64::from(self.rate)))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepeatTick {
    /// Original Wayland keycode (WITHOUT `+ 8`).
    pub keycode: u32,
    /// Synthetic Wayland timestamp (`press_time + elapsed_ms`).
    pub time: u32,
    /// True if a previous repeat tick already transitioned to bypassed forwarding
    /// (e.g. BackSpace after emptying preedit), so a synthetic `Released` must
    /// precede the next `Pressed`.
    pub was_bypassed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BypassedRelease {
    /// Original Wayland keycode (WITHOUT `+ 8`).
    pub keycode: u32,
    /// Synthetic Wayland timestamp (`press_time + elapsed_ms`).
    pub time: u32,
}

#[derive(Debug, Clone, Copy)]
struct ActiveRepeat {
    keycode: u32,
    wayland_time: u32,
    pressed_at: Instant,
    next_deadline: Instant,
    bypassed: bool,
}

/// Deterministic controller for a single held key's repeat schedule.
#[derive(Debug, Default)]
pub struct RepeatController {
    info: RepeatInfo,
    active: Option<ActiveRepeat>,
}

impl RepeatController {
    pub fn new() -> Self {
        Self::default()
    }

    /// Updates compositor-provided repeat info (`rate <= 0` disables repeat).
    ///
    /// If disabling repeat cancels a key that already transitioned to bypassed
    /// forwarding, returns a synthetic `BypassedRelease` so callers can emit a
    /// balancing `KeyState::Released`.
    pub fn set_info(&mut self, rate: i32, delay: i32, now: Instant) -> Option<BypassedRelease> {
        if rate <= 0 {
            self.info = RepeatInfo {
                rate: 0,
                delay_ms: delay.max(0) as u32,
            };
            self.cancel(now)
        } else {
            self.info = RepeatInfo {
                rate: rate as u32,
                delay_ms: delay.max(0) as u32,
            };
            None
        }
    }

    /// Starts (or restarts) repeat tracking for a newly handled key press.
    ///
    /// If a different previously bypassed repeating key was still active,
    /// returns its balancing `BypassedRelease`.
    pub fn on_handled_press(
        &mut self,
        keycode: u32,
        wayland_time: u32,
        now: Instant,
    ) -> Option<BypassedRelease> {
        let prev_release = if self.active.is_some_and(|a| a.keycode != keycode) {
            self.cancel(now)
        } else {
            None
        };
        if self.info.rate == 0 {
            self.active = None;
            return prev_release;
        }
        let delay = Duration::from_millis(u64::from(self.info.delay_ms));
        self.active = Some(ActiveRepeat {
            keycode,
            wayland_time,
            pressed_at: now,
            next_deadline: now + delay,
            bypassed: false,
        });
        prev_release
    }

    /// Cancels repeat if `keycode` is the currently repeating key.
    pub fn on_release(&mut self, keycode: u32) {
        if self.active.is_some_and(|a| a.keycode == keycode) {
            self.active = None;
        }
    }

    /// Unconditionally cancels any active repeat (on deactivate, reset, or non-repeatable press).
    ///
    /// Returns a `BypassedRelease` if the cancelled key had already emitted a
    /// synthetic bypassed `Pressed` event that needs a balancing `Released` event.
    pub fn cancel(&mut self, now: Instant) -> Option<BypassedRelease> {
        let active = self.active.take()?;
        if !active.bypassed {
            return None;
        }
        let elapsed_ms = now
            .saturating_duration_since(active.pressed_at)
            .as_millis() as u32;
        Some(BypassedRelease {
            keycode: active.keycode,
            time: active.wayland_time.wrapping_add(elapsed_ms),
        })
    }

    /// Marks the currently repeating key as having transitioned to bypassed forwarding.
    pub fn mark_bypassed(&mut self) {
        if let Some(ref mut active) = self.active {
            active.bypassed = true;
        }
    }

    /// Returns duration until the next repeat tick, or `None` when idle (infinite poll wait).
    pub fn time_until_next(&self, now: Instant) -> Option<Duration> {
        let active = self.active?;
        Some(active.next_deadline.saturating_duration_since(now))
    }

    /// Emits a `RepeatTick` if due at `now` and schedules the next interval.
    ///
    /// If multiple intervals elapsed while blocked, advances from `now` so the
    /// frontend never emits an unbounded burst of catch-up ticks.
    pub fn poll_due(&mut self, now: Instant) -> Option<RepeatTick> {
        let interval = self.info.interval()?;
        let active = self.active.as_mut()?;
        if now < active.next_deadline {
            return None;
        }

        let elapsed_ms = now
            .saturating_duration_since(active.pressed_at)
            .as_millis() as u32;
        let tick = RepeatTick {
            keycode: active.keycode,
            time: active.wayland_time.wrapping_add(elapsed_ms),
            was_bypassed: active.bypassed,
        };

        let next = active.next_deadline + interval;
        active.next_deadline = if next <= now { now + interval } else { next };
        Some(tick)
    }
}

/// Returns `true` if a daemon `KeyResponse` should start key repeat.
///
/// Normal Hangul typing and BackSpace always return `handled: true` with
/// `preedit: Some(...)` (and BackSpace never commits text while clearing preedit).
/// Hangul/Latin toggle keys return either `handled: true, preedit: None` or
/// `handled: true, commit: Some(_), preedit: Some("")` and must NEVER repeat.
pub fn should_repeat_response(resp: &KeyResponse) -> bool {
    if !resp.handled {
        return false;
    }
    let Some(preedit) = resp.preedit.as_deref() else {
        // Toggle key pressed with empty preedit.
        return false;
    };
    if preedit.is_empty() && resp.commit.is_some() {
        // Toggle key pressed while flushing active preedit.
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_delay_then_interval_cadence() {
        let mut ctrl = RepeatController::new();
        let t0 = Instant::now();
        ctrl.set_info(25, 400, t0); // 40ms interval, 400ms delay

        assert_eq!(ctrl.time_until_next(t0), None);
        assert_eq!(ctrl.poll_due(t0), None);

        assert_eq!(ctrl.on_handled_press(19, 1000, t0), None);
        assert_eq!(ctrl.time_until_next(t0), Some(Duration::from_millis(400)));
        assert_eq!(ctrl.poll_due(t0 + Duration::from_millis(399)), None);

        // First tick fires at t0 + 400ms
        let tick1 = ctrl
            .poll_due(t0 + Duration::from_millis(400))
            .expect("first repeat tick");
        assert_eq!(
            tick1,
            RepeatTick {
                keycode: 19,
                time: 1400,
                was_bypassed: false,
            }
        );

        // Second tick fires at t0 + 440ms (40ms later)
        assert_eq!(ctrl.poll_due(t0 + Duration::from_millis(439)), None);
        let tick2 = ctrl
            .poll_due(t0 + Duration::from_millis(440))
            .expect("second repeat tick");
        assert_eq!(tick2.keycode, 19);
        assert_eq!(tick2.time, 1440);
        assert!(!tick2.was_bypassed);
    }

    #[test]
    fn zero_rate_disables_and_cancels_active_repeat() {
        let mut ctrl = RepeatController::new();
        let t0 = Instant::now();
        ctrl.on_handled_press(19, 10, t0);
        assert!(ctrl.time_until_next(t0).is_some());

        assert_eq!(ctrl.set_info(0, 400, t0), None);
        assert_eq!(ctrl.time_until_next(t0), None);

        ctrl.on_handled_press(19, 20, t0);
        assert_eq!(ctrl.time_until_next(t0), None);
        assert_eq!(ctrl.poll_due(t0 + Duration::from_secs(5)), None);
    }

    #[test]
    fn release_only_stops_matching_keycode_and_cancel_stops_any() {
        let mut ctrl = RepeatController::new();
        let t0 = Instant::now();
        ctrl.on_handled_press(19, 100, t0);

        ctrl.on_release(20);
        assert!(ctrl.time_until_next(t0).is_some());

        ctrl.on_release(19);
        assert_eq!(ctrl.time_until_next(t0), None);

        ctrl.on_handled_press(14, 200, t0);
        assert_eq!(ctrl.cancel(t0), None);
        assert_eq!(ctrl.time_until_next(t0), None);
    }

    #[test]
    fn mark_bypassed_sets_was_bypassed_on_subsequent_ticks() {
        let mut ctrl = RepeatController::new();
        let t0 = Instant::now();
        ctrl.set_info(20, 100, t0); // 50ms interval, 100ms delay
        ctrl.on_handled_press(14, 500, t0);

        let tick1 = ctrl
            .poll_due(t0 + Duration::from_millis(100))
            .expect("tick 1");
        assert!(!tick1.was_bypassed);

        ctrl.mark_bypassed();

        let tick2 = ctrl
            .poll_due(t0 + Duration::from_millis(150))
            .expect("tick 2");
        assert!(tick2.was_bypassed);
    }

    #[test]
    fn cancel_and_key_switch_emit_bypassed_release_to_prevent_stuck_keys() {
        let mut ctrl = RepeatController::new();
        let t0 = Instant::now();
        ctrl.set_info(25, 100, t0);
        ctrl.on_handled_press(14, 500, t0);
        ctrl.mark_bypassed();

        // Deactivate / Reset cancel returns balancing release with synthetic timestamp.
        assert_eq!(
            ctrl.cancel(t0 + Duration::from_millis(250)),
            Some(BypassedRelease {
                keycode: 14,
                time: 750,
            })
        );
        assert_eq!(ctrl.cancel(t0 + Duration::from_millis(300)), None);

        // Switching to a different handled key while bypassed also emits release for old key.
        ctrl.on_handled_press(14, 1000, t0);
        ctrl.mark_bypassed();
        assert_eq!(
            ctrl.on_handled_press(19, 1120, t0 + Duration::from_millis(120)),
            Some(BypassedRelease {
                keycode: 14,
                time: 1120,
            })
        );

        // Disabling repeat (rate=0) while bypassed also emits balancing release.
        ctrl.mark_bypassed();
        assert_eq!(
            ctrl.set_info(0, 400, t0 + Duration::from_millis(220)),
            Some(BypassedRelease {
                keycode: 19,
                time: 1220,
            })
        );
    }

    #[test]
    fn late_tick_clamps_deadline_without_bursting() {
        let mut ctrl = RepeatController::new();
        let t0 = Instant::now();
        ctrl.set_info(25, 400, t0); // 40ms interval
        ctrl.on_handled_press(19, 0, t0);

        // Suppose the loop was delayed by 2 seconds
        let late = t0 + Duration::from_secs(2);
        assert!(ctrl.poll_due(late).is_some());
        // Must NOT fire a second immediate burst tick at the same instant
        assert!(ctrl.poll_due(late).is_none());
        assert_eq!(ctrl.time_until_next(late), Some(Duration::from_millis(40)));
    }

    #[test]
    fn should_repeat_response_allows_typing_and_backspace_but_rejects_toggles() {
        // Normal Hangul composition: ㄱ
        assert!(should_repeat_response(&KeyResponse {
            handled: true,
            commit: None,
            preedit: Some("ㄱ".into()),
        }));
        // Repeated ㄱ committing previous ㄱ and keeping preedit ㄱ
        assert!(should_repeat_response(&KeyResponse {
            handled: true,
            commit: Some("ㄱ".into()),
            preedit: Some("ㄱ".into()),
        }));
        // BackSpace clearing last jamo (no commit, preedit == "")
        assert!(should_repeat_response(&KeyResponse {
            handled: true,
            commit: None,
            preedit: Some(String::new()),
        }));
        // Bypassed key
        assert!(!should_repeat_response(&KeyResponse::bypass()));
        // Toggle key with empty preedit
        assert!(!should_repeat_response(&KeyResponse::handled()));
        // Toggle key flushing active preedit
        assert!(!should_repeat_response(&KeyResponse::flush_and_handle(
            "한".into()
        )));
    }
}
