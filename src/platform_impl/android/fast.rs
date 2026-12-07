//! Decides when the window asks for the display's fastest refresh rate, and sees whether the
//! display follows. Times are in nanoseconds.
#![cfg_attr(not(android_platform), allow(dead_code))]

const MS: i64 = 1_000_000;

/// How long the fast rate stays after the last finger lifts. A change of rate can cost a frame,
/// so it must not come and go between two drags.
const HOLD: i64 = 5000 * MS;
/// How long the display may take to change its rate.
const SETTLE: i64 = 200 * MS;
/// How long a display that does not follow the surface is left alone after the window drops the
/// rate. Asked for it again while it slows down, it can freeze.
const LEAVE: i64 = 1000 * MS;
/// Vsyncs further apart than this have a pause between them.
const PAUSE: i64 = 50 * MS;
/// How many vsyncs in a row show the display's rate. More than it takes to wake up at its slow
/// rate.
const VSYNCS: u32 = 15;

/// Whether a finger is down, or was a moment ago.
#[derive(Debug, Default)]
pub(crate) struct Touched {
    down: bool,
    until: i64,
}

impl Touched {
    pub(crate) const fn new() -> Self {
        Self { down: false, until: 0 }
    }

    /// The first finger came down, or the last one lifted. Returns whether that changed anything.
    pub(crate) fn touch(&mut self, down: bool, now: i64) -> bool {
        if self.down && !down {
            self.until = now + HOLD;
        }
        std::mem::replace(&mut self.down, down) != down
    }

    pub(crate) fn fast(&self, now: i64) -> bool {
        self.down || now < self.until
    }
}

/// Whether the display follows the rate a surface asks for.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Follow {
    /// Runs until it shows.
    watch: Option<Watch>,
    deaf: bool,
    left_until: i64,
}

impl Follow {
    /// Whether the surface may ask for a rate.
    pub(crate) fn may_ask(&self, now: i64) -> bool {
        now >= self.left_until
    }

    /// The surface asks for `rate` now, 0 for none, and did before unless it `changed`.
    pub(crate) fn asked(&mut self, rate: f32, changed: bool, now: i64) {
        if rate <= 0.0 {
            self.watch = None;
            if changed && self.deaf {
                self.left_until = now + LEAVE;
            }
        } else if changed && !self.deaf {
            self.watch = Some(Watch::new(rate, now));
        }
    }

    pub(crate) fn vsync(&mut self, at: i64) {
        if let Some(follows) = self.watch.as_mut().and_then(|watch| watch.vsync(at)) {
            self.deaf = !follows;
            self.watch = None;
        }
    }

    /// Whether the display did not follow.
    pub(crate) fn is_deaf(&self) -> bool {
        self.deaf
    }
}

/// Watches the vsyncs after the surface asked for a rate.
#[derive(Debug, Clone, Copy)]
struct Watch {
    asked: i64,
    /// The time between vsyncs at the asked rate.
    period: i64,
    last: i64,
    shortest: i64,
    vsyncs: u32,
}

impl Watch {
    fn new(rate: f32, now: i64) -> Self {
        let period = (1e9 / f64::from(rate)) as i64;
        Self { asked: now, period, last: 0, shortest: i64::MAX, vsyncs: 0 }
    }

    /// Returns whether the display runs at the asked rate, once that shows.
    fn vsync(&mut self, at: i64) -> Option<bool> {
        let step = at - std::mem::replace(&mut self.last, at);
        if at - self.asked < SETTLE || step > PAUSE {
            (self.shortest, self.vsyncs) = (i64::MAX, 0);
            return None;
        }
        self.shortest = self.shortest.min(step);
        self.vsyncs += 1;
        (self.vsyncs == VSYNCS).then_some(self.shortest < self.period * 11 / 10)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_finger_asks_at_once_and_for_a_while_after_it_lifts() {
        let mut touched = Touched::new();
        assert!(!touched.fast(1000 * MS));

        assert!(touched.touch(true, 1000 * MS));
        assert!(!touched.touch(true, 1010 * MS), "a second finger changes nothing");
        assert!(touched.fast(90_000 * MS), "a finger that rests is still down");

        assert!(touched.touch(false, 90_000 * MS));
        assert!(!touched.touch(false, 91_000 * MS));
        assert!(touched.fast(94_900 * MS));
        assert!(!touched.fast(95_000 * MS));
    }

    /// Vsyncs from `from` milliseconds on, `every` microseconds, until the watch knows.
    fn watch(watch: &mut Watch, from: i64, every: i64, count: i64) -> Option<bool> {
        (0..count).find_map(|n| watch.vsync(from * MS + n * every * 1000))
    }

    #[test]
    fn a_display_that_stays_slow_does_not_follow() {
        assert_eq!(watch(&mut Watch::new(90.0, 1000 * MS), 1000, 16_667, 60), Some(false));
        assert_eq!(watch(&mut Watch::new(120.0, 1000 * MS), 1000, 11_111, 60), Some(false));
    }

    #[test]
    fn a_display_that_speeds_up_follows() {
        let mut slow_start = Watch::new(90.0, 1000 * MS);
        assert_eq!(watch(&mut slow_start, 1000, 16_667, 12), None);
        assert_eq!(watch(&mut slow_start, 1200, 11_111, 60), Some(true));

        assert_eq!(watch(&mut Watch::new(60.0, 1000 * MS), 1000, 16_667, 60), Some(true));
    }

    #[test]
    fn a_display_that_wakes_up_slowly_follows() {
        let mut woken = Watch::new(90.0, 1000 * MS);
        assert_eq!(watch(&mut woken, 1300, 16_667, 10), None);
        // Nothing moved for a second.
        assert_eq!(watch(&mut woken, 2500, 16_667, 7), None);
        assert_eq!(watch(&mut woken, 2617, 11_111, 60), Some(true));
    }

    #[test]
    fn a_rate_no_longer_asked_for_is_not_watched() {
        let slow = |follow: &mut Follow| (0..60).for_each(|n| follow.vsync(n * 16_667_000));

        let mut follow = Follow::default();
        follow.asked(90.0, true, 0);
        follow.asked(90.0, false, 10 * MS);
        // The app left, and its surface with it.
        follow.asked(0.0, false, 20 * MS);
        slow(&mut follow);
        assert!(!follow.is_deaf());

        follow.asked(90.0, true, 0);
        slow(&mut follow);
        assert!(follow.is_deaf());
    }

    #[test]
    fn a_display_that_does_not_follow_is_left_alone_after_the_rate_drops() {
        let mut follow = Follow::default();
        follow.asked(90.0, true, 0);
        follow.asked(0.0, true, 100 * MS);
        assert!(follow.may_ask(100 * MS), "it may still follow");

        follow.deaf = true;
        follow.asked(90.0, true, 200 * MS);
        follow.asked(0.0, true, 5000 * MS);
        follow.asked(0.0, false, 5900 * MS);
        assert!(!follow.may_ask(5900 * MS));
        assert!(follow.may_ask(6000 * MS));
    }
}
