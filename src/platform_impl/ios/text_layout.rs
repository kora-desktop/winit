//! Where the app draws the focused field's text, so UIKit's own selection (the handles, the
//! loupe, the edit menu) can find a character under a finger and draw around a range.
//!
//! Nothing here needs UIKit, so its tests run on any host.
#![cfg_attr(not(ios_platform), allow(dead_code))]

/// A rectangle in the view's points.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    fn right(&self) -> f64 {
        self.x + self.width
    }

    fn bottom(&self) -> f64 {
        self.y + self.height
    }

    fn middle_x(&self) -> f64 {
        self.x + self.width / 2.0
    }

    pub(crate) fn contains(&self, x: f64, y: f64) -> bool {
        (self.x..=self.right()).contains(&x) && (self.y..=self.bottom()).contains(&y)
    }

    pub(crate) fn grow(&self, by: f64) -> Rect {
        Rect {
            x: self.x - by,
            y: self.y - by,
            width: self.width + 2.0 * by,
            height: self.height + 2.0 * by,
        }
    }

    fn union(&self, other: &Rect) -> Rect {
        let (x, y) = (self.x.min(other.x), self.y.min(other.y));
        Rect {
            x,
            y,
            width: self.right().max(other.right()) - x,
            height: self.bottom().max(other.bottom()) - y,
        }
    }

    fn intersection(&self, other: &Rect) -> Option<Rect> {
        let (x, y) = (self.x.max(other.x), self.y.max(other.y));
        let (right, bottom) = (self.right().min(other.right()), self.bottom().min(other.bottom()));
        (right >= x && bottom > y).then_some(Rect { x, y, width: right - x, height: bottom - y })
    }

    /// What is left of the rectangle beside, above and below `cover`.
    fn without(&self, cover: &Rect) -> Vec<Rect> {
        let Some(hole) = self.intersection(cover).filter(|hole| hole.width > 0.0) else {
            return vec![*self];
        };
        let side =
            |x: f64, right: f64| Rect { x, y: hole.y, width: right - x, height: hole.height };
        let row = |y: f64, bottom: f64| Rect { y, height: bottom - y, ..*self };
        [
            row(self.y, hole.y),
            side(self.x, hole.x),
            side(hole.right(), self.right()),
            row(hole.bottom(), self.bottom()),
        ]
        .into_iter()
        .filter(|left| left.width > 0.0 && left.height > 0.0)
        .collect()
    }

    /// Whether `other` sits on the same line: their middles are at the same height.
    fn same_line(&self, other: &Rect) -> bool {
        let middle = |r: &Rect| r.y + r.height / 2.0;
        (middle(self) - middle(other)).abs() < self.height.max(other.height) / 2.0
    }
}

/// A piece of a selection on one line, as `selectionRectsForRange:` returns it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SelectionRect {
    pub rect: Rect,
    pub contains_start: bool,
    pub contains_end: bool,
}

/// How wide the caret is. UIKit draws its own caret even where this is 0, and then opens no edit
/// menu on a tap, so the app leaves the caret to it.
pub(crate) const CARET_WIDTH: f64 = 2.0;

/// The field's text as drawn: a box for each char, then the caret at the end of the text.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct TextLayout {
    /// The part of the view that shows the field's text.
    pub area: Rect,
    /// The part of the view where touches are the field's, its padding included.
    pub touch: Rect,
    /// What lies over the field.
    pub covers: Vec<Rect>,
    /// One more than the chars of the text: the last is the caret after the last char.
    pub boxes: Vec<Rect>,
    /// The colour of the caret, the handles and the selection, if not the system's.
    pub tint: Option<[f32; 4]>,
}

impl TextLayout {
    /// The chars the layout covers.
    pub(crate) fn chars(&self) -> usize {
        self.boxes.len().saturating_sub(1)
    }

    /// The caret before char `index`, or after the text at its end.
    pub(crate) fn caret(&self, index: usize) -> Option<Rect> {
        let b = self.boxes.get(index.min(self.chars()))?;
        Some(Rect { x: b.x, y: b.y, width: CARET_WIDTH, height: b.height })
    }

    /// Whether the text is somewhere else than in `before`, more than typing moves it.
    pub(crate) fn moved_from(&self, before: &TextLayout) -> bool {
        let (Some(now), Some(before)) = (self.boxes.first(), before.boxes.first()) else {
            return false;
        };
        (now.x - before.x).abs() > 1.0 || (now.y - before.y).abs() > 1.0
    }

    /// Whether a touch is for the field's text: on the field, or as far as `handles` reach
    /// around the text while something is selected, and not on what covers it. Without a
    /// selection a margin would take the taps of a button drawn close to the field, such as Send.
    pub(crate) fn takes_touch(&self, x: f64, y: f64, handles: Option<f64>) -> bool {
        (self.touch.contains(x, y) || self.area.grow(handles.unwrap_or(0.0)).contains(x, y))
            && !self.covers.iter().any(|cover| cover.contains(x, y))
    }

    /// Whether a finger resting at a point got the focus for this field: the field that had it
    /// `before`, if any, is somewhere else.
    pub(crate) fn came_under(&self, before: Option<&TextLayout>, x: f64, y: f64) -> bool {
        self.takes_touch(x, y, None) && !before.is_some_and(|before| before.takes_touch(x, y, None))
    }

    /// One rectangle per line that chars `start..end` cover, cut to the area, in pieces where
    /// something covers part of it.
    pub(crate) fn selection_rects(&self, start: usize, end: usize) -> Vec<SelectionRect> {
        let (start, end) = (start.min(end), end.max(start).min(self.chars()));
        let mut lines: Vec<Rect> = Vec::new();
        for b in &self.boxes[start.min(end)..end] {
            match lines.last_mut() {
                Some(line) if line.same_line(b) => *line = line.union(b),
                _ => lines.push(*b),
            }
        }
        let count = lines.len();
        lines
            .into_iter()
            .enumerate()
            .filter_map(|(i, line)| Some((i, line.intersection(&self.area)?)))
            .flat_map(|(i, line)| {
                let mut pieces = vec![line];
                for cover in &self.covers {
                    pieces = pieces.iter().flat_map(|piece| piece.without(cover)).collect();
                }
                // Handles sit at the ends of the line, so a covered end has none.
                let middle = line.y + line.height / 2.0;
                pieces.into_iter().map(move |rect| SelectionRect {
                    rect,
                    contains_start: i == 0 && rect.contains(line.x, middle),
                    contains_end: i + 1 == count && rect.contains(line.right(), middle),
                })
            })
            .collect()
    }

    /// The char boundary nearest to a point, which is first brought inside the area.
    pub(crate) fn closest(&self, x: f64, y: f64) -> usize {
        let area = &self.area;
        let x = x.clamp(area.x, area.right().max(area.x));
        let y = y.clamp(area.y, area.bottom().max(area.y));
        let distance = |b: &Rect| {
            if y < b.y {
                b.y - y
            } else if y > b.bottom() {
                y - b.bottom()
            } else {
                0.0
            }
        };
        // The line nearest to the point, the first of equals.
        let Some(nearest) = self
            .boxes
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| distance(a).total_cmp(&distance(b)))
            .map(|(i, _)| i)
        else {
            return 0;
        };
        let line = &self.boxes[nearest];
        let mut first = nearest;
        while first > 0 && self.boxes[first - 1].same_line(line) {
            first -= 1;
        }
        let mut last = nearest;
        while last + 1 < self.boxes.len() && self.boxes[last + 1].same_line(line) {
            last += 1;
        }
        for (i, b) in self.boxes[first..=last].iter().enumerate() {
            if x < b.middle_x() {
                return first + i;
            }
        }
        // Past the line's end: before its line break or the end caret, after its last char
        // when the line wraps.
        if self.boxes[last].width == 0.0 {
            last
        } else {
            last + 1
        }
    }

    /// The char whose box holds the point.
    pub(crate) fn char_at(&self, x: f64, y: f64) -> Option<usize> {
        self.boxes[..self.chars()].iter().position(|b| b.contains(x, y))
    }

    /// The boundary `lines` lines above (negative) or below the caret at `index`, nearest to its
    /// left edge.
    pub(crate) fn vertical(&self, index: usize, lines: isize) -> usize {
        let Some(mut caret) = self.caret(index) else { return index };
        let mut at = index;
        for _ in 0..lines.unsigned_abs() {
            let y = match lines < 0 {
                true => caret.y - caret.height / 2.0,
                false => caret.bottom() + caret.height / 2.0,
            };
            if y < self.area.y || y > self.area.bottom() {
                break;
            }
            at = self.closest(caret.x, y);
            caret = self.caret(at).unwrap_or(caret);
        }
        at
    }
}

/// The char index of a UTF-16 offset into `text`.
pub(crate) fn char_index(text: &str, offset16: usize) -> usize {
    let mut units = 0;
    for (index, c) in text.chars().enumerate() {
        if units >= offset16 {
            return index;
        }
        units += c.len_utf16();
    }
    text.chars().count()
}

/// The UTF-16 offset of char `index` of `text`.
pub(crate) fn offset16(text: &str, index: usize) -> usize {
    text.chars().take(index).map(char::len_utf16).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f64, y: f64, width: f64, height: f64) -> Rect {
        Rect { x, y, width, height }
    }

    /// "ab\ncd", 10 points a char, lines 20 tall from y 100; the area shows both lines.
    fn two_lines() -> TextLayout {
        TextLayout {
            area: rect(0.0, 100.0, 200.0, 40.0),
            touch: rect(-10.0, 90.0, 220.0, 60.0),
            covers: Vec::new(),
            boxes: vec![
                rect(0.0, 100.0, 10.0, 20.0),
                rect(10.0, 100.0, 10.0, 20.0),
                rect(20.0, 100.0, 0.0, 20.0),
                rect(0.0, 120.0, 10.0, 20.0),
                rect(10.0, 120.0, 10.0, 20.0),
                rect(20.0, 120.0, 0.0, 20.0),
            ],
            tint: None,
        }
    }

    #[test]
    fn touches_on_the_whole_field_are_its_own() {
        let layout = two_lines();
        assert!(layout.takes_touch(50.0, 110.0, None), "the text");
        assert!(layout.takes_touch(-8.0, 95.0, None), "the padding");
        assert!(!layout.takes_touch(50.0, 155.0, None), "a button under the field");
        assert!(layout.takes_touch(50.0, 155.0, Some(24.0)), "a handle");
    }

    #[test]
    fn a_resting_finger_focuses_the_field_under_it() {
        let here = two_lines();
        let mut above = two_lines();
        above.touch.y -= 200.0;
        above.area.y -= 200.0;
        assert!(here.came_under(None, 50.0, 110.0), "the first field");
        assert!(here.came_under(Some(&above), 50.0, 110.0), "the focus came from another");
        assert!(!here.came_under(Some(&here), 50.0, 110.0), "it had the focus");
        assert!(!above.came_under(Some(&here), 50.0, 110.0), "the focus went elsewhere");
    }

    #[test]
    fn touches_on_what_covers_the_field_are_not() {
        let mut layout = two_lines();
        layout.covers = vec![rect(100.0, 80.0, 300.0, 40.0)];
        assert!(!layout.takes_touch(150.0, 110.0, None));
        assert!(!layout.takes_touch(150.0, 110.0, Some(24.0)));
        assert!(layout.takes_touch(50.0, 110.0, None), "beside the cover");
        assert!(layout.takes_touch(150.0, 130.0, None), "below the cover");
    }

    #[test]
    fn a_selection_is_drawn_around_what_covers_it() {
        let mut layout = two_lines();
        layout.covers = vec![rect(12.0, 90.0, 300.0, 30.0)];
        let pieces = layout.selection_rects(0, 5);
        assert_eq!(pieces, [
            SelectionRect {
                rect: rect(0.0, 100.0, 12.0, 20.0),
                contains_start: true,
                contains_end: false,
            },
            SelectionRect {
                rect: rect(0.0, 120.0, 20.0, 20.0),
                contains_start: false,
                contains_end: true,
            },
        ]);

        layout.covers = vec![rect(0.0, 90.0, 300.0, 60.0)];
        assert_eq!(layout.selection_rects(0, 5), []);
    }

    #[test]
    fn a_point_finds_the_nearest_boundary_on_its_line() {
        let layout = two_lines();
        assert_eq!(layout.closest(4.0, 110.0), 0);
        assert_eq!(layout.closest(6.0, 110.0), 1);
        assert_eq!(layout.closest(16.0, 130.0), 5);
        // Past a line's end is before its line break, not after it.
        assert_eq!(layout.closest(150.0, 110.0), 2);
        assert_eq!(layout.closest(150.0, 130.0), 5);
        // Above or below the area is its first or last line.
        assert_eq!(layout.closest(6.0, 0.0), 1);
        assert_eq!(layout.closest(6.0, 900.0), 4);
    }

    #[test]
    fn past_the_end_of_a_wrapped_line_is_after_its_last_char() {
        let layout = TextLayout {
            area: rect(0.0, 0.0, 20.0, 40.0),
            touch: rect(0.0, 0.0, 20.0, 40.0),
            covers: Vec::new(),
            boxes: vec![
                rect(0.0, 0.0, 10.0, 20.0),
                rect(10.0, 0.0, 10.0, 20.0),
                rect(0.0, 20.0, 10.0, 20.0),
                rect(10.0, 20.0, 0.0, 20.0),
            ],
            tint: None,
        };
        assert_eq!(layout.closest(19.0, 10.0), 2);
    }

    #[test]
    fn a_selection_has_a_rectangle_per_line() {
        let layout = two_lines();
        assert_eq!(layout.selection_rects(1, 4), vec![
            SelectionRect {
                rect: rect(10.0, 100.0, 10.0, 20.0),
                contains_start: true,
                contains_end: false,
            },
            SelectionRect {
                rect: rect(0.0, 120.0, 10.0, 20.0),
                contains_start: false,
                contains_end: true,
            },
        ]);
        assert_eq!(layout.selection_rects(4, 1).len(), 2);
        assert!(layout.selection_rects(2, 2).is_empty());
    }

    #[test]
    fn a_selection_is_cut_to_the_area() {
        let mut layout = two_lines();
        layout.area = rect(0.0, 110.0, 200.0, 100.0);
        let rects = layout.selection_rects(0, 2);
        assert_eq!(rects[0].rect, rect(0.0, 110.0, 20.0, 10.0));
        layout.area = rect(0.0, 130.0, 200.0, 100.0);
        let rects = layout.selection_rects(0, 4);
        assert_eq!(rects.len(), 1);
        assert!(!rects[0].contains_start && rects[0].contains_end);
    }

    #[test]
    fn the_caret_sits_before_its_char_and_after_the_text_at_the_end() {
        let layout = two_lines();
        assert_eq!(layout.caret(1), Some(rect(10.0, 100.0, CARET_WIDTH, 20.0)));
        assert_eq!(layout.caret(5), Some(rect(20.0, 120.0, CARET_WIDTH, 20.0)));
        assert_eq!(layout.caret(9), Some(rect(20.0, 120.0, CARET_WIDTH, 20.0)));
        assert_eq!(TextLayout::default().caret(0), None);
    }

    #[test]
    fn the_text_moves_with_the_field_and_not_by_typing() {
        let before = two_lines();
        let mut typed = before.clone();
        typed.boxes.push(rect(30.0, 120.0, 0.0, 20.0));
        assert!(!typed.moved_from(&before));
        let mut lifted = before.clone();
        for b in &mut lifted.boxes {
            b.y -= 213.0;
        }
        assert!(lifted.moved_from(&before));
    }

    #[test]
    fn up_and_down_keep_the_column() {
        let layout = two_lines();
        assert_eq!(layout.vertical(1, 1), 4);
        assert_eq!(layout.vertical(4, -1), 1);
        assert_eq!(layout.vertical(4, 1), 4);
    }

    #[test]
    fn a_char_under_a_point() {
        let layout = two_lines();
        assert_eq!(layout.char_at(15.0, 125.0), Some(4));
        assert_eq!(layout.char_at(150.0, 125.0), None);
    }

    #[test]
    fn utf16_offsets_and_char_indices() {
        let text = "a😀b";
        assert_eq!(char_index(text, 3), 2);
        assert_eq!(offset16(text, 2), 3);
        assert_eq!(char_index(text, 99), 3);
    }
}
