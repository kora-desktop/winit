//! Turns the soft keyboard's text into IME edits, and the app's text into the keyboard's.
//!
//! The keyboard edits its own copy of the text and reports the whole copy after each change.
//! Setting that copy from the app's thread races with keys the keyboard is still taking, and
//! loses them, so the copy is diffed against what the app already has instead, and is only
//! set when the app changed its text itself, such as clearing a sent message.

/// An edit for the app, in the order given. Offsets are bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ImeEdit {
    /// Delete this many bytes before and after the cursor.
    Delete {
        before: usize,
        after: usize,
    },
    Commit(String),
    /// The text being composed and the cursor in it; empty to hide it.
    Preedit(String, Option<(usize, usize)>),
    /// Move the cursor and the selection's other end.
    Select {
        cursor: usize,
        anchor: usize,
    },
}

/// A field's text outside of any composition, with its cursor and selection anchor in bytes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Field {
    pub text: String,
    pub cursor: usize,
    pub anchor: usize,
}

#[derive(Debug)]
pub(crate) struct ImeText {
    /// The field as the app has it once it applied every edit sent so far.
    committed: Field,
    /// The keyboard's whole text from the last update.
    text: String,
    /// The preedit the app is showing, and where it starts in `text`.
    preedit: Option<(String, usize)>,
    /// Fields the app passes through while it catches up with the edits sent, oldest first.
    sent: Vec<Field>,
    /// The app has not had its turn with the last edits, so it may report one field repeatedly.
    unheard: bool,
    /// The count of clears of the keyboard's text that this state started from.
    resets: usize,
    /// Edits from a clear that the next keyboard update sends.
    pending: Vec<ImeEdit>,
}

impl Default for ImeText {
    fn default() -> Self {
        Self::new()
    }
}

impl ImeText {
    pub(crate) const fn new() -> Self {
        Self {
            committed: Field { text: String::new(), cursor: 0, anchor: 0 },
            text: String::new(),
            preedit: None,
            sent: Vec::new(),
            unheard: false,
            resets: 0,
            pending: Vec::new(),
        }
    }

    /// Takes the keyboard's whole text, with the cursor and composing region in chars.
    #[cfg(test)]
    pub(crate) fn update(
        &mut self,
        text: &str,
        selection_end: usize,
        compose: Option<(usize, usize)>,
    ) -> Vec<ImeEdit> {
        self.update_with_selection(text, (selection_end, selection_end), compose)
    }

    /// Takes the keyboard's whole text, with the selection (start, end) and composing region
    /// in chars.
    #[cfg_attr(not(android_platform), allow(dead_code))]
    pub(crate) fn update_with_selection(
        &mut self,
        text: &str,
        selection: (usize, usize),
        compose: Option<(usize, usize)>,
    ) -> Vec<ImeEdit> {
        let byte_at =
            |index: usize| text.char_indices().nth(index).map_or(text.len(), |(byte, _)| byte);

        // Composed text that the app already has, such as a word whose composition an action
        // ended early or a word the keyboard composes again, stays committed.
        let compose = compose
            .map(|(start, end)| (byte_at(start.min(end)), byte_at(start.max(end))))
            .map(|(start, end)| {
                (start.max(common_prefix(&self.committed.text, text).min(end)), end)
            })
            .filter(|(start, end)| start < end);

        let (stable, preedit) = match compose {
            Some((start, end)) => {
                ([&text[..start], &text[end..]].concat(), Some((&text[start..end], start)))
            },
            None => (text.to_owned(), None),
        };

        let old = &self.committed;
        let changed = old.text != stable;
        let mut edits = Vec::new();
        if changed && self.preedit.take().is_some() {
            edits.push(ImeEdit::Preedit(String::new(), None));
        }

        let (cursor, anchor) = match changed {
            true => diff(old, &stable, &mut edits),
            false => (old.cursor, old.anchor),
        };

        // The app keeps its cursor where the preedit shows, or where the keyboard put it.
        let (to_cursor, to_anchor) = match preedit {
            Some((_, start)) => (start, start),
            None => (byte_at(selection.1), byte_at(selection.0)),
        };
        if (to_cursor, to_anchor) != (cursor, anchor) {
            edits.push(ImeEdit::Select { cursor: to_cursor, anchor: to_anchor });
        }

        match preedit {
            Some((preedit, start)) => {
                let at = byte_at(selection.1).clamp(start, start + preedit.len()) - start;
                edits.push(ImeEdit::Preedit(preedit.to_owned(), Some((at, at))));
                self.preedit = Some((preedit.to_owned(), start));
            },
            None => {
                if self.preedit.take().is_some() {
                    edits.push(ImeEdit::Preedit(String::new(), None));
                }
            },
        }

        self.set_committed(Field { text: stable, cursor: to_cursor, anchor: to_anchor });
        self.text = text.to_owned();
        edits
    }

    /// Commits the preedit, for an action that ends the composition.
    #[cfg_attr(not(android_platform), allow(dead_code))]
    pub(crate) fn commit_preedit(&mut self) -> Vec<ImeEdit> {
        match self.preedit.take() {
            Some((preedit, start)) => {
                let cursor = start + preedit.len();
                let text = self.text.clone();
                self.set_committed(Field { text, cursor, anchor: cursor });
                vec![ImeEdit::Preedit(String::new(), None), ImeEdit::Commit(preedit)]
            },
            None => Vec::new(),
        }
    }

    /// The field as the app has it once it applied every edit sent so far.
    #[cfg_attr(not(ios_platform), allow(dead_code))]
    pub(crate) fn field(&self) -> &Field {
        &self.committed
    }

    /// Replaces bytes `start..end` of the app's field with `text`, and puts the cursor after it.
    #[cfg_attr(not(ios_platform), allow(dead_code))]
    pub(crate) fn replace(&mut self, start: usize, end: usize, text: &str) -> Vec<ImeEdit> {
        let old = &self.committed;
        let end = end.min(old.text.len());
        let start = start.min(end);
        let mut stable = old.text.clone();
        stable.replace_range(start..end, text);

        let mut edits = Vec::new();
        let caret = diff(old, &stable, &mut edits);
        let cursor = start + text.len();
        if caret != (cursor, cursor) {
            edits.push(ImeEdit::Select { cursor, anchor: cursor });
        }
        self.set_committed(Field { text: stable, cursor, anchor: cursor });
        self.unheard = true;
        edits
    }

    /// Moves the app's cursor and selection anchor.
    #[cfg_attr(not(ios_platform), allow(dead_code))]
    pub(crate) fn select(&mut self, cursor: usize, anchor: usize) -> Vec<ImeEdit> {
        let len = self.committed.text.len();
        let field = Field {
            text: self.committed.text.clone(),
            cursor: cursor.min(len),
            anchor: anchor.min(len),
        };
        if field == self.committed {
            return Vec::new();
        }
        let edits = vec![ImeEdit::Select { cursor: field.cursor, anchor: field.anchor }];
        self.set_committed(field);
        self.unheard = true;
        edits
    }

    /// Takes the app's field. Returns the text and the selection (start, end) in chars to
    /// give the keyboard when the app changed the field itself; `None` while the app only
    /// catches up with the keyboard.
    pub(crate) fn surrounding(&mut self, field: Field) -> Option<(String, (usize, usize))> {
        if field == self.committed {
            self.sent.clear();
            return None;
        }
        if let Some(seen) = self.sent.iter().position(|sent| *sent == field) {
            // A field that moves is reported in each frame, its text the same.
            self.sent.drain(..seen + usize::from(!self.unheard));
            return None;
        }

        let chars = |byte: usize| field.text[..byte.min(field.text.len())].chars().count();
        let selection =
            (chars(field.anchor.min(field.cursor)), chars(field.anchor.max(field.cursor)));
        self.text.clone_from(&field.text);
        self.preedit = None;
        self.sent.clear();
        self.committed = field;
        Some((self.text.clone(), selection))
    }

    /// The app has had its turn with every edit sent so far.
    #[cfg_attr(not(ios_platform), allow(dead_code))]
    pub(crate) fn heard(&mut self) {
        self.unheard = false;
    }

    /// Starts from an empty keyboard if the window cleared it `resets` times by now, and
    /// returns the edits still to send for that.
    #[cfg_attr(not(android_platform), allow(dead_code))]
    pub(crate) fn catch_up(&mut self, resets: usize) -> Vec<ImeEdit> {
        self.see_resets(resets);
        std::mem::take(&mut self.pending)
    }

    /// Starts from an empty keyboard if the window cleared it `resets` times by now.
    pub(crate) fn see_resets(&mut self, resets: usize) {
        if resets != self.resets {
            self.resets = resets;
            let hide = self.reset();
            self.pending.extend(hide);
        }
    }

    pub(crate) fn reset(&mut self) -> Vec<ImeEdit> {
        self.committed = Field::default();
        self.text.clear();
        self.sent.clear();
        match self.preedit.take() {
            Some(_) => vec![ImeEdit::Preedit(String::new(), None)],
            None => Vec::new(),
        }
    }

    /// Remembers the field the app reaches after the edits just sent, and the one before it,
    /// which the app may still report.
    fn set_committed(&mut self, field: Field) {
        if field != self.committed {
            let old = std::mem::replace(&mut self.committed, field);
            self.sent.push(old);
            // A slow app reports a recent field; older ones are of no use.
            if self.sent.len() > 64 {
                self.sent.remove(0);
            }
        }
    }
}

/// The text an iOS input method addresses: the field's text with the marked text in place of
/// its selection. Offsets in it are UTF-16 units, as UIKit counts them.
#[cfg_attr(not(ios_platform), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Document {
    pub text: String,
    /// The field's selection in bytes, which the marked text stands in for.
    low: usize,
    high: usize,
    /// The marked text's length in bytes.
    marked: usize,
}

#[cfg_attr(not(ios_platform), allow(dead_code))]
impl Document {
    pub(crate) fn new(field: &Field, marked: &str) -> Self {
        let low = field.cursor.min(field.anchor).min(field.text.len());
        let high = field.cursor.max(field.anchor).min(field.text.len());
        let text = match marked.is_empty() {
            true => field.text.clone(),
            false => [&field.text[..low], marked, &field.text[high..]].concat(),
        };
        let high = if marked.is_empty() { high } else { high.max(low) };
        Self { text, low, high, marked: marked.len() }
    }

    pub(crate) fn len16(&self) -> usize {
        utf16_len(&self.text)
    }

    /// The marked text's range, empty at the cursor when nothing is marked.
    pub(crate) fn marked16(&self) -> (usize, usize) {
        let start = utf16_len(&self.text[..self.low]);
        (start, start + utf16_len(&self.text[self.low..self.low + self.marked]))
    }

    /// The field's selection (low, high), with nothing marked.
    pub(crate) fn selection16(&self) -> (usize, usize) {
        (utf16_len(&self.text[..self.low]), utf16_len(&self.text[..self.high]))
    }

    pub(crate) fn slice16(&self, start: usize, end: usize) -> String {
        let (start, end) = (self.byte(start.min(end)), self.byte(start.max(end)));
        self.text[start..end].to_owned()
    }

    /// The byte in the field's text at a document offset; inside marked text, its start.
    pub(crate) fn field_byte(&self, offset: usize) -> usize {
        let byte = self.byte(offset);
        if self.marked == 0 || byte <= self.low {
            byte
        } else if byte >= self.low + self.marked {
            byte - self.marked + (self.high - self.low)
        } else {
            self.low
        }
    }

    /// The byte at a UTF-16 offset, on a char boundary.
    fn byte(&self, offset: usize) -> usize {
        let mut units = 0;
        for (byte, c) in self.text.char_indices() {
            if units >= offset {
                return byte;
            }
            units += c.len_utf16();
        }
        self.text.len()
    }
}

fn utf16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

/// Pushes the edits that turn the `old` field's text into `new`, relative to its cursor, and
/// returns the cursor and anchor they leave.
fn diff(old: &Field, new: &str, edits: &mut Vec<ImeEdit>) -> (usize, usize) {
    if old.text == new {
        return (old.cursor, old.anchor);
    }
    // The changed span always takes in the cursor, so the edit is relative to it.
    let low = old.cursor.min(old.anchor).min(old.text.len());
    let high = old.cursor.max(old.anchor).min(old.text.len());
    let start = common_prefix(&old.text, new).min(low);
    let suffix = common_suffix(&old.text[start..], &new[start..]).min(old.text.len() - high);
    let removed_end = old.text.len() - suffix;
    let inserted = &new[start..new.len() - suffix];

    if old.cursor != old.anchor {
        edits.push(ImeEdit::Select { cursor: low, anchor: low });
    }
    if removed_end > start {
        edits.push(ImeEdit::Delete { before: low - start, after: removed_end - low });
    }
    if !inserted.is_empty() {
        edits.push(ImeEdit::Commit(inserted.to_owned()));
    }
    let cursor = start + inserted.len();
    (cursor, cursor)
}

/// The length in bytes of the longest common prefix, on a char boundary of both.
fn common_prefix(a: &str, b: &str) -> usize {
    a.char_indices()
        .zip(b.chars())
        .find(|((_, a), b)| a != b)
        .map_or_else(|| a.len().min(b.len()), |((byte, _), _)| byte)
}

/// The length in bytes of the longest common suffix, on a char boundary of both.
fn common_suffix(a: &str, b: &str) -> usize {
    a.chars()
        .rev()
        .zip(b.chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(a, _)| a.len_utf8())
        .sum()
}

#[cfg(test)]
mod tests {
    use super::ImeEdit::{Commit, Delete, Preedit, Select};
    use super::*;

    fn commit(text: &str) -> ImeEdit {
        Commit(text.to_owned())
    }

    fn preedit(text: &str, cursor: usize) -> ImeEdit {
        Preedit(text.to_owned(), Some((cursor, cursor)))
    }

    fn hide() -> ImeEdit {
        Preedit(String::new(), None)
    }

    #[allow(non_upper_case_globals)]
    const Backspace: ImeEdit = Delete { before: 1, after: 0 };

    /// What the app's text field ends up with: edits at its cursor, and the preedit shown.
    fn apply(field: &mut String, shown: &mut String, edits: &[ImeEdit]) {
        let mut cursor = field.len();
        apply_at(field, &mut cursor, shown, edits);
    }

    fn apply_at(field: &mut String, cursor: &mut usize, shown: &mut String, edits: &[ImeEdit]) {
        for edit in edits {
            match edit {
                Delete { before, after } => {
                    field.replace_range(*cursor - before..*cursor + after, "");
                    *cursor -= before;
                },
                Commit(text) => {
                    field.insert_str(*cursor, text);
                    *cursor += text.len();
                },
                Preedit(text, _) => shown.clone_from(text),
                Select { cursor: to, .. } => *cursor = *to,
            }
        }
    }

    #[test]
    fn composition_shows_as_preedit_and_commits_once() {
        let mut ime = ImeText::default();
        assert_eq!(ime.update("h", 1, Some((0, 1))), [preedit("h", 1)]);
        assert_eq!(ime.update("he", 2, Some((0, 2))), [preedit("he", 2)]);
        assert_eq!(ime.update("he ", 3, None), [hide(), commit("he ")]);
        assert_eq!(ime.update("he w", 4, Some((3, 4))), [preedit("w", 1)]);
        assert_eq!(ime.update("he wo ", 6, None), [hide(), commit("wo ")]);
    }

    /// GameTextInput puts each key's character in a composing region that covers the whole
    /// text, and the keyboard may end the composition at any key. Nothing is cleared from the
    /// app's side, so every character arrives once, however the updates are batched.
    #[test]
    fn keys_typed_while_the_keyboard_ends_compositions_all_arrive() {
        let typed = "from a phone";
        for batch in 1..=4 {
            for finish_every in 1..=3 {
                let mut ime = ImeText::default();
                let (mut field, mut shown) = (String::new(), String::new());
                let mut text = String::new();
                let mut compose_start = 0;
                for (i, c) in typed.chars().enumerate() {
                    text.push(c);
                    let len = text.chars().count();
                    let finished = (i + 1) % finish_every == 0;
                    if finished {
                        compose_start = len;
                    }
                    // Updates that land between two reads of the state are never seen.
                    if (i + 1) % batch == 0 || i + 1 == typed.chars().count() {
                        let compose = (!finished).then_some((compose_start, len));
                        apply(&mut field, &mut shown, &ime.update(&text, len, compose));
                    }
                }
                apply(&mut field, &mut shown, &ime.update(&text, text.len(), None));
                assert_eq!((field.as_str(), shown.as_str()), (typed, ""), "batch {batch}");
            }
        }
    }

    #[test]
    fn removed_text_is_deleted_before_the_cursor() {
        let mut ime = ImeText::default();
        assert_eq!(ime.update("type", 4, None), [commit("type")]);
        assert_eq!(ime.update("ty", 2, None), [Delete { before: 2, after: 0 }]);
        assert_eq!(ime.update("tyd", 3, None), [commit("d")]);
    }

    #[test]
    fn a_correction_replaces_only_what_changed() {
        let mut ime = ImeText::default();
        assert_eq!(ime.update("cta", 3, Some((0, 3))), [preedit("cta", 3)]);
        assert_eq!(ime.update("cat ", 4, None), [hide(), commit("cat ")]);
        // The keyboard takes the word back to compose it again, then corrects it.
        assert_eq!(ime.update("cat", 3, Some((0, 3))), [Backspace]);
        assert_eq!(ime.update("cats", 4, Some((0, 4))), [preedit("s", 1)]);
        assert_eq!(ime.update("cuts", 4, Some((0, 4))), [
            hide(),
            Delete { before: 2, after: 0 },
            preedit("uts", 3)
        ]);
        assert_eq!(ime.update("cuts ", 5, None), [hide(), commit("uts ")]);
    }

    #[test]
    fn an_action_commits_the_preedit_once() {
        let mut ime = ImeText::default();
        let (mut field, mut shown) = (String::new(), String::new());
        apply(&mut field, &mut shown, &ime.update("send", 4, Some((0, 4))));
        assert_eq!(ime.commit_preedit(), [hide(), commit("send")]);
        field.push_str("send");
        assert!(ime.commit_preedit().is_empty());
        // The keyboard still composes the word, then ends the composition.
        assert!(ime.update("send", 4, Some((0, 4))).is_empty());
        assert!(ime.update("send", 4, None).is_empty());
        assert_eq!(ime.update("sends", 5, Some((0, 5))), [preedit("s", 1)]);
    }

    #[test]
    fn reset_starts_from_an_empty_keyboard() {
        let mut ime = ImeText::default();
        ime.update("old", 3, Some((0, 3)));
        assert_eq!(ime.reset(), [hide()]);
        assert_eq!(ime.update("n", 1, None), [commit("n")]);
    }

    #[test]
    fn positions_count_chars_not_bytes() {
        let mut ime = ImeText::default();
        assert_eq!(ime.update("é", 1, None), [commit("é")]);
        assert_eq!(ime.update("éça", 3, Some((1, 3))), [preedit("ça", 3)]);
        assert_eq!(ime.update("é", 1, None), [hide()]);
        assert_eq!(ime.update("", 0, None), [Delete { before: 2, after: 0 }]);
    }

    fn field(text: &str, cursor: usize) -> Field {
        Field { text: text.to_owned(), cursor, anchor: cursor }
    }

    /// Gboard corrects the word before the cursor by deleting it and committing another.
    #[test]
    fn an_autocorrection_replaces_the_word_before_the_cursor() {
        let mut ime = ImeText::default();
        let (mut text, mut cursor, mut shown) = (String::new(), 0, String::new());
        let mut step = |ime: &mut ImeText, keyboard: &str, at: usize, compose| {
            let edits = ime.update(keyboard, at, compose);
            apply_at(&mut text, &mut cursor, &mut shown, &edits);
            (text.clone(), cursor)
        };
        step(&mut ime, "I saw teh", 9, Some((6, 9)));
        assert_eq!(step(&mut ime, "I saw the ", 10, None), ("I saw the ".to_owned(), 10));
        assert!(ime.surrounding(field("I saw the ", 10)).is_none());
    }

    /// A field with text, edited in its middle: the edit lands where the keyboard made it.
    #[test]
    fn edits_land_at_the_cursor_in_the_app_text() {
        let mut ime = ImeText::default();
        assert_eq!(ime.surrounding(field("hello world", 5)), Some(("hello world".into(), (5, 5))));
        let (mut text, mut cursor, mut shown) = ("hello world".to_owned(), 5, String::new());
        apply_at(&mut text, &mut cursor, &mut shown, &ime.update("hello, world", 6, None));
        assert_eq!((text.as_str(), cursor), ("hello, world", 6));
        // The keyboard corrects "hello" with the cursor after the comma.
        let edits = ime.update("Hello, world", 6, None);
        apply_at(&mut text, &mut cursor, &mut shown, &edits);
        assert_eq!((text.as_str(), cursor), ("Hello, world", 6));
        assert_eq!(edits, [Delete { before: 6, after: 0 }, commit("Hello,")]);
    }

    #[test]
    fn the_keyboard_moves_the_cursor_and_selection() {
        let mut ime = ImeText::default();
        ime.surrounding(field("abc def", 7));
        assert_eq!(ime.update_with_selection("abc def", (2, 2), None), [Select {
            cursor: 2,
            anchor: 2
        }]);
        assert_eq!(ime.update_with_selection("abc def", (0, 3), None), [Select {
            cursor: 3,
            anchor: 0
        }]);
        // Typing over a selection replaces it.
        let (mut text, mut cursor, mut shown) = ("abc def".to_owned(), 3, String::new());
        let edits = ime.update_with_selection("x def", (1, 1), None);
        assert_eq!(edits[0], Select { cursor: 0, anchor: 0 });
        apply_at(&mut text, &mut cursor, &mut shown, &edits);
        assert_eq!((text.as_str(), cursor), ("x def", 1));
    }

    /// The app reports older text while it applies the edits; only its own changes, such as
    /// clearing a sent message, go to the keyboard.
    #[test]
    fn only_text_the_app_changed_goes_to_the_keyboard() {
        let mut ime = ImeText::default();
        ime.update("a", 1, None);
        ime.update("ab", 2, None);
        ime.update("abc", 3, None);
        assert_eq!(ime.surrounding(field("a", 1)), None);
        assert_eq!(ime.surrounding(field("abc", 3)), None);
        assert_eq!(ime.surrounding(field("", 0)), Some((String::new(), (0, 0))));
        assert_eq!(ime.update("n", 1, None), [commit("n")]);
    }

    /// The keyboard types and deletes, the app draws with what it has so far, and the app has its
    /// turn with the edits, in every order.
    #[test]
    fn a_late_report_never_takes_a_letter_back() {
        const STEPS: u32 = 9;
        for order in 0..4_u32.pow(STEPS) {
            let mut ime = ImeText::new();
            let mut app = Field::default();
            let mut letters = "Heyhello".chars();
            for step in 0..STEPS {
                let typed = ime.field().clone();
                match order / 4_u32.pow(step) % 4 {
                    0 => {
                        let letter = letters.next().unwrap_or('o').to_string();
                        drop(ime.replace(typed.cursor, typed.cursor, &letter));
                    },
                    1 => drop(ime.replace(typed.cursor.saturating_sub(1), typed.cursor, "")),
                    2 => {
                        assert_eq!(ime.surrounding(app.clone()), None, "order {order}");
                        assert_eq!(*ime.field(), typed, "order {order}");
                    },
                    _ => {
                        app = typed;
                        ime.heard();
                    },
                }
            }
        }
    }

    #[test]
    fn text_the_app_took_back_reaches_the_keyboard_after_its_turn() {
        let mut ime = ImeText::new();
        drop(ime.replace(0, 0, "x"));
        assert_eq!(ime.surrounding(Field::default()), None);
        assert_eq!(ime.surrounding(Field::default()), None);
        ime.heard();
        assert_eq!(ime.surrounding(Field::default()), None);
        assert_eq!(ime.surrounding(Field::default()), Some((String::new(), (0, 0))));
    }

    #[test]
    fn a_clear_before_the_app_text_starts_the_keyboard_over() {
        let mut ime = ImeText::default();
        ime.update("abc", 3, None);
        ime.see_resets(1);
        assert_eq!(ime.surrounding(field("abc", 3)), Some(("abc".into(), (3, 3))));
        assert_eq!(ime.update("abcd", 4, None), [commit("d")]);
    }

    #[test]
    fn a_document_counts_utf16_and_maps_back_to_the_field() {
        let field = Field { text: "naïve 😀 cat".into(), cursor: 13, anchor: 13 };
        let plain = Document::new(&field, "");
        assert_eq!(plain.len16(), 12);
        assert_eq!(plain.slice16(6, 8), "😀");
        assert_eq!(plain.field_byte(9), 12);
        assert_eq!(plain.selection16(), (10, 10));

        let field = Field { text: "I am here".into(), cursor: 5, anchor: 9 };
        let marked = Document::new(&field, "にほん");
        assert_eq!(marked.text, "I am にほん");
        assert_eq!(marked.marked16(), (5, 8));
        assert_eq!(marked.field_byte(2), 2);
        assert_eq!(marked.field_byte(6), 5);
        assert_eq!(marked.field_byte(8), 9);
    }

    #[test]
    fn a_replacement_away_from_the_cursor_keeps_the_text_right() {
        let mut ime = ImeText::default();
        ime.surrounding(field("teh cat sat", 11));
        let (mut text, mut cursor, mut shown) = ("teh cat sat".to_owned(), 11, String::new());
        let edits = ime.replace(0, 3, "the");
        apply_at(&mut text, &mut cursor, &mut shown, &edits);
        assert_eq!((text.as_str(), cursor), ("the cat sat", 3));
        assert_eq!(ime.field(), &field("the cat sat", 3));
        assert_eq!(ime.select(11, 4), [Select { cursor: 11, anchor: 4 }]);
    }
}
