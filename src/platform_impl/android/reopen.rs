//! Decides when a tap brings the soft keyboard back. Back, a gesture or another app hides it
//! without a word to the app, which still has its field focused and so never asks again.
#![cfg_attr(not(android_platform), allow(dead_code))]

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

    /// The app drew a frame. Returns whether to show the keyboard if the app still takes text.
    pub(crate) fn drawn(&mut self) -> bool {
        let handled = *self == Self::Handled;
        if handled {
            *self = Self::Idle;
        }
        handled
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(!touch.drawn());
        assert!(touch.handled());
        assert!(!touch.handled(), "one frame is asked for, not one a turn");
        assert!(touch.drawn());
        assert!(!touch.drawn());
    }

    #[test]
    fn a_tap_with_the_keyboard_shown_changes_nothing() {
        let mut touch = tap(false);
        assert!(!touch.handled());
        assert!(!touch.drawn());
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
        assert!(!touch.drawn());
    }
}
