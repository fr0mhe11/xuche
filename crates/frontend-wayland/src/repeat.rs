//! Client-side Wayland key-repeat state machine (aligned with `reference/kime`).
//!
//! Compositors targeting `wl_keyboard` < v10 send `RepeatInfo(rate > 0, delay)`
//! and only `Pressed`/`Released`, so the IME drives local repeat for keys it
//! consumes (`handled == true`) and continues emitting `Released -> Pressed` if
//! a held key transitions from `handled == true` to `handled == false` (e.g.
//! BackSpace emptying Hangul preedit). Compositors driving server-side repeat
//! (`wl_keyboard` v10+) send `RepeatInfo(rate = 0)` and `KeyState::Repeated(2)`,
//! disabling this local timer.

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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingRelease {
    /// Original Wayland keycode (WITHOUT `+ 8`).
    pub keycode: u32,
    /// Synthetic Wayland timestamp from the last bypassed repeat tick.
    pub time: u32,
}

#[derive(Debug, Clone, Copy)]
struct ActiveRepeat {
    keycode: u32,
    wayland_time: u32,
    pressed_at: Instant,
    next_deadline: Instant,
    /// `true` once a repeat tick transitioned from `handled == true` to
    /// `handled == false` and emitted a synthetic `KeyState::Pressed`, so
    /// subsequent ticks emit `Released -> Pressed` and non-release cancellation
    /// emits a balancing `Released`.
    bypassed: bool,
    last_tick_time: u32,
}

/// Deterministic controller for a single held IME-consumed (`handled == true`) key.
///
/// Initially bypassed keys (`handled == false`) never start this timer: on
/// `wl_keyboard` < v10 the app repeats natively from the initial `Pressed(1)`,
/// and on `wl_keyboard` v10+ the compositor sends `KeyState::Repeated(2)` which
/// is forwarded verbatim.
#[derive(Debug, Default)]
pub struct RepeatController {
    info: RepeatInfo,
    active: Option<ActiveRepeat>,
}

impl RepeatController {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn info(&self) -> RepeatInfo {
        self.info
    }

    /// Updates grab-provided repeat info (`rate <= 0` disables local repeat,
    /// matching `reference/kime` and KWin `wl_keyboard` v10 semantics).
    ///
    /// Returns a `PendingRelease` if disabling cancels an active repeat that
    /// had an outstanding synthetic `Pressed`.
    pub fn set_info(&mut self, rate: i32, delay: i32) -> Option<PendingRelease> {
        if rate <= 0 {
            self.info = RepeatInfo {
                rate: 0,
                delay_ms: delay.max(0) as u32,
            };
            self.cancel()
        } else {
            self.info = RepeatInfo {
                rate: rate as u32,
                delay_ms: delay.max(0) as u32,
            };
            None
        }
    }

    /// Starts local repeat tracking for a physical `Pressed(1)` consumed by the
    /// IME (`handled == true`), unless `rate == 0` or `keycode` is already repeating.
    pub fn on_handled_press(
        &mut self,
        keycode: u32,
        wayland_time: u32,
        now: Instant,
    ) -> Option<PendingRelease> {
        if self.info.rate == 0 {
            return self.cancel();
        }
        if self.active.is_some_and(|a| a.keycode == keycode) {
            return None;
        }
        let prev_release = self.cancel();
        let delay = Duration::from_millis(u64::from(self.info.delay_ms));
        self.active = Some(ActiveRepeat {
            keycode,
            wayland_time,
            pressed_at: now,
            next_deadline: now + delay,
            bypassed: false,
            last_tick_time: wayland_time,
        });
        prev_release
    }

    /// Marks the active repeat as having transitioned into bypassed mode on a
    /// repeat tick (`handled == true -> false`).
    ///
    /// Returns `true` if a synthetic `Pressed` was ALREADY outstanding from an
    /// earlier bypassed tick (meaning the caller must emit `Released` before
    /// the next `Pressed`), or `false` on the first bypassed tick.
    pub fn on_bypassed_tick(&mut self, tick_time: u32) -> bool {
        let Some(active) = self.active.as_mut() else {
            return false;
        };
        let had_synthetic_press = active.bypassed;
        active.bypassed = true;
        active.last_tick_time = tick_time;
        had_synthetic_press
    }

    /// Stops repeat when the physical `KeyState::Released` for `keycode` arrives.
    ///
    /// Does NOT return a synthetic release because the caller forwards the
    /// physical `Released` event itself, balancing any outstanding synthetic `Pressed`.
    pub fn on_release(&mut self, keycode: u32) {
        if self.active.is_some_and(|a| a.keycode == keycode) {
            self.active = None;
        }
    }

    /// Unconditionally cancels any active repeat (on `Deactivate`, sensitive field,
    /// `RepeatInfo(0)`, or another non-repeating key).
    ///
    /// Returns `Some(PendingRelease)` when a synthetic `Pressed` from a bypassed
    /// repeat tick is still outstanding so the caller emits a balancing `Released`.
    pub fn cancel(&mut self) -> Option<PendingRelease> {
        let active = self.active.take()?;
        if active.bypassed {
            Some(PendingRelease {
                keycode: active.keycode,
                time: active.last_tick_time,
            })
        } else {
            None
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

        let elapsed_ms = now.saturating_duration_since(active.pressed_at).as_millis() as u32;
        let tick = RepeatTick {
            keycode: active.keycode,
            time: active.wayland_time.wrapping_add(elapsed_ms),
        };

        let next = active.next_deadline + interval;
        active.next_deadline = if next <= now { now + interval } else { next };
        Some(tick)
    }
}

/// Repeat decision for a pressed key during an active Wayland keyboard grab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepeatAction {
    /// Physical `Pressed(1)` consumed by the IME (`handled == true`) -> start local timer (if `rate > 0`).
    StartHandled,
    /// Do not start local repeat (bypassed key, compositor `Repeated(2)`, toggle key, or non-repeatable key).
    Cancel,
}

/// Returns `true` if a daemon `KeyResponse` should start handled key repeat.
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

/// Determines whether `RepeatController` should start local repeat for a key event.
///
/// Matches `reference/kime`:
/// - Only physical `Pressed(1)` (`raw_state == 1`) that was consumed (`handled == true`)
///   and repeatable starts the local timer.
/// - Compositor-driven `Repeated(2)` (`raw_state == 2`) NEVER starts the local timer.
/// - Initially bypassed keys (`handled == false`) NEVER start the local timer.
pub fn plan_key_repeat(resp: &KeyResponse, raw_state: u32, key_repeats: bool) -> RepeatAction {
    if raw_state == 1 && resp.handled && key_repeats && should_repeat_response(resp) {
        RepeatAction::StartHandled
    } else {
        RepeatAction::Cancel
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_delay_then_interval_cadence() {
        let mut ctrl = RepeatController::new();
        let t0 = Instant::now();
        ctrl.set_info(25, 400); // 40ms interval, 400ms delay

        assert_eq!(ctrl.time_until_next(t0), None);
        assert_eq!(ctrl.poll_due(t0), None);

        ctrl.on_handled_press(19, 1000, t0);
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
            }
        );

        // Second tick fires at t0 + 440ms (40ms later)
        assert_eq!(ctrl.poll_due(t0 + Duration::from_millis(439)), None);
        let tick2 = ctrl
            .poll_due(t0 + Duration::from_millis(440))
            .expect("second repeat tick");
        assert_eq!(tick2.keycode, 19);
        assert_eq!(tick2.time, 1440);
    }

    #[test]
    fn zero_rate_disables_and_cancels_active_repeat() {
        let mut ctrl = RepeatController::new();
        let t0 = Instant::now();
        ctrl.on_handled_press(19, 10, t0);
        assert!(ctrl.time_until_next(t0).is_some());

        ctrl.set_info(0, 400);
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
        ctrl.cancel();
        assert_eq!(ctrl.time_until_next(t0), None);
    }

    #[test]
    fn handled_to_bypassed_transition_emits_press_then_release_press_and_cancel_releases() {
        let mut ctrl = RepeatController::new();
        let t0 = Instant::now();
        ctrl.set_info(25, 600); // 40ms interval, 600ms delay

        assert_eq!(ctrl.on_handled_press(14, 1000, t0), None);

        // First bypassed tick after preedit empties: Pressed(1) only (returns false).
        let t1 = t0 + Duration::from_millis(600);
        let tick1 = ctrl.poll_due(t1).expect("first bypassed tick");
        assert!(!ctrl.on_bypassed_tick(tick1.time));
        // Timer MUST stay active.
        assert_eq!(ctrl.time_until_next(t1), Some(Duration::from_millis(40)));

        // Second bypassed tick: Released(0) -> Pressed(1) (returns true).
        let t2 = t1 + Duration::from_millis(40);
        let tick2 = ctrl.poll_due(t2).expect("second bypassed tick");
        assert!(ctrl.on_bypassed_tick(tick2.time));
        assert_eq!(ctrl.time_until_next(t2), Some(Duration::from_millis(40)));

        // Deactivate (cancel) emits balancing Released(0) with last tick timestamp.
        assert_eq!(
            ctrl.cancel(),
            Some(PendingRelease {
                keycode: 14,
                time: tick2.time,
            })
        );
        assert_eq!(ctrl.time_until_next(t2), None);
        assert_eq!(ctrl.cancel(), None);
    }

    #[test]
    fn late_tick_clamps_deadline_without_bursting() {
        let mut ctrl = RepeatController::new();
        let t0 = Instant::now();
        ctrl.set_info(25, 400); // 40ms interval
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

    #[test]
    fn plan_key_repeat_starts_only_for_physical_pressed_handled_keys() {
        let handled_hangul = KeyResponse {
            handled: true,
            commit: None,
            preedit: Some("ㄱ".into()),
        };

        // Bypassed keys never start local timer.
        assert_eq!(
            plan_key_repeat(&KeyResponse::bypass(), 1, true),
            RepeatAction::Cancel
        );
        assert_eq!(
            plan_key_repeat(&KeyResponse::bypass(), 2, true),
            RepeatAction::Cancel
        );

        // Physical Pressed(1) + handled + repeatable -> StartHandled.
        assert_eq!(
            plan_key_repeat(&handled_hangul, 1, true),
            RepeatAction::StartHandled
        );

        // Compositor Repeated(2) NEVER starts local timer even when handled.
        assert_eq!(
            plan_key_repeat(&handled_hangul, 2, true),
            RepeatAction::Cancel
        );

        // Non-repeating key or toggle key -> Cancel.
        assert_eq!(
            plan_key_repeat(&handled_hangul, 1, false),
            RepeatAction::Cancel
        );
        assert_eq!(
            plan_key_repeat(&KeyResponse::handled(), 1, true),
            RepeatAction::Cancel
        );
    }
}
