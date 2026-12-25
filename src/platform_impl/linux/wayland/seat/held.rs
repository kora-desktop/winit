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

    /// Nothing is held any more: the compositor took it for something else, such as a drag.
    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// The serial of the press to ask with.
    pub fn serial(&self) -> Option<u32> {
        self.0.iter().find_map(|(_, serial)| *serial)
    }
}

/// The newest of the serials, which wrap around.
pub fn newest(serials: impl IntoIterator<Item = u32>) -> Option<u32> {
    serials.into_iter().reduce(|a, b| if (b.wrapping_sub(a) as i32) > 0 { b } else { a })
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
    fn the_newest_of_a_button_and_a_finger() {
        assert_eq!(newest([]), None);
        assert_eq!(newest([4, 9]), Some(9));
        assert_eq!(newest([9, 4]), Some(9));
        assert_eq!(newest([u32::MAX, 3]), Some(3), "they wrap around");
    }
}
