//! Decides when the window asks for the display's fastest refresh rate: while a finger is down
//! or something moves, and a moment after. Times are in nanoseconds.
#![cfg_attr(not(android_platform), allow(dead_code))]

const MS: i64 = 1_000_000;

/// Redraws further apart than this are not one movement: a caret blinks, a text grows.
const GAP: i64 = 40 * MS;
/// Redraws further apart than this have a rest between them, which a late frame is not.
const REST: i64 = 200 * MS;
/// How long redraws follow each other before they count as movement.
const RUN: i64 = 100 * MS;
/// How long the fast rate stays after the last movement, so it does not come and go between
/// two drags.
const HOLD: i64 = 500 * MS;
/// How long a movement keeps the fast rate without a finger: a spinner may turn for minutes.
const LIMIT: i64 = 5000 * MS;

#[derive(Debug, Default)]
pub(crate) struct Motion {
    finger_down: bool,
    /// The first and the last redraw of the current run.
    run: Option<(i64, i64)>,
    /// When redraws began after a rest, or the last finger lifted.
    since: i64,
    /// When the fast rate ends, unless something moves again.
    until: i64,
}

impl Motion {
    pub(crate) const fn new() -> Self {
        Self { finger_down: false, run: None, since: 0, until: 0 }
    }

    /// A finger came down, or the last one lifted. Returns whether that changed anything.
    pub(crate) fn touch(&mut self, down: bool, now: i64) -> bool {
        if self.finger_down && !down {
            self.until = now + HOLD;
            self.since = now;
        }
        std::mem::replace(&mut self.finger_down, down) != down
    }

    /// The window redraws.
    pub(crate) fn redraw(&mut self, now: i64) {
        if !self.run.is_some_and(|(_, last)| now - last <= REST) {
            self.since = self.since.max(now);
        }
        let first = match self.run {
            Some((first, last)) if now - last <= GAP => first,
            _ => now,
        };
        self.run = Some((first, now));
        if now - first >= RUN && now - self.since < LIMIT {
            self.until = now + HOLD;
        }
    }

    pub(crate) fn fast(&self, now: i64) -> bool {
        self.finger_down || now < self.until
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redraws(motion: &mut Motion, from: i64, to: i64, every: i64) {
        let mut now = from;
        while now <= to {
            motion.redraw(now * MS);
            now += every;
        }
    }

    #[test]
    fn a_finger_asks_at_once_and_a_moment_after_it_lifts() {
        let mut motion = Motion::new();
        assert!(!motion.fast(1000 * MS));

        assert!(motion.touch(true, 1000 * MS));
        assert!(!motion.touch(true, 1010 * MS), "a second finger changes nothing");
        assert!(motion.fast(9000 * MS), "a finger that rests is still down");

        assert!(motion.touch(false, 9000 * MS));
        assert!(motion.fast(9400 * MS));
        assert!(!motion.fast(9500 * MS));
    }

    #[test]
    fn a_fling_keeps_the_rate_until_it_settles() {
        let mut motion = Motion::new();
        motion.touch(true, 1000 * MS);
        motion.touch(false, 1100 * MS);
        redraws(&mut motion, 1100, 3100, 11);

        assert!(motion.fast(3400 * MS));
        assert!(!motion.fast(3600 * MS));
    }

    #[test]
    fn an_animation_asks_without_a_finger() {
        let mut motion = Motion::new();
        redraws(&mut motion, 1000, 1080, 16);
        assert!(!motion.fast(1080 * MS), "a few redraws are not a movement");

        redraws(&mut motion, 1096, 1112, 16);
        assert!(motion.fast(1112 * MS));
    }

    #[test]
    fn a_spinner_does_not_hold_the_rate() {
        let mut motion = Motion::new();
        redraws(&mut motion, 1000, 5000, 16);
        assert!(motion.fast(5000 * MS));

        redraws(&mut motion, 5016, 7000, 16);
        // A late frame is not a rest.
        redraws(&mut motion, 7100, 9000, 16);
        assert!(!motion.fast(9000 * MS));

        motion.touch(true, 9010 * MS);
        motion.touch(false, 9100 * MS);
        redraws(&mut motion, 9100, 12000, 16);
        assert!(motion.fast(12000 * MS), "a finger asks again");
    }

    #[test]
    fn an_animation_after_a_rest_asks_again() {
        let mut motion = Motion::new();
        redraws(&mut motion, 1000, 9000, 16);
        redraws(&mut motion, 9600, 9800, 16);
        assert!(motion.fast(9800 * MS));
    }

    #[test]
    fn an_animation_after_a_blinking_caret_asks() {
        let mut motion = Motion::new();
        redraws(&mut motion, 1000, 11_000, 500);
        redraws(&mut motion, 11_500, 11_700, 16);
        assert!(motion.fast(11_700 * MS));
    }

    #[test]
    fn a_redraw_every_50_ms_does_not_ask() {
        let mut motion = Motion::new();
        for now in (0..10_000).step_by(50) {
            motion.redraw(now * MS);
            assert!(!motion.fast(now * MS));
        }
    }

    #[test]
    fn a_blinking_caret_does_not_ask() {
        let mut motion = Motion::new();
        for blink in 0..100 {
            let now = blink * 500 * MS;
            motion.redraw(now);
            assert!(!motion.fast(now));
        }
    }
}
