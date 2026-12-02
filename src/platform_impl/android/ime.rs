//! Turns the soft keyboard's text into IME edits.
//!
//! The keyboard edits its own copy of the text and reports the whole copy after each change.
//! Clearing that copy from the app's thread races with keys the keyboard is still taking, and
//! loses them, so the copy is diffed against what the app already has instead.

/// An edit for the app, in the order given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ImeEdit {
    /// Delete the character before the cursor.
    Backspace,
    Commit(String),
    /// The text being composed and the cursor in it, in bytes; empty to hide it.
    Preedit(String, Option<(usize, usize)>),
}

#[derive(Debug, Default)]
pub(crate) struct ImeText {
    /// The keyboard's text that the app has as commits, in the keyboard's order.
    committed: String,
    /// The keyboard's whole text from the last update.
    text: String,
    /// The preedit the app is showing.
    preedit: Option<String>,
}

impl ImeText {
    /// Takes the keyboard's whole text, with the selection end and composing region in chars.
    pub(crate) fn update(
        &mut self,
        text: &str,
        selection_end: usize,
        compose: Option<(usize, usize)>,
    ) -> Vec<ImeEdit> {
        let byte_at =
            |index: usize| text.char_indices().nth(index).map_or(text.len(), |(byte, _)| byte);

        // Composed text that the app already has, such as a word whose composition an action
        // ended early or a word the keyboard composes again, stays committed.
        let compose = compose
            .map(|(start, end)| (byte_at(start.min(end)), byte_at(start.max(end))))
            .map(|(start, end)| (start.max(common_prefix(&self.committed, text).min(end)), end))
            .filter(|(start, end)| start < end);

        let (stable, preedit) = match compose {
            Some((start, end)) => {
                ([&text[..start], &text[end..]].concat(), Some((&text[start..end], start)))
            },
            None => (text.to_owned(), None),
        };

        let common = common_prefix(&self.committed, &stable);
        let removed = self.committed[common..].chars().count();
        let added = &stable[common..];

        let mut edits = Vec::new();
        if (removed > 0 || !added.is_empty()) && self.preedit.take().is_some() {
            edits.push(ImeEdit::Preedit(String::new(), None));
        }
        edits.extend((0..removed).map(|_| ImeEdit::Backspace));
        if !added.is_empty() {
            edits.push(ImeEdit::Commit(added.to_owned()));
        }

        match preedit {
            Some((preedit, start)) => {
                let cursor = byte_at(selection_end).clamp(start, start + preedit.len()) - start;
                edits.push(ImeEdit::Preedit(preedit.to_owned(), Some((cursor, cursor))));
                self.preedit = Some(preedit.to_owned());
            },
            None => {
                if self.preedit.take().is_some() {
                    edits.push(ImeEdit::Preedit(String::new(), None));
                }
            },
        }

        self.committed = stable;
        self.text = text.to_owned();
        edits
    }

    /// Commits the preedit, for an action key that ends the input before the keyboard does.
    pub(crate) fn commit_preedit(&mut self) -> Vec<ImeEdit> {
        match self.preedit.take() {
            Some(preedit) => {
                self.committed.clone_from(&self.text);
                vec![ImeEdit::Preedit(String::new(), None), ImeEdit::Commit(preedit)]
            },
            None => Vec::new(),
        }
    }

    /// Forgets the keyboard's text, once the keyboard's copy is cleared.
    pub(crate) fn reset(&mut self) -> Vec<ImeEdit> {
        self.committed.clear();
        self.text.clear();
        match self.preedit.take() {
            Some(_) => vec![ImeEdit::Preedit(String::new(), None)],
            None => Vec::new(),
        }
    }
}

/// The length in bytes of the longest common prefix, on a char boundary of both.
fn common_prefix(a: &str, b: &str) -> usize {
    a.char_indices()
        .zip(b.chars())
        .find(|((_, a), b)| a != b)
        .map_or_else(|| a.len().min(b.len()), |((byte, _), _)| byte)
}

#[cfg(test)]
mod tests {
    use super::ImeEdit::{Backspace, Commit, Preedit};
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

    /// What the app's text field ends up with: commits, Backspaces and the preedit shown.
    fn apply(field: &mut String, shown: &mut String, edits: &[ImeEdit]) {
        for edit in edits {
            match edit {
                Backspace => {
                    field.pop();
                },
                Commit(text) => field.push_str(text),
                Preedit(text, _) => shown.clone_from(text),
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
    fn removed_text_becomes_backspaces() {
        let mut ime = ImeText::default();
        assert_eq!(ime.update("type", 4, None), [commit("type")]);
        assert_eq!(ime.update("ty", 2, None), [Backspace, Backspace]);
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
            Backspace,
            Backspace,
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
        assert_eq!(ime.update("", 0, None), [Backspace]);
    }
}
