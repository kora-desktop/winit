//! Places a moving finger where it was at one fixed time before each frame's vsync, as Android
//! does for its own views. The panel reads the finger on a clock of its own, so the newest move is
//! now older and now newer when a frame begins, and what follows it moves unevenly. Times are in
//! nanoseconds of `CLOCK_MONOTONIC`.
#![cfg_attr(not(android_platform), allow(dead_code))]

use std::collections::VecDeque;

const MS: i64 = 1_000_000;

// The numbers of Android's `InputConsumer`.
/// How long before its vsync a frame shows the finger. Most frames then lie between two moves.
const LATENCY: i64 = 5 * MS;
/// Two moves closer than this, or further apart than [`MAX_GAP`], do not tell the finger's speed.
const MIN_GAP: i64 = 2 * MS;
const MAX_GAP: i64 = 20 * MS;
/// The furthest a finger is carried on past its newest move, which is also never more than half
/// the time between the last two.
const MAX_AHEAD: i64 = 8 * MS;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Finger {
    pub(crate) id: i32,
    pub(crate) x: f32,
    pub(crate) y: f32,
    pub(crate) pressure: f32,
}

/// Where the fingers of one device were at a time.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Sample {
    pub(crate) device: i32,
    pub(crate) time: i64,
    pub(crate) fingers: Vec<Finger>,
}

impl Sample {
    /// The fingers at `time`, on the line through `self` and the later `next`.
    fn on_the_way_to(&self, next: &Self, time: i64) -> Self {
        let part = (time - self.time) as f32 / (next.time - self.time) as f32;
        let place = |to: &Finger| {
            let from = self.fingers.iter().find(|from| from.id == to.id).unwrap_or(to);
            Finger { x: from.x + (to.x - from.x) * part, y: from.y + (to.y - from.y) * part, ..*to }
        };
        Self { device: next.device, time, fingers: next.fingers.iter().map(place).collect() }
    }
}

/// The moves of the fingers on the screen, and which of them the app has heard of.
#[derive(Debug, Default)]
pub(crate) struct Resampler {
    /// By time: the last ones told, as far as a line needs them, and all that came after.
    samples: VecDeque<Sample>,
    /// The time the app knows the fingers' place for.
    told: i64,
}

impl Resampler {
    /// A finger came down or left, so no line leads across this time. `down` is where the fingers
    /// on the screen are, when the app just heard that.
    pub(crate) fn restart(&mut self, down: Option<Sample>) {
        self.samples.clear();
        self.told = down.as_ref().map_or(0, |down| down.time);
        self.samples.extend(down);
    }

    /// The fingers moved. Returns the move when the app is to hear it now; with `hold`, a frame
    /// is coming and [`Resampler::frame`] tells it then.
    pub(crate) fn moved(&mut self, sample: Sample, hold: bool) -> Option<Sample> {
        if self.samples.back().is_some_and(|last| last.device != sample.device) {
            self.restart(None);
        }
        self.samples.push_back(sample);
        if hold {
            None
        } else {
            self.newest()
        }
    }

    /// Whether the app has not heard of the newest move.
    pub(crate) fn holds(&self) -> bool {
        self.samples.back().is_some_and(|newest| newest.time > self.told)
    }

    /// The newest move, when the app has not heard of it.
    pub(crate) fn newest(&mut self) -> Option<Sample> {
        let newest = self.samples.back()?.clone();
        self.tell(newest)
    }

    /// Where the fingers are in the frame of `vsync`, when that is later than the app knows.
    pub(crate) fn frame(&mut self, vsync: i64) -> Option<Sample> {
        let time = vsync - LATENCY;
        let next = self.samples.iter().position(|sample| sample.time >= time);
        let to = next.unwrap_or(self.samples.len().checked_sub(1)?);
        let Some(from) = to.checked_sub(1) else {
            // One move alone: told as it is, once its time has come.
            return if next.is_none() { self.newest() } else { None };
        };
        let (from, to) = (&self.samples[from], &self.samples[to]);
        let gap = to.time - from.time;

        let place = if next.is_some() {
            if gap < MIN_GAP {
                from.clone()
            } else {
                from.on_the_way_to(to, time)
            }
        } else if (MIN_GAP..=MAX_GAP).contains(&gap) {
            let ahead = (gap / 2).min(MAX_AHEAD);
            from.on_the_way_to(to, time.min(to.time + ahead))
        } else {
            to.clone()
        };
        self.tell(place)
    }

    fn tell(&mut self, sample: Sample) -> Option<Sample> {
        if sample.time <= self.told {
            return None;
        }
        self.told = sample.time;
        while self.samples.len() > 2 && self.samples[1].time <= self.told {
            self.samples.pop_front();
        }
        Some(sample)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A slow drag and a fling recorded on a 120 Hz phone: when the system read each move of the
    /// finger (ms) and the app heard it (us), and each frame's vsync and when it took the finger's
    /// place (us). The finger went at one speed.
    const DRAG: (&[(i64, i64)], &[(i64, i64)]) = (
        &[
            (33, 34906),
            (41, 43284),
            (50, 51994),
            (58, 59930),
            (66, 68293),
            (75, 78769),
            (83, 84608),
            (91, 93332),
            (100, 101893),
            (108, 109705),
            (116, 117546),
            (124, 126212),
            (133, 134944),
            (142, 143564),
            (150, 152199),
            (158, 160069),
            (166, 168140),
            (175, 179018),
            (183, 184940),
            (191, 192663),
            (200, 201669),
            (208, 209994),
            (216, 218415),
            (225, 226688),
            (233, 235006),
            (241, 242943),
            (249, 251076),
            (258, 260102),
            (266, 268012),
            (275, 277106),
            (284, 286360),
            (292, 293378),
            (300, 302117),
        ],
        &[
            (51642, 52872),
            (59952, 61484),
            (68734, 70587),
            (76944, 79404),
            (85141, 86262),
            (93291, 94458),
            (101524, 102764),
            (109861, 110870),
            (118390, 119453),
            (126509, 127671),
            (135070, 136418),
            (143232, 144475),
            (151550, 152895),
            (159861, 161372),
            (168367, 169871),
            (176398, 179513),
            (184809, 186125),
            (193224, 194419),
            (201666, 202745),
            (209884, 211129),
            (218256, 219820),
            (226721, 227700),
            (234707, 235797),
            (242978, 243958),
            (251481, 252660),
            (259976, 261740),
            (267989, 269193),
            (276670, 278358),
            (284599, 286917),
            (293135, 294639),
            (301762, 303458),
        ],
    );
    const FLING: (&[(i64, i64)], &[(i64, i64)]) = (
        &[
            (0, 4077),
            (8, 10529),
            (17, 19014),
            (25, 26296),
            (33, 34687),
            (42, 43402),
            (51, 53449),
            (59, 60625),
            (66, 67955),
            (76, 77330),
            (83, 84646),
            (91, 93176),
            (101, 102783),
            (108, 110075),
        ],
        &[
            (20527, 21993),
            (29348, 30414),
            (37488, 38818),
            (45534, 46653),
            (53920, 55130),
            (62176, 63276),
            (70742, 71833),
            (78953, 80359),
            (87233, 88384),
            (95671, 96828),
            (103919, 105436),
            (112122, 113617),
        ],
    );

    /// A finger that goes down the screen by 1 px a millisecond.
    fn at(time: i64) -> Sample {
        let y = time as f32 / MS as f32;
        Sample { device: 1, time, fingers: vec![Finger { id: 0, x: 0.0, y, pressure: 1.0 }] }
    }

    fn y(sample: Option<Sample>) -> Option<f32> {
        sample.map(|sample| sample.fingers[0].y)
    }

    /// Replays a recording and returns each frame's step over the finger's own in that time, for
    /// a place taken from `place`, and how far the finger is behind each frame's vsync in ms.
    fn replay(
        (moves, frames): (&[(i64, i64)], &[(i64, i64)]),
        mut place: impl FnMut(&mut Resampler, i64) -> Option<Sample>,
    ) -> (Vec<f32>, f32) {
        let mut resampler = Resampler::default();
        let mut moves = moves.iter().peekable();
        resampler.restart(moves.next().map(|(read, _)| at(read * MS)));
        let (mut shown, mut steps, mut behind) = (0.0, Vec::new(), 0.0);
        let mut last = None;
        for &(vsync, taken) in frames {
            while let Some((read, _)) = moves.next_if(|(_, heard)| *heard <= taken) {
                assert_eq!(resampler.moved(at(read * MS), true), None);
            }
            let before = shown;
            shown = y(place(&mut resampler, vsync * 1000)).unwrap_or(before);
            if let Some(last) = last.replace(vsync) {
                steps.push((shown - before) / ((vsync - last) as f32 / 1000.0));
            }
            behind += vsync as f32 / 1000.0 - shown;
        }
        (steps, behind / frames.len() as f32)
    }

    fn uneven(steps: &[f32]) -> usize {
        steps.iter().filter(|step| !(0.9..=1.1).contains(*step)).count()
    }

    #[test]
    fn a_recorded_finger_moves_evenly_for_little_delay() {
        for (name, recording) in [("drag", DRAG), ("fling", FLING)] {
            let (newest, before) = replay(recording, |finger, _| finger.newest());
            let (resampled, after) = replay(recording, Resampler::frame);

            assert!(uneven(&newest) * 10 >= newest.len(), "{name}: {newest:?}");
            assert_eq!(uneven(&resampled), 0, "{name}: {resampled:?}");
            assert!(after - before < 4.0, "{name}: from {before} to {after} ms");
        }
    }

    #[test]
    fn a_panel_at_any_rate_gives_even_steps() {
        // A whole millisecond is 0.12 of a refresh. A move carried on by half the time between two
        // does not reach every frame of a panel slower than the screen: a newest one at 60 Hz
        // gives steps of 0 and 2.
        for (rate, off) in [(60, 0.45), (120, 0.26), (240, 0.26), (480, 0.26)] {
            // What the app is told in is whole milliseconds, and a little later.
            let moves: Vec<_> = (0..rate)
                .map(|n| n * 1_000_000 / rate + 700)
                .map(|read| (read / 1000, read + 1500))
                .collect();
            let frames: Vec<_> =
                (6..110).map(|n| n * 8333).map(|vsync| (vsync, vsync + 1200)).collect();
            let (steps, _) = replay((&moves, &frames), Resampler::frame);

            assert!(steps.iter().all(|step| (step - 1.0).abs() < off), "{rate} Hz: {steps:?}");
        }
    }

    #[test]
    fn a_move_with_no_frame_coming_is_told_at_once() {
        let mut finger = Resampler::default();
        finger.restart(Some(at(0)));
        assert_eq!(finger.moved(at(8 * MS), false), Some(at(8 * MS)));
        assert!(!finger.holds());
        assert_eq!(finger.newest(), None);
    }

    #[test]
    fn a_frame_never_takes_the_finger_back() {
        let mut finger = Resampler::default();
        finger.restart(Some(at(0)));
        let _ = finger.moved(at(8 * MS), false);
        assert_eq!(finger.moved(at(16 * MS), true), None);
        assert_eq!(finger.frame(12 * MS), None, "the app already knows a later place");
        assert!(finger.holds());
        assert_eq!(y(finger.frame(20 * MS)), Some(15.0));
        assert_eq!(finger.frame(20 * MS), None, "the same frame again");
        assert_eq!(y(finger.newest()), Some(16.0), "a lift tells the rest");
    }

    #[test]
    fn a_finger_is_carried_on_by_half_a_move_at_most() {
        let mut finger = Resampler::default();
        finger.restart(Some(at(0)));
        let _ = finger.moved(at(8 * MS), true);
        assert_eq!(y(finger.frame(15 * MS)), Some(10.0));
        assert_eq!(y(finger.frame(23 * MS)), Some(12.0));
        assert_eq!(finger.frame(31 * MS), None);
        assert!(!finger.holds(), "nothing is left to ask a frame for");
    }

    #[test]
    fn a_finger_that_rested_is_not_carried_on() {
        let mut finger = Resampler::default();
        finger.restart(Some(at(0)));
        let _ = finger.moved(at(300 * MS), true);
        assert_eq!(y(finger.frame(310 * MS)), Some(300.0));
    }

    #[test]
    fn a_move_alone_is_told_once() {
        let mut finger = Resampler::default();
        let _ = finger.moved(at(8 * MS), true);
        assert_eq!(finger.frame(10 * MS), None, "the frame is of before it");
        assert_eq!(finger.frame(18 * MS), Some(at(8 * MS)));
        assert_eq!(finger.frame(26 * MS), None);
        assert!(!finger.holds(), "nothing is left to ask a frame for");
    }

    #[test]
    fn each_finger_keeps_its_own_way() {
        let two = |time: i64, left: f32, right: f32| Sample {
            device: 1,
            time,
            fingers: vec![Finger { id: 4, x: left, y: 0.0, pressure: 1.0 }, Finger {
                id: 7,
                x: right,
                y: 0.0,
                pressure: 1.0,
            }],
        };
        let mut pinch = Resampler::default();
        pinch.restart(Some(two(0, 100.0, 200.0)));
        let _ = pinch.moved(two(10 * MS, 90.0, 220.0), true);
        assert_eq!(pinch.frame(10 * MS), Some(two(5 * MS, 95.0, 210.0)));
    }
}
