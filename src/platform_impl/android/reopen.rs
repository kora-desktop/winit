//! Decides when a tap brings the soft keyboard back. Back, a gesture or another app hides it
//! without a word to the app, which still has its field focused and so never asks again.
//!
//! And when it stays away: an app lets go of the keyboard as its window loses the focus and asks
//! again as it gets it back, which would bring up one that the person had put away.
#![cfg_attr(not(android_platform), allow(dead_code))]

use std::time::{Duration, Instant};

/// How far a finger moves, in density-independent pixels, before its touch is no longer a tap:
/// Android's own touch slop.
pub(crate) const SLOP: f32 = 8.0;

/// The touch under way, and what the app has done about it since.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub(crate) enum ReopenOnTap {
    #[default]
    Idle,
    /// One finger is down here and has not left yet.
    Down(f32, f32),
    /// A tap ended with the keyboard hidden; the app has not handled it yet.
    Tapped,
    /// The app handled the tap, and its next frame says whether a field still takes text.
    Handled,
}

impl ReopenOnTap {
    pub(crate) fn down(&mut self, x: f32, y: f32) {
        *self = Self::Down(x, y);
    }

    pub(crate) fn moved(&mut self, x: f32, y: f32, slop: f32) {
        if let Self::Down(from_x, from_y) = *self {
            if (x - from_x).hypot(y - from_y) > slop {
                *self = Self::Idle;
            }
        }
    }

    /// A second finger came down, or the system took the touch.
    pub(crate) fn lost(&mut self) {
        *self = Self::Idle;
    }

    /// The finger lifted. `hidden` is only asked after a tap: whether the app takes text with no
    /// keyboard on screen.
    pub(crate) fn lifted(&mut self, hidden: impl FnOnce() -> bool) {
        let tap = matches!(self, Self::Down(..));
        *self = if tap && hidden() { Self::Tapped } else { Self::Idle };
    }

    /// The app handled the events so far. Returns whether to draw a frame, in which the app lets
    /// go of its field if the tap was outside it.
    pub(crate) fn handled(&mut self) -> bool {
        let tapped = *self == Self::Tapped;
        if tapped {
            *self = Self::Handled;
        }
        tapped
    }

    /// The app drew a frame. Returns whether to show the keyboard if the app still takes text:
    /// not when the app says that the tap was `beside` its field.
    pub(crate) fn drawn(&mut self, beside: bool) -> bool {
        let handled = *self == Self::Handled;
        if handled {
            *self = Self::Idle;
        }
        handled && !beside
    }
}

/// One hidden for less than this went together with the window's focus.
const PUT_AWAY: Duration = Duration::from_millis(500);

/// Whether the person has put away the keyboard of the field that takes text.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub(crate) struct PutAway {
    since: Option<Instant>,
}

impl PutAway {
    /// The window's insets changed while a field takes text. `shown` is `None` where the system
    /// does not say.
    pub(crate) fn seen(&mut self, shown: Option<bool>, now: Instant) {
        if shown == Some(false) {
            self.since.get_or_insert(now);
        } else {
            self.since = None;
        }
    }

    /// The window lost the focus. Returns whether the keyboard stays away when it is back.
    pub(crate) fn left(&self, now: Instant) -> bool {
        self.since.is_some_and(|since| now.duration_since(since) >= PUT_AWAY)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_keyboard_that_was_put_away_stays_away_after_the_app_was_left() {
        let start = Instant::now();
        let at = |millis| start + Duration::from_millis(millis);
        let mut keyboard = PutAway::default();
        keyboard.seen(Some(true), at(0));
        keyboard.seen(Some(false), at(1000));
        // Its way out goes on.
        keyboard.seen(Some(false), at(1300));
        assert!(keyboard.left(at(1600)));
        assert!(keyboard.left(at(9000)), "also when it was not asked for in between");
    }

    #[test]
    fn a_keyboard_that_was_up_comes_back_with_the_app() {
        let start = Instant::now();
        let at = |millis| start + Duration::from_millis(millis);
        let mut keyboard = PutAway::default();
        assert!(!keyboard.left(at(0)), "it was never seen");
        keyboard.seen(Some(true), at(1000));
        assert!(!keyboard.left(at(9000)));
        // Hidden by the system as the person leaves.
        keyboard.seen(Some(true), at(10_000));
        keyboard.seen(Some(false), at(20_000));
        assert!(!keyboard.left(at(20_100)));
        // Back up after it was put away.
        keyboard.seen(Some(false), at(30_000));
        keyboard.seen(Some(true), at(31_000));
        assert!(!keyboard.left(at(40_000)));
        // An older system does not say.
        keyboard.seen(None, at(50_000));
        assert!(!keyboard.left(at(60_000)));
    }

    fn tap(hidden: bool) -> ReopenOnTap {
        let mut touch = ReopenOnTap::default();
        touch.down(10.0, 10.0);
        touch.moved(13.0, 14.0, SLOP);
        touch.lifted(|| hidden);
        touch
    }

    #[test]
    fn a_tap_with_the_keyboard_hidden_shows_it_once_the_app_drew() {
        let mut touch = tap(true);
        // A frame that was already due is drawn before the app has seen the tap.
        assert!(!touch.drawn(false));
        assert!(touch.handled());
        assert!(!touch.handled(), "one frame is asked for, not one a turn");
        assert!(touch.drawn(false));
        assert!(!touch.drawn(false));
    }

    #[test]
    fn a_tap_with_the_keyboard_shown_changes_nothing() {
        let mut touch = tap(false);
        assert!(!touch.handled());
        assert!(!touch.drawn(false));
    }

    #[test]
    fn a_tap_beside_the_field_leaves_the_keyboard_hidden_and_the_next_one_shows_it() {
        let mut touch = tap(true);
        assert!(touch.handled());
        assert!(!touch.drawn(true));
        assert!(!touch.drawn(false), "the tap is answered");
        touch.down(10.0, 10.0);
        touch.lifted(|| true);
        assert!(touch.handled());
        assert!(touch.drawn(false));
    }

    #[test]
    fn a_drag_a_second_finger_or_a_lost_touch_is_no_tap() {
        let ends: [fn(&mut ReopenOnTap); 3] = [
            |touch| touch.moved(10.0, 40.0, SLOP),
            ReopenOnTap::lost,
            // Back to where it started after a drag.
            |touch| {
                touch.moved(10.0, 40.0, SLOP);
                touch.moved(10.0, 10.0, SLOP);
            },
        ];
        for end in ends {
            let mut touch = ReopenOnTap::default();
            touch.down(10.0, 10.0);
            end(&mut touch);
            touch.lifted(|| panic!("only a tap asks about the keyboard"));
            assert!(!touch.handled());
        }
    }

    #[test]
    fn a_new_touch_replaces_a_tap_not_answered_yet() {
        let mut touch = tap(true);
        touch.down(50.0, 50.0);
        assert!(!touch.handled());
        assert!(!touch.drawn(false));
    }
}
