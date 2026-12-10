//! Undo/redo history for the input buffer and vim motions.

use crate::attachment::Attachment;

#[derive(Clone)]
pub struct UndoEntry {
    pub buf: String,
    pub cpos: usize,
    pub attachments: Vec<Attachment>,
}

impl UndoEntry {
    pub fn snapshot(buf: &str, cpos: usize, attachments: &[Attachment]) -> Self {
        Self {
            buf: buf.to_string(),
            cpos,
            attachments: attachments.to_vec(),
        }
    }

    /// Whether restoring this entry would leave `other`'s text as it is.
    fn same_text(&self, other: &UndoEntry) -> bool {
        self.buf == other.buf
            && self.attachments.len() == other.attachments.len()
            && self
                .attachments
                .iter()
                .zip(&other.attachments)
                .all(|(a, b)| a.content_key() == b.content_key())
    }
}

/// A run of small edits that share one undo step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditRun {
    /// Typing characters outside a vim insert session.
    Typing,
    /// Deleting single characters outside a vim insert session.
    Deleting,
    /// Every edit of one vim insert session.
    Insert,
}

#[derive(Clone, Copy, Debug)]
struct OpenRun {
    run: EditRun,
    /// Cursor and text length where the run's last edit left the text, once
    /// settled. A run continues only from there, so moving the cursor or any
    /// other change ends it.
    end: Option<(usize, usize)>,
}

pub struct UndoHistory {
    undo: Vec<UndoEntry>,
    redo: Vec<UndoEntry>,
    cap: Option<usize>,
    open: Option<OpenRun>,
}

impl Default for UndoHistory {
    fn default() -> Self {
        Self::new(None)
    }
}

impl Clone for UndoHistory {
    fn clone(&self) -> Self {
        Self {
            undo: self.undo.clone(),
            redo: self.redo.clone(),
            cap: self.cap,
            open: self.open,
        }
    }
}

impl UndoHistory {
    pub fn new(cap: Option<usize>) -> Self {
        Self {
            undo: Vec::new(),
            redo: Vec::new(),
            cap,
            open: None,
        }
    }

    /// Move the history out, leaving an empty one with the same cap.
    pub fn take(&mut self) -> Self {
        std::mem::replace(self, Self::new(self.cap))
    }

    /// Push a snapshot as an undo step of its own, clearing redo.
    pub fn save(&mut self, entry: UndoEntry) {
        self.open = None;
        self.push(entry);
    }

    /// Whether an edit of `run` made at `cpos` in text of length `len`
    /// continues the open run, and so belongs to its undo step.
    pub fn continues_run(&self, run: EditRun, cpos: usize, len: usize) -> bool {
        self.open
            .is_some_and(|o| o.run == run && o.end.is_none_or(|end| end == (cpos, len)))
    }

    /// Push a snapshot that starts a new undo step for a run of `run` edits.
    pub fn save_in_run(&mut self, run: EditRun, entry: UndoEntry) {
        self.push(entry);
        self.continue_run(run);
    }

    /// Let edits of `run` join the most recent undo step.
    pub fn continue_run(&mut self, run: EditRun) {
        self.open = Some(OpenRun { run, end: None });
    }

    /// End the open run, so the next edit starts a new undo step.
    pub fn end_run(&mut self) {
        self.open = None;
    }

    /// Note where the open run's latest edits left the text. Call once the
    /// edits of an input event are done.
    pub fn settle_run(&mut self, cpos: usize, len: usize) {
        if let Some(open) = &mut self.open {
            open.end.get_or_insert((cpos, len));
        }
    }

    fn push(&mut self, entry: UndoEntry) {
        self.redo.clear();
        self.undo.push(entry);
        if let Some(cap) = self.cap {
            while self.undo.len() > cap {
                self.undo.remove(0);
            }
        }
    }

    /// Pop the most recent snapshot that changes the text onto redo, return
    /// it. Snapshots of edits that changed nothing are dropped on the way.
    pub fn undo(&mut self, current: UndoEntry) -> Option<UndoEntry> {
        self.open = None;
        while self.undo.last().is_some_and(|e| e.same_text(&current)) {
            self.undo.pop();
        }
        let entry = self.undo.pop()?;
        self.redo.push(current);
        Some(entry)
    }

    /// Pop the most recent redo onto undo, return it.
    pub fn redo(&mut self, current: UndoEntry) -> Option<UndoEntry> {
        self.open = None;
        let entry = self.redo.pop()?;
        self.undo.push(current);
        Some(entry)
    }

    /// Read-only iterator over saved undo snapshots, oldest first.
    pub fn iter_undo(&self) -> impl Iterator<Item = &UndoEntry> {
        self.undo.iter()
    }

    /// Read-only iterator over saved redo snapshots, oldest first.
    pub fn iter_redo(&self) -> impl Iterator<Item = &UndoEntry> {
        self.redo.iter()
    }

    /// Number of saved undo snapshots. Used by invariant checks to assert
    /// the cap is honored.
    pub fn undo_len(&self) -> usize {
        self.undo.len()
    }

    /// Number of saved redo snapshots.
    pub fn redo_len(&self) -> usize {
        self.redo.len()
    }

    /// Configured cap, if any. `None` means unbounded.
    pub fn cap(&self) -> Option<usize> {
        self.cap
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(s: &str) -> UndoEntry {
        UndoEntry::snapshot(s, s.len(), &[])
    }

    #[test]
    fn empty_history_returns_none_for_undo_and_redo() {
        let mut h = UndoHistory::default();
        assert!(h.undo(entry("current")).is_none());
        assert!(h.redo(entry("current")).is_none());
    }

    #[test]
    fn undo_pops_most_recent_save_lifo() {
        let mut h = UndoHistory::default();
        h.save(entry("A"));
        h.save(entry("B"));
        let popped = h.undo(entry("C")).expect("undo yields B");
        assert_eq!(popped.buf, "B");
        let popped = h.undo(entry("B")).expect("undo yields A");
        assert_eq!(popped.buf, "A");
        assert!(h.undo(entry("A")).is_none(), "stack now empty");
    }

    #[test]
    fn undo_routes_current_to_redo_for_recovery() {
        let mut h = UndoHistory::default();
        h.save(entry("A"));
        let _ = h.undo(entry("CURRENT"));
        // After undo, redo should yield the previous current.
        let restored = h.redo(entry("A")).expect("redo yields CURRENT");
        assert_eq!(restored.buf, "CURRENT");
    }

    #[test]
    fn save_after_undo_clears_redo_stack() {
        let mut h = UndoHistory::default();
        h.save(entry("A"));
        let _ = h.undo(entry("B"));
        // Redo stack has [B]. A new save must discard it.
        h.save(entry("C"));
        assert!(h.redo(entry("X")).is_none());
    }

    #[test]
    fn cap_evicts_oldest_entry_when_exceeded() {
        let mut h = UndoHistory::new(Some(2));
        h.save(entry("A"));
        h.save(entry("B"));
        h.save(entry("C")); // A should be evicted, stack is now [B, C]
        assert_eq!(h.undo(entry("D")).unwrap().buf, "C");
        assert_eq!(h.undo(entry("C")).unwrap().buf, "B");
        assert!(h.undo(entry("B")).is_none(), "A was evicted");
    }

    fn record(h: &mut UndoHistory, run: EditRun, cpos: usize, text: &str) {
        if h.continues_run(run, cpos, text.len()) {
            h.continue_run(run);
        } else {
            h.save_in_run(run, entry(text));
        }
    }

    fn type_at(h: &mut UndoHistory, run: EditRun, text: &mut String, c: char) {
        record(h, run, text.len(), text);
        text.push(c);
        h.settle_run(text.len(), text.len());
    }

    #[test]
    fn edits_that_continue_a_run_share_one_step() {
        let mut h = UndoHistory::default();
        let mut text = String::new();
        for c in "abc".chars() {
            type_at(&mut h, EditRun::Typing, &mut text, c);
        }
        assert_eq!(h.undo_len(), 1);
        assert_eq!(h.undo(entry(&text)).unwrap().buf, "");
    }

    #[test]
    fn a_new_kind_of_edit_or_a_moved_cursor_starts_a_new_step() {
        let mut h = UndoHistory::default();
        let mut text = String::from("ab");
        type_at(&mut h, EditRun::Typing, &mut text, 'c');
        record(&mut h, EditRun::Deleting, 3, &text);
        text.pop();
        h.settle_run(2, 2);
        assert_eq!(h.undo_len(), 2);

        record(&mut h, EditRun::Deleting, 0, &text);
        assert_eq!(h.undo_len(), 3);
    }

    #[test]
    fn ending_a_run_or_saving_a_step_starts_a_new_step() {
        let mut h = UndoHistory::default();
        let mut text = String::new();
        type_at(&mut h, EditRun::Insert, &mut text, 'a');
        h.end_run();
        type_at(&mut h, EditRun::Insert, &mut text, 'b');
        h.save(entry(&text));
        type_at(&mut h, EditRun::Insert, &mut text, 'c');
        assert_eq!(h.undo_len(), 4);
    }

    #[test]
    fn a_continued_run_joins_the_step_saved_before_it() {
        let mut h = UndoHistory::default();
        h.save(entry("old"));
        h.continue_run(EditRun::Insert);
        h.settle_run(0, 0);
        assert!(h.continues_run(EditRun::Insert, 0, 0));
    }

    #[test]
    fn undo_skips_snapshots_that_change_nothing() {
        let mut h = UndoHistory::default();
        h.save(entry("A"));
        h.save(entry("B"));
        h.save(entry("B"));
        assert_eq!(h.undo(entry("B")).unwrap().buf, "A");
    }
}
