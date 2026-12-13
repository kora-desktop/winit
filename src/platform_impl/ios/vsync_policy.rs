//! When the display link keeps running and when it pauses.
//!
//! Nothing here needs UIKit, so its tests run on any host.
#![cfg_attr(not(ios_platform), allow(dead_code))]

use std::time::Duration;

/// Vsyncs with nothing to draw before the link pauses. A link resumed right after it paused
/// fires a vsync late, so a single missed request would cost two refreshes instead of one.
pub(crate) const IDLE_VSYNCS: u32 = 2;

/// Whether a touch in this phase keeps the link running: a finger that just landed or moved.
pub(crate) fn phase_holds(began: bool, moved: bool) -> bool {
    began || moved
}

/// Whether a vsync with nothing to draw pauses the link. With `enabled` off it always does,
/// as before the link was kept running.
pub(crate) fn pause_when_idle(enabled: bool, held: bool, idle: u32) -> bool {
    if !enabled {
        return true;
    }
    !held && idle >= IDLE_VSYNCS
}

/// How long from `now` a frame with this `target` reaches the screen, both in seconds; `None` when
/// that time has passed, or is too far off to be the next refresh.
pub(crate) fn until_shown(target: f64, now: f64) -> Option<Duration> {
    let left = target - now;
    (left > 0.0 && left < 0.2).then(|| Duration::from_secs_f64(left))
}

/// The touch state and the idle vsyncs counted since the link last resumed or a finger
/// landed or lifted.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct VsyncPolicy {
    held: bool,
    idle: u32,
}

impl VsyncPolicy {
    /// A vsync passed with nothing to draw; whether the link pauses now.
    pub(crate) fn idle(&mut self, enabled: bool) -> bool {
        self.idle += 1;
        pause_when_idle(enabled, self.held, self.idle)
    }

    /// A finger landed or lifted. The spare vsyncs count from here, so a finger that rested
    /// for any time still leaves the full grace after it lifts.
    pub(crate) fn set_held(&mut self, held: bool) {
        self.held = held;
        self.idle = 0;
    }

    /// The link paused or resumed.
    pub(crate) fn reset_idle(&mut self) {
        self.idle = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_running_while_touched_and_for_a_grace() {
        assert!(!pause_when_idle(true, true, 10));
        assert!(!pause_when_idle(true, false, 1));
        assert!(pause_when_idle(true, false, 2));
        assert!(pause_when_idle(false, true, 1));
    }

    #[test]
    fn only_a_new_or_moving_finger_holds() {
        assert!(phase_holds(true, false));
        assert!(phase_holds(false, true));
        assert!(!phase_holds(false, false));
    }

    #[test]
    fn spare_vsyncs_follow_a_finger_that_rested() {
        let mut policy = VsyncPolicy::default();
        policy.set_held(true);
        for _ in 0..30 {
            assert!(!policy.idle(true));
        }
        policy.set_held(false);
        for _ in 1..IDLE_VSYNCS {
            assert!(!policy.idle(true));
        }
        assert!(policy.idle(true));
    }

    #[test]
    fn spare_vsyncs_count_from_the_last_draw() {
        let mut policy = VsyncPolicy::default();
        assert!(!policy.idle(true));
        policy.reset_idle();
        assert!(!policy.idle(true));
        assert!(policy.idle(true));
    }

    #[test]
    fn a_frame_is_shown_at_its_target_until_that_passes() {
        assert_eq!(until_shown(100.25, 100.125), Some(Duration::from_millis(125)));
        assert_eq!(until_shown(100.0, 100.0), None);
        assert_eq!(until_shown(100.0, 130.0), None);
        // No vsync yet, or a clock that is not the link's.
        assert_eq!(until_shown(0.0, 100.0), None);
        assert_eq!(until_shown(500.0, 100.0), None);
    }

    #[test]
    fn disabled_pauses_at_once() {
        let mut policy = VsyncPolicy::default();
        policy.set_held(true);
        assert!(policy.idle(false));
    }
}
