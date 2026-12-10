//! Undo/redo history of an editable text.
//!
//! [`AttachedTextMut`](crate::attached::AttachedTextMut) records every edit it
//! makes as the change that reverts it, so a step costs memory in proportion to
//! the text it changed, never to the whole text. Callers only say how the next
//! edit groups with the previous ones, through [`UndoHistory::begin`].

use crate::attached::AttachedText;

/// How the next edit joins the undo history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UndoGroup {
    /// A step of its own, holding every edit until the next `begin`.
    Own,
    /// Typing that continues where the last typed text ended. Each word is a
    /// step of its own.
    Typing,
    /// Deleting single characters next to the last deletion.
    Deleting,
    /// Every edit of one vim insert session that touches the last one.
    Session,
}

/// Replace `len` bytes at `at` with `text`.
#[derive(Clone, Debug)]
pub(crate) struct Change {
    pub(crate) at: usize,
    pub(crate) len: usize,
    pub(crate) text: AttachedText,
}

#[derive(Clone, Debug)]
struct Step {
    group: UndoGroup,
    /// Where the cursor was before the step.
    cursor: usize,
    /// The changes that revert the step, in the order they were recorded.
    changes: Vec<Change>,
}

#[derive(Clone)]
pub struct UndoHistory {
    undo: Vec<Step>,
    redo: Vec<Step>,
    /// Most undo steps kept. Zero keeps none and records nothing.
    limit: usize,
    /// The group and cursor that the next recorded edit starts from.
    pending: Option<(UndoGroup, usize)>,
    /// Whether edits still join the last undo step.
    open: bool,
}

impl Default for UndoHistory {
    fn default() -> Self {
        Self::new(Self::DEFAULT_LIMIT)
    }
}

impl UndoHistory {
    /// Undo steps a history keeps unless told otherwise.
    pub const DEFAULT_LIMIT: usize = 100;

    /// A history keeping at most `limit` undo steps.
    pub fn new(limit: usize) -> Self {
        Self {
            undo: Vec::new(),
            redo: Vec::new(),
            limit,
            pending: None,
            open: false,
        }
    }

    /// Move the history out, leaving an empty one with the same limit.
    pub fn take(&mut self) -> Self {
        std::mem::replace(self, Self::new(self.limit))
    }

    /// Whether edits are recorded at all.
    pub fn records(&self) -> bool {
        self.limit > 0
    }

    /// Group the next edit, made with the cursor at `cursor`, as `group`.
    pub fn begin(&mut self, group: UndoGroup, cursor: usize) {
        self.pending = Some((group, cursor));
    }

    /// End the open step, so the next edit starts a new one.
    pub fn end_step(&mut self) {
        self.open = false;
        self.pending = None;
    }

    /// Record that `source[at..at + new_len]`, which was `old`, changed.
    pub(crate) fn record(&mut self, at: usize, old: AttachedText, new_len: usize, source: &str) {
        if !self.records() {
            return;
        }
        self.redo.clear();
        let revert = Change {
            at,
            len: new_len,
            text: old,
        };
        let starts_step = match self.pending.take() {
            Some((group, cursor)) => {
                let joins = self.open
                    && self.undo.last().is_some_and(|step| {
                        step.group == group && continues(step, &revert, source)
                    });
                (!joins).then_some((group, cursor))
            }
            // An edit nobody grouped joins only a step that holds every edit.
            None => {
                let joins = self.open
                    && self.undo.last().is_some_and(|step| {
                        matches!(step.group, UndoGroup::Own | UndoGroup::Session)
                    });
                (!joins).then_some((UndoGroup::Own, at))
            }
        };
        if let Some((group, cursor)) = starts_step {
            self.undo.push(Step {
                group,
                cursor,
                changes: Vec::new(),
            });
            self.open = true;
            if self.undo.len() > self.limit {
                self.undo.remove(0);
            }
        }
        if let Some(step) = self.undo.last_mut() {
            push_change(&mut step.changes, revert);
        }
    }

    /// Pop the last step to revert. Returns its changes, last first, and the
    /// cursor before it.
    pub(crate) fn take_undo(&mut self) -> Option<(Vec<Change>, usize, UndoGroup)> {
        self.end_step();
        let step = self.undo.pop()?;
        Some((step.changes, step.cursor, step.group))
    }

    /// Pop the last undone step to apply again.
    pub(crate) fn take_redo(&mut self) -> Option<(Vec<Change>, usize, UndoGroup)> {
        self.end_step();
        let step = self.redo.pop()?;
        Some((step.changes, step.cursor, step.group))
    }

    pub(crate) fn push_undo(&mut self, changes: Vec<Change>, cursor: usize, group: UndoGroup) {
        self.undo.push(Step {
            group,
            cursor,
            changes,
        });
    }

    pub(crate) fn push_redo(&mut self, changes: Vec<Change>, cursor: usize, group: UndoGroup) {
        self.redo.push(Step {
            group,
            cursor,
            changes,
        });
    }

    /// Number of undo steps.
    pub fn undo_len(&self) -> usize {
        self.undo.len()
    }

    /// Number of redo steps.
    pub fn redo_len(&self) -> usize {
        self.redo.len()
    }

    /// Bytes of text the history keeps to revert its steps.
    pub fn retained_bytes(&self) -> usize {
        self.undo
            .iter()
            .chain(&self.redo)
            .flat_map(|step| &step.changes)
            .map(|change| change.text.text().len())
            .sum()
    }

    /// Most undo steps kept.
    pub fn limit(&self) -> usize {
        self.limit
    }
}

/// Whether `next`, the revert of a new edit, continues the run of `step`.
fn continues(step: &Step, next: &Change, source: &str) -> bool {
    let Some(last) = step.changes.last() else {
        return false;
    };
    let inserted = next.text.is_empty() && next.len > 0;
    let deleted = next.len == 0 && !next.text.is_empty();
    match step.group {
        UndoGroup::Own => false,
        // Typed right where the last edit left off, and not a new word.
        UndoGroup::Typing => {
            let new_word = !source[next.at..next.at + next.len].starts_with(char::is_whitespace)
                && source[..next.at].ends_with(char::is_whitespace);
            inserted && next.at == last.at + last.len && !new_word
        }
        // Deleted right before or right after the last deletion.
        UndoGroup::Deleting => {
            deleted
                && last.len == 0
                && (next.at + next.text.text().len() == last.at || next.at == last.at)
        }
        // Touches the text the last edit left.
        UndoGroup::Session => {
            next.at <= last.at + last.len && next.at + next.text.text().len() >= last.at
        }
    }
}

/// Append `next` to `changes`, merging it into the last change when both
/// insert or both delete next to each other, so a run of typing or deleting
/// keeps one change.
fn push_change(changes: &mut Vec<Change>, next: Change) {
    if let Some(last) = changes.last_mut() {
        if last.text.is_empty() && next.text.is_empty() && next.at == last.at + last.len {
            last.len += next.len;
            return;
        }
        if last.len == 0 && next.len == 0 {
            if next.at + next.text.text().len() == last.at {
                let mut text = next.text;
                text.push(&last.text);
                *last = Change { text, ..next };
                return;
            }
            if next.at == last.at {
                last.text.push(&next.text);
                return;
            }
        }
    }
    changes.push(next);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attached::AttachedTextMut;
    use crate::attachment::{Attachment, ATTACHMENT_MARKER};

    struct Doc {
        source: String,
        attachments: Vec<Attachment>,
        history: UndoHistory,
    }

    impl Doc {
        fn new(source: &str, limit: usize) -> Self {
            Self {
                source: source.into(),
                attachments: Vec::new(),
                history: UndoHistory::new(limit),
            }
        }

        fn text(&mut self) -> AttachedTextMut<'_> {
            AttachedTextMut::with_history(
                &mut self.source,
                &mut self.attachments,
                &mut self.history,
            )
        }

        fn begin(&mut self, group: UndoGroup, cursor: usize) {
            self.history.begin(group, cursor);
        }
    }

    #[test]
    fn undo_and_redo_bring_back_attachments() {
        let mut doc = Doc::new("", 10);
        let image = Attachment::image("a.png".into(), "data:a".into());
        doc.begin(UndoGroup::Own, 0);
        doc.text().insert_str(0, "see ");
        doc.text().insert_marker(4, image.clone());
        let full = doc.source.clone();

        doc.begin(UndoGroup::Own, full.len());
        doc.text().replace_range(0..full.len(), "");
        assert!(doc.attachments.is_empty());

        assert_eq!(doc.text().undo(), Some(full.len()));
        assert_eq!(doc.source, format!("see {ATTACHMENT_MARKER}"));
        assert_eq!(doc.attachments, vec![image]);
        assert_eq!(doc.text().redo(), Some(0));
        assert!(doc.attachments.is_empty());
        assert_eq!(doc.text().undo(), Some(full.len()));
        assert_eq!(doc.text().undo(), Some(0));
        assert_eq!(doc.source, "");
        assert_eq!(doc.text().undo(), None);
    }

    #[test]
    fn keeps_at_most_limit_steps() {
        let mut doc = Doc::new("", 2);
        for (i, c) in "abc".chars().enumerate() {
            doc.begin(UndoGroup::Own, i);
            doc.text().insert(i, c);
        }
        assert_eq!(doc.history.undo_len(), 2);
        doc.text().undo();
        doc.text().undo();
        assert_eq!(doc.source, "a");
        assert_eq!(doc.text().undo(), None);
    }

    #[test]
    fn a_zero_limit_records_nothing() {
        let mut doc = Doc::new("abc", 0);
        doc.begin(UndoGroup::Own, 0);
        doc.text().replace_range(0..3, "");
        assert_eq!(doc.history.undo_len(), 0);
        assert_eq!(doc.text().undo(), None);
    }

    #[test]
    fn a_step_keeps_only_the_text_it_changed() {
        let big = "x".repeat(1 << 20);
        let mut doc = Doc::new(&big, 10);
        for at in [10, 11, 12] {
            doc.begin(UndoGroup::Typing, at);
            doc.text().insert(at, 'y');
        }
        for at in [500, 499] {
            doc.begin(UndoGroup::Deleting, at);
            doc.text().replace_range(at - 1..at, "");
        }
        assert_eq!(doc.history.undo_len(), 2);
        assert_eq!(doc.history.retained_bytes(), 2);
        doc.text().undo();
        doc.text().undo();
        assert_eq!(doc.source, big);
    }

    #[test]
    fn an_edit_nobody_grouped_never_joins_a_typing_run() {
        let mut doc = Doc::new("", 10);
        doc.begin(UndoGroup::Typing, 0);
        doc.text().insert_str(0, "ab");
        doc.text().insert_str(2, "c");
        assert_eq!(doc.history.undo_len(), 2);
        doc.text().undo();
        assert_eq!(doc.source, "ab");
    }
}
