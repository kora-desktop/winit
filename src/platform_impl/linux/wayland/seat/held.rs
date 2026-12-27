//! What the user holds down, for a request that needs the press it came from.

/// The buttons of a pointer or the fingers on a window that are down.
///
/// The compositor gives a drag only to the press that everything held since began with, as long as
/// that one is held itself: a second finger or button has no say.
#[derive(Debug)]
pub struct Held<T>(Vec<(T, Option<u32>)>);

impl<T> Default for Held<T> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<T: PartialEq> Held<T> {
    pub fn press(&mut self, what: T, serial: u32) {
        // Its release may have gone to someone else.
        self.release(&what);
        let first = self.0.is_empty().then_some(serial);
        self.0.push((what, first));
    }

    pub fn release(&mut self, what: &T) {
        self.0.retain(|(held, _)| held != what);
    }

    pub fn held(&self) -> impl Iterator<Item = T> + '_
    where
        T: Copy,
    {
        self.0.iter().map(|(held, _)| *held)
    }

    /// Nothing is held any more: the compositor took it for something else, such as a drag.
    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// What is held stays so until its release, but none of it has a say any more: the
    /// compositor gave its press to something else, such as a popup.
    pub fn spend(&mut self) {
        self.0.iter_mut().for_each(|(_, serial)| *serial = None);
    }

    /// The serial of the press to ask with.
    pub fn serial(&self) -> Option<u32> {
        self.0.iter().find_map(|(_, serial)| *serial)
    }
}

/// The newest of the presses, each with its serial. Serials wrap around.
pub fn newest<T>(presses: impl IntoIterator<Item = (T, u32)>) -> Option<(T, u32)> {
    presses.into_iter().reduce(|a, b| if (b.1.wrapping_sub(a.1) as i32) > 0 { b } else { a })
}

/// The press to ask with for what the compositor gives to one: of those `held`, or else the
/// `last` of each device. One that is over still opens a popup.
pub fn press_to_ask_with<T>(
    held: impl IntoIterator<Item = (T, u32)>,
    last: impl IntoIterator<Item = (T, u32)>,
) -> Option<(T, u32)> {
    newest(held).or_else(|| newest(last))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drag_asks_with_the_press_it_came_from() {
        let mut held = Held::default();
        assert_eq!(held.serial(), None);
        held.press("left", 7);
        assert_eq!(held.serial(), Some(7));
        held.release(&"left");
        assert_eq!(held.serial(), None, "a click that is over starts no drag");
    }

    #[test]
    fn a_second_finger_has_no_say() {
        let mut held = Held::default();
        held.press(0, 7);
        held.press(1, 9);
        assert_eq!(held.serial(), Some(7));
        held.release(&0);
        assert_eq!(held.serial(), None, "the drag would never end");
        held.release(&1);
        held.press(0, 12);
        assert_eq!(held.serial(), Some(12));
    }

    #[test]
    fn a_press_after_a_drag_took_the_last_one() {
        let mut held = Held::default();
        // The drag may have been asked for by someone else, who does not tell.
        held.press(0, 7);
        held.press(0, 9);
        assert_eq!(held.serial(), Some(9));

        held.press(1, 10);
        held.clear();
        held.press(2, 11);
        assert_eq!(held.serial(), Some(11));
    }

    #[test]
    fn a_press_that_was_spent_has_no_say_while_it_lasts() {
        let mut held = Held::default();
        held.press(0, 7);
        held.spend();
        assert_eq!(held.serial(), None);
        held.press(1, 9);
        assert_eq!(held.serial(), None, "the compositor still goes by the first");
        held.release(&0);
        held.release(&1);
        held.press(0, 12);
        assert_eq!(held.serial(), Some(12));
    }

    #[test]
    fn the_newest_of_a_button_and_a_finger() {
        assert_eq!(newest::<&str>([]), None);
        assert_eq!(newest([("button", 4), ("finger", 9)]), Some(("finger", 9)));
        assert_eq!(newest([("button", 9), ("finger", 4)]), Some(("button", 9)));
        let wrapped = [("button", u32::MAX), ("finger", 3)];
        assert_eq!(newest(wrapped), Some(("finger", 3)));
    }

    #[test]
    fn a_finger_moves_a_window_that_a_mouse_was_used_on() {
        let click = ("button", 7);
        let finger = ("finger", 9);
        assert_eq!(press_to_ask_with([finger], [click, finger]), Some(finger));
        assert_eq!(press_to_ask_with([click], [click, ("finger", 3)]), Some(click));
        // A finger still down while the mouse clicks elsewhere is the one that asks.
        assert_eq!(press_to_ask_with([finger], [("button", 12), finger]), Some(finger));
        // A menu that opens as the press ends.
        assert_eq!(press_to_ask_with([], [click, finger]), Some(finger));
        assert_eq!(press_to_ask_with::<&str>([], []), None);
    }
}
