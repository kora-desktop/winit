//! When the display link keeps running and when it pauses.
//!
//! Nothing here needs UIKit, so its tests run on any host.
#![cfg_attr(not(ios_platform), allow(dead_code))]

use std::mem;
use std::time::{Duration, Instant};

/// Vsyncs with nothing to draw before the link pauses. A link resumed right after it paused
/// fires a vsync late, so a single missed request would cost two refreshes instead of one.
pub(crate) const IDLE_VSYNCS: u32 = 2;

/// How long before a frame scheduled with `ControlFlow::WaitUntil` the link resumes. A ProMotion
/// screen left idle refreshes slowly; a frame started from a timer then waits for a drawable
/// while the screen speeds up again, which a touch avoids because iOS raises the rate first.
pub(crate) const PREROLL_LEAD: Duration = Duration::from_millis(100);

/// The lead from `WINIT_IOS_PREROLL_MS`: unset or unreadable keeps [`PREROLL_LEAD`], `0` turns
/// the run-up off.
pub(crate) fn preroll_lead(value: Option<&str>) -> Duration {
    value.and_then(|value| value.trim().parse().ok()).map_or(PREROLL_LEAD, Duration::from_millis)
}

/// What the link does about a frame due at a known instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Preroll {
    /// No frame is due, the lead is off, or the frame is due too soon to bother.
    Off,
    /// Resume the link at this instant and keep it running until the frame is due.
    At(Instant),
    /// The link already runs ahead of an earlier deadline: keep it running until this one.
    Hold(Instant),
}

/// Plans the run-up to a frame due at `due`, decided when the event loop goes to sleep at `now`.
/// A wait no longer than the lead needs none: the link paused only just now, unless it already
/// runs ahead of a deadline that moved closer.
pub(crate) fn plan_preroll(
    lead: Duration,
    now: Instant,
    due: Option<Instant>,
    rolling: bool,
) -> Preroll {
    let Some(due) = due else {
        return Preroll::Off;
    };
    if lead.is_zero() {
        return Preroll::Off;
    }
    match due.checked_duration_since(now) {
        Some(wait) if wait > lead => Preroll::At(due - lead),
        _ if rolling => Preroll::Hold(due),
        _ => Preroll::Off,
    }
}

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

/// The touch state and the idle vsyncs counted since the link last resumed or a finger
/// landed or lifted.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct VsyncPolicy {
    held: bool,
    idle: u32,
    /// The link runs ahead of a frame due then and does not pause before it.
    preroll_until: Option<Instant>,
}

impl VsyncPolicy {
    /// A vsync passed at `now` with nothing to draw; whether the link pauses now. Ahead of a
    /// due frame it never does; the spare vsyncs count from the deadline.
    pub(crate) fn idle(&mut self, enabled: bool, now: Instant) -> bool {
        if let Some(until) = self.preroll_until {
            if now < until {
                return false;
            }
            self.preroll_until = None;
            self.idle = 0;
        }
        self.idle += 1;
        pause_when_idle(enabled, self.held, self.idle)
    }

    /// Keeps the link running until a frame due at `until`, or stops doing so with `None`.
    pub(crate) fn set_preroll(&mut self, until: Option<Instant>) {
        self.preroll_until = until;
    }

    /// Whether the link runs ahead of a deadline still to come.
    pub(crate) fn prerolling(&self, now: Instant) -> bool {
        self.preroll_until.is_some_and(|until| now < until)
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

/// Whether a vsync with no new touch from a finger that is down gets one resampled from the
/// finger's last two: on unless `WINIT_IOS_TOUCH_RESAMPLE` is `0`.
pub(crate) fn touch_resample(value: Option<&str>) -> bool {
    value.map_or(true, |value| value.trim() != "0")
}

/// One touch from UIKit: its timestamp in seconds and its location in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct TouchSample {
    pub(crate) t: f64,
    pub(crate) x: f64,
    pub(crate) y: f64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Fill {
    /// A touch came since the last vsync, or nothing to do.
    #[default]
    Real,
    /// The last vsync had no touch and got a resampled one.
    Moved,
    /// Two vsyncs in a row had none: the finger stopped, and was put back where it is.
    Settled,
}

/// The recent touches of one finger that is down. A touch source can skip a sample (the
/// XCUITest drag skips about one in six at 120 Hz); the vsync without one then asks for no
/// frame, and the scroll shows a 16.7 ms step. [`TouchTrack::vsync`] moves the finger one
/// period on along its last velocity instead, and back to where it really is when the next
/// vsync has no touch either, because a finger that stopped sends none.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct TouchTrack {
    prev: Option<TouchSample>,
    last: Option<TouchSample>,
    fresh: bool,
    fill: Fill,
}

impl TouchTrack {
    /// A finger landed.
    pub(crate) fn began(sample: TouchSample) -> Self {
        Self { prev: None, last: Some(sample), fresh: true, fill: Fill::Real }
    }

    /// The finger moved.
    pub(crate) fn moved(&mut self, sample: TouchSample) {
        self.prev = self.last;
        self.last = Some(sample);
        self.fresh = true;
        self.fill = Fill::Real;
    }

    /// A vsync passed `period` seconds after the one before. Returns where to move the finger
    /// for the next frame when no touch came since the last vsync.
    pub(crate) fn vsync(&mut self, period: f64) -> Option<(f64, f64)> {
        if mem::take(&mut self.fresh) {
            return None;
        }
        let last = self.last?;
        match self.fill {
            Fill::Settled => None,
            Fill::Moved => {
                self.fill = Fill::Settled;
                Some((last.x, last.y))
            },
            Fill::Real => {
                let prev = self.prev?;
                let dt = last.t - prev.t;
                if !(period > 0.0 && dt > 0.0 && dt <= 2.5 * period) {
                    return None;
                }
                let k = period / dt;
                let (dx, dy) = ((last.x - prev.x) * k, (last.y - prev.y) * k);
                if dx == 0.0 && dy == 0.0 {
                    return None;
                }
                self.fill = Fill::Moved;
                Some((last.x + dx, last.y + dy))
            },
        }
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
        let now = Instant::now();
        let mut policy = VsyncPolicy::default();
        policy.set_held(true);
        for _ in 0..30 {
            assert!(!policy.idle(true, now));
        }
        policy.set_held(false);
        for _ in 1..IDLE_VSYNCS {
            assert!(!policy.idle(true, now));
        }
        assert!(policy.idle(true, now));
    }

    #[test]
    fn spare_vsyncs_count_from_the_last_draw() {
        let now = Instant::now();
        let mut policy = VsyncPolicy::default();
        assert!(!policy.idle(true, now));
        policy.reset_idle();
        assert!(!policy.idle(true, now));
        assert!(policy.idle(true, now));
    }

    #[test]
    fn disabled_pauses_at_once() {
        let now = Instant::now();
        let mut policy = VsyncPolicy::default();
        policy.set_held(true);
        assert!(policy.idle(false, now));
    }

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    #[test]
    fn preroll_lead_reads_milliseconds() {
        assert_eq!(preroll_lead(None), PREROLL_LEAD);
        assert_eq!(preroll_lead(Some("50")), ms(50));
        assert_eq!(preroll_lead(Some("0")), Duration::ZERO);
        assert_eq!(preroll_lead(Some("soon")), PREROLL_LEAD);
    }

    #[test]
    fn preroll_starts_a_lead_before_a_later_frame() {
        let now = Instant::now();
        let due = now + ms(1500);
        assert_eq!(plan_preroll(ms(100), now, Some(due), false), Preroll::At(due - ms(100)));
    }

    #[test]
    fn preroll_off_without_a_deadline_or_a_lead() {
        let now = Instant::now();
        assert_eq!(plan_preroll(ms(100), now, None, false), Preroll::Off);
        assert_eq!(plan_preroll(ms(100), now, None, true), Preroll::Off);
        assert_eq!(plan_preroll(Duration::ZERO, now, Some(now + ms(1500)), false), Preroll::Off);
    }

    #[test]
    fn preroll_skips_a_frame_due_within_the_lead() {
        let now = Instant::now();
        assert_eq!(plan_preroll(ms(100), now, Some(now + ms(100)), false), Preroll::Off);
        assert_eq!(plan_preroll(ms(100), now, Some(now), false), Preroll::Off);
        assert_eq!(plan_preroll(ms(100), now + ms(5), Some(now), false), Preroll::Off);
    }

    #[test]
    fn preroll_holds_for_a_deadline_moved_closer() {
        let now = Instant::now();
        let due = now + ms(40);
        assert_eq!(plan_preroll(ms(100), now, Some(due), true), Preroll::Hold(due));
        // A deadline moved further away restarts the run-up from its own lead.
        let later = now + ms(900);
        assert_eq!(plan_preroll(ms(100), now, Some(later), true), Preroll::At(later - ms(100)));
    }

    #[test]
    fn preroll_keeps_the_link_running_until_the_frame() {
        let start = Instant::now();
        let due = start + ms(100);
        let mut policy = VsyncPolicy::default();
        policy.set_preroll(Some(due));
        assert!(policy.prerolling(start));
        // Twelve 120 Hz vsyncs with nothing to draw, none of them pauses.
        for tick in 0..12 {
            assert!(!policy.idle(true, start + Duration::from_micros(8_333 * tick)));
        }
        // The frame never came: the spare vsyncs count from the deadline.
        assert!(!policy.prerolling(due));
        for tick in 1..IDLE_VSYNCS {
            assert!(!policy.idle(true, due + ms(tick as u64)));
        }
        assert!(policy.idle(true, due + ms(10)));
    }

    #[test]
    fn preroll_holds_even_with_touch_vsync_off() {
        let start = Instant::now();
        let mut policy = VsyncPolicy::default();
        policy.set_preroll(Some(start + ms(100)));
        assert!(!policy.idle(false, start));
        assert!(policy.idle(false, start + ms(100)));
    }

    #[test]
    fn cancelled_preroll_pauses_as_before() {
        let start = Instant::now();
        let mut policy = VsyncPolicy::default();
        policy.set_preroll(Some(start + ms(100)));
        policy.set_preroll(None);
        assert!(!policy.prerolling(start));
        assert!(!policy.idle(true, start));
        assert!(policy.idle(true, start));
    }

    const P: f64 = 1.0 / 120.0;

    fn at(n: f64, y: f64) -> TouchSample {
        TouchSample { t: n * P, x: 200.0, y }
    }

    #[test]
    fn resample_reads_the_switch() {
        assert!(touch_resample(None));
        assert!(touch_resample(Some("1")));
        assert!(!touch_resample(Some("0")));
    }

    #[test]
    fn a_vsync_with_a_touch_needs_no_resample() {
        let mut track = TouchTrack::began(at(0.0, 740.0));
        assert_eq!(track.vsync(P), None);
        track.moved(at(1.0, 730.0));
        assert_eq!(track.vsync(P), None);
    }

    #[test]
    fn a_skipped_touch_is_filled_along_the_velocity() {
        let mut track = TouchTrack::began(at(0.0, 740.0));
        track.vsync(P);
        track.moved(at(1.0, 730.0));
        track.vsync(P);
        // The source skipped the sample of the next vsync: one period on, 10 px further.
        assert_eq!(track.vsync(P), Some((200.0, 720.0)));
        // The next real touch takes over again.
        track.moved(at(3.0, 710.0));
        assert_eq!(track.vsync(P), None);
    }

    #[test]
    fn a_skipped_touch_at_60_hz_moves_one_period_of_it() {
        let mut track = TouchTrack::began(at(0.0, 740.0));
        track.vsync(P);
        track.moved(at(2.0, 720.0));
        track.vsync(P);
        assert_eq!(track.vsync(P), Some((200.0, 710.0)));
    }

    #[test]
    fn a_finger_that_stopped_is_put_back_once() {
        let mut track = TouchTrack::began(at(0.0, 740.0));
        track.vsync(P);
        track.moved(at(1.0, 730.0));
        track.vsync(P);
        assert_eq!(track.vsync(P), Some((200.0, 720.0)));
        assert_eq!(track.vsync(P), Some((200.0, 730.0)));
        assert_eq!(track.vsync(P), None);
        assert_eq!(track.vsync(P), None);
    }

    #[test]
    fn no_resample_without_a_velocity() {
        // Only the touch-down: nothing to go on.
        let mut track = TouchTrack::began(at(0.0, 740.0));
        track.vsync(P);
        assert_eq!(track.vsync(P), None);
        // Two touches at the same place, or too far apart in time.
        track.moved(at(1.0, 740.0));
        track.vsync(P);
        assert_eq!(track.vsync(P), None);
        track.moved(at(9.0, 700.0));
        track.vsync(P);
        assert_eq!(track.vsync(P), None);
        // No period yet (the link just resumed).
        track.moved(at(10.0, 690.0));
        track.vsync(P);
        assert_eq!(track.vsync(0.0), None);
    }
}
