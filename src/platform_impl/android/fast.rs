//! Decides when the window asks for the display's fastest refresh rate, and sees whether the
//! display follows. Times are in nanoseconds.
#![cfg_attr(not(android_platform), allow(dead_code))]

const MS: i64 = 1_000_000;

/// How long the fast rate stays after the last finger lifts. A change of rate can cost a frame,
/// so it must not come and go between two drags.
const HOLD: i64 = 5000 * MS;
/// How long the display may take to change its rate.
const SETTLE: i64 = 200 * MS;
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

/// Watches the vsyncs after the app asked for a rate.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Watch {
    asked: i64,
    /// The time between vsyncs at the asked rate.
    period: i64,
    last: i64,
    shortest: i64,
    vsyncs: u32,
}

impl Watch {
    pub(crate) fn new(rate: f32, now: i64) -> Self {
        let period = (1e9 / f64::from(rate)) as i64;
        Self { asked: now, period, last: 0, shortest: i64::MAX, vsyncs: 0 }
    }

    /// Returns whether the display runs at the asked rate, once that shows.
    pub(crate) fn vsync(&mut self, at: i64) -> Option<bool> {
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
}
