//! Source text paired with its attachments in lockstep.
//!
//! `AttachedTextMut` is a thin borrowing wrapper around
//! `(&mut String, &mut Vec<Attachment>)` that enforces a single
//! invariant on every mutation:
//!
//! ```text
//! source.matches(ATTACHMENT_MARKER).count() == attachments.len()
//! ```
//!
//! Every `\u{FFFC}` in `source` has a matching [`Attachment`] at the same
//! ordinal position. Callers cannot desync the two halves by accident
//! because there is no `&mut String` or `&mut Vec<_>` reachable from the
//! wrapper - only safe mutation methods. [`AttachedText`] is the owned form
//! the kill ring and registers carry.

use crate::attachment::{display_label, Attachment, ATTACHMENT_MARKER};
use crate::source_marks::SourceMarks;
use crate::text;
use crate::undo::{Change, UndoGroup, UndoHistory};
use core::ops::{Deref, Range};
use std::borrow::Cow;

/// Where `text` shows each of `labels`, which come without brackets. Each
/// takes the first `[label]` no earlier one took, with any grapheme the label
/// shares, or `None` when there is none left.
pub fn claim_labels<'a>(
    text: &str,
    labels: impl IntoIterator<Item = &'a str>,
) -> Vec<Option<Range<usize>>> {
    let mut claimed: Vec<Option<Range<usize>>> = Vec::new();
    for label in labels {
        let free = [display_label(label), format!("[{label}]")]
            .iter()
            .find_map(|label| {
                text.match_indices(label.as_str()).find_map(|(at, _)| {
                    let range = text::covering_grapheme_range(text, at..at + label.len());
                    let overlaps = claimed
                        .iter()
                        .flatten()
                        .any(|taken| range.start < taken.end && taken.start < range.end);
                    (!overlaps).then_some(range)
                })
            });
        claimed.push(free);
    }
    claimed
}

/// Owned text with its attachments, as cut, copied and pasted.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AttachedText {
    text: String,
    attachments: Vec<Attachment>,
}

impl AttachedText {
    /// Pair `text` with `attachments`, one per marker. Debug-asserts the pairing.
    pub fn new(text: String, attachments: Vec<Attachment>) -> Self {
        debug_assert_eq!(
            text.matches(ATTACHMENT_MARKER).count(),
            attachments.len(),
            "AttachedText: marker count ≠ attachments.len()"
        );
        Self { text, attachments }
    }

    /// `source[range]` with the attachments its markers stand for, where
    /// `attachments` pairs with every marker in `source`.
    pub fn slice_of(source: &str, attachments: &[Attachment], range: Range<usize>) -> Self {
        let start = text::snap(source, range.start);
        let end = text::snap(source, range.end).max(start);
        let text = source[start..end].to_string();
        let first = markers_in(source, attachments, 0..start);
        let count = markers_in(&text, attachments, 0..text.len());
        match attachments.get(first..first + count) {
            Some(attachments) => Self::new(text, attachments.to_vec()),
            None => {
                debug_assert!(false, "AttachedText::slice_of: markers without attachments");
                Self::plain(text)
            }
        }
    }

    /// Text without attachments. Stray markers are dropped.
    pub fn plain(text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            text: strip_markers(text),
            attachments: Vec::new(),
        }
    }

    /// The text, with one `ATTACHMENT_MARKER` per attachment.
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn attachments(&self) -> &[Attachment] {
        &self.attachments
    }

    /// The text and its attachments, still paired.
    pub fn into_parts(self) -> (String, Vec<Attachment>) {
        (self.text, self.attachments)
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// The text with the attachment markers removed.
    pub fn plain_text(&self) -> Cow<'_, str> {
        if self.attachments.is_empty() {
            Cow::Borrowed(&self.text)
        } else {
            Cow::Owned(self.text.replace(ATTACHMENT_MARKER, ""))
        }
    }

    /// The text with each attachment shown as its `[label]`.
    pub fn labelled(&self) -> Cow<'_, str> {
        if self.attachments.is_empty() {
            return Cow::Borrowed(&self.text);
        }
        let mut out = String::with_capacity(self.text.len());
        let mut attachments = self.attachments.iter();
        for ch in self.text.chars() {
            if ch != ATTACHMENT_MARKER {
                out.push(ch);
            } else if let Some(attachment) = attachments.next() {
                out.push_str(&attachment.display_label());
            }
        }
        Cow::Owned(out)
    }

    /// The inverse of [`labelled`](Self::labelled). Each of `attachments`
    /// takes the first free `[label]` of its own, wherever it is, and that
    /// label becomes its marker, together with any grapheme the label shares.
    /// Attachments with no label left come back unbound. Stray markers in
    /// `labelled` are dropped.
    pub fn from_labelled(labelled: &str, attachments: &[Attachment]) -> (Self, Vec<Attachment>) {
        let labelled = strip_markers(labelled.to_string());
        let mut claimed = Vec::new();
        let mut unbound = Vec::new();
        let ranges = claim_labels(&labelled, attachments.iter().map(Attachment::label));
        for (attachment, range) in attachments.iter().zip(ranges) {
            match range {
                Some(range) => claimed.push((range, attachment)),
                None => unbound.push(attachment.clone()),
            }
        }
        claimed.sort_by_key(|(range, _)| range.start);

        let mut text = String::with_capacity(labelled.len());
        let mut end = 0;
        for (range, _) in &claimed {
            text.push_str(text::slice(&labelled, end..range.start));
            text.push(ATTACHMENT_MARKER);
            end = range.end;
        }
        text.push_str(text::slice(&labelled, end..labelled.len()));
        let bound = claimed.into_iter().map(|(_, a)| a.clone()).collect();
        (Self::new(text, bound), unbound)
    }

    pub fn push_str(&mut self, s: &str) {
        self.text.push_str(&strip_markers(s.to_string()));
    }

    pub fn push(&mut self, other: &AttachedText) {
        self.text.push_str(&other.text);
        self.attachments.extend_from_slice(&other.attachments);
    }

    /// `self` joined `count` times with `separator` between copies.
    pub fn repeat(&self, count: usize, separator: &str) -> Self {
        let mut out = Self::default();
        for i in 0..count {
            if i > 0 {
                out.push_str(separator);
            }
            out.push(self);
        }
        out
    }
}

fn strip_markers(text: String) -> String {
    if text.contains(ATTACHMENT_MARKER) {
        text.replace(ATTACHMENT_MARKER, "")
    } else {
        text
    }
}

/// The part of a source that changed since it was last rendered: bytes
/// before `start` and from `old_end` (as last rendered) or `new_end` (now) on
/// are unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceEdit {
    pub start: usize,
    pub old_end: usize,
    pub new_end: usize,
}

#[derive(Clone, Default)]
pub(crate) struct SourceChanges {
    pub revision: u64,
    pending: Option<PendingEdit>,
    // Unchanged prefix and suffix since the preceding revision. Unlike the
    // renderer's pending span, these survive a render between notifications.
    pub last_unchanged: (usize, usize),
}

/// Edits since the last render, coalesced into one changed span.
#[derive(Clone, Copy)]
struct PendingEdit {
    /// Unchanged leading bytes.
    start: usize,
    /// Unchanged trailing bytes.
    tail: usize,
    /// Source length when last rendered.
    old_len: usize,
}

impl SourceChanges {
    /// Record that `removed` bytes at `start`, in a source `len` bytes long,
    /// were replaced.
    pub fn record(&mut self, start: usize, removed: usize, len: usize) {
        self.revision = self.revision.wrapping_add(1);
        let tail = len - start - removed;
        self.last_unchanged = (start, tail);
        self.pending = Some(match self.pending {
            None => PendingEdit {
                start,
                tail,
                old_len: len,
            },
            Some(pending) => PendingEdit {
                start: pending.start.min(start),
                tail: pending.tail.min(tail),
                old_len: pending.old_len,
            },
        });
    }

    /// Note a source change that leaves its rendering as it is.
    pub fn touch(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.last_unchanged = (0, 0);
    }

    /// What changed since the last render, for a source now `len` bytes long.
    pub fn edit(&self, len: usize) -> Option<SourceEdit> {
        self.pending.map(|pending| SourceEdit {
            start: pending.start,
            old_end: pending.old_len - pending.tail,
            new_end: len - pending.tail,
        })
    }

    /// Mark the source as rendered.
    pub fn settle(&mut self) {
        self.pending = None;
    }
}

/// What an edit replaces, noted before it happens.
struct Before {
    range: Range<usize>,
    old: Option<AttachedText>,
    len: usize,
}

pub struct AttachedTextMut<'a> {
    source: &'a mut String,
    attachments: &'a mut Vec<Attachment>,
    changes: Option<&'a mut SourceChanges>,
    /// Marks that follow every edit.
    marks: Option<&'a mut SourceMarks>,
    /// Records every edit so it can be undone.
    history: Option<&'a mut UndoHistory>,
    /// When false, pasted attachments arrive as plain text.
    holds_attachments: bool,
}

impl<'a> AttachedTextMut<'a> {
    /// Build a borrowing wrapper. Debug-asserts the paired invariant.
    pub fn new(source: &'a mut String, attachments: &'a mut Vec<Attachment>) -> Self {
        let out = Self {
            source,
            attachments,
            changes: None,
            marks: None,
            history: None,
            holds_attachments: true,
        };
        out.check();
        out
    }

    /// A wrapper that records its edits in `history`.
    pub fn with_history(
        source: &'a mut String,
        attachments: &'a mut Vec<Attachment>,
        history: &'a mut UndoHistory,
    ) -> Self {
        let mut out = Self::new(source, attachments);
        out.history = Some(history);
        out
    }

    pub(crate) fn tracked(
        source: &'a mut String,
        attachments: &'a mut Vec<Attachment>,
        changes: &'a mut SourceChanges,
        history: Option<&'a mut UndoHistory>,
        holds_attachments: bool,
    ) -> Self {
        let mut out = Self::new(source, attachments);
        out.history = history;
        out.changes = Some(changes);
        out.holds_attachments = holds_attachments;
        out
    }

    /// Move `marks` with every edit.
    pub(crate) fn with_marks(mut self, marks: &'a mut SourceMarks) -> Self {
        self.marks = Some(marks);
        self
    }

    /// Note what `range` holds before an edit replaces it.
    fn before_edit(&self, range: Range<usize>) -> Before {
        let records = self
            .history
            .as_ref()
            .is_some_and(|history| history.records());
        Before {
            old: records.then(|| self.slice(range.clone())),
            range,
            len: self.source.len(),
        }
    }

    /// Record that the text `before` described is now `new_len` bytes.
    fn record_edit(&mut self, before: Before, new_len: usize) {
        let Before { range, old, len } = before;
        if let Some(changes) = self.changes.as_deref_mut() {
            changes.record(range.start, range.len(), len);
        }
        if let Some(marks) = self.marks.as_deref_mut() {
            marks.shift(range.start, range.len(), new_len);
        }
        if let (Some(history), Some(old)) = (self.history.as_deref_mut(), old) {
            history.record(range.start, old, new_len, self.source);
        }
    }

    /// Group the next edit, made with the cursor at `cursor`, as `group`.
    pub fn begin_undo(&mut self, group: UndoGroup, cursor: usize) {
        if let Some(history) = self.history.as_deref_mut() {
            history.begin(group, cursor);
        }
    }

    /// End the open undo step, so the next edit starts a new one.
    pub fn end_undo_step(&mut self) {
        if let Some(history) = self.history.as_deref_mut() {
            history.end_step();
        }
    }

    /// Revert the last undo step. Returns the cursor from before it.
    pub fn undo(&mut self) -> Option<usize> {
        let history = self.history.take()?;
        let reverted = history.take_undo().map(|(changes, cursor, group)| {
            let redo = self.apply_changes(changes);
            history.push_redo(redo, cursor, group);
            cursor
        });
        self.history = Some(history);
        reverted
    }

    /// Apply the last undone step again. Returns the cursor after it.
    pub fn redo(&mut self) -> Option<usize> {
        let history = self.history.take()?;
        let applied = history.take_redo().map(|(changes, cursor, group)| {
            let undo = self.apply_changes(changes);
            let after = undo.last().map_or(cursor, |change| change.at + change.len);
            history.push_undo(undo, cursor, group);
            after
        });
        self.history = Some(history);
        applied
    }

    /// Apply `changes` last first, without recording them. Returns the
    /// changes that revert them, in the order they were applied.
    fn apply_changes(&mut self, changes: Vec<Change>) -> Vec<Change> {
        changes
            .into_iter()
            .rev()
            .map(|change| {
                let removed = self.slice(change.at..change.at + change.len);
                let inserted =
                    self.replace_attached(change.at..change.at + change.len, &change.text);
                Change {
                    at: inserted.start,
                    len: inserted.len(),
                    text: removed,
                }
            })
            .collect()
    }

    pub fn as_str(&self) -> &str {
        self.source
    }

    pub fn attachments(&self) -> &[Attachment] {
        self.attachments
    }

    /// `source[range]` with the attachments its markers stand for.
    pub fn slice(&self, range: Range<usize>) -> AttachedText {
        AttachedText::slice_of(self.source, self.attachments, range)
    }

    pub fn len(&self) -> usize {
        self.source.len()
    }

    pub fn is_empty(&self) -> bool {
        self.source.is_empty()
    }

    pub fn is_empty_overall(&self) -> bool {
        self.source.is_empty() && self.attachments.is_empty()
    }

    pub fn clear(&mut self) {
        if self.is_empty_overall() {
            return;
        }
        let edit = self.before_edit(0..self.source.len());
        self.source.clear();
        self.attachments.clear();
        self.record_edit(edit, 0);
    }

    /// Wholesale swap. The caller asserts `source` and `ids` are paired.
    pub fn install(&mut self, source: String, attachments: Vec<Attachment>) {
        if *self.source == source && *self.attachments == attachments {
            return;
        }
        let edit = self.before_edit(0..self.source.len());
        *self.source = source;
        *self.attachments = attachments;
        self.check();
        self.record_edit(edit, self.source.len());
    }

    /// Apply disjoint visible-byte edits as one undo step. Keep attachments
    /// inside each replacement in order, before the new text. Return the
    /// source cursor after the last edit, or the original cursor for no edits.
    pub fn replace_visible_ranges(
        &mut self,
        cursor: usize,
        mut changes: Vec<(usize, usize, String)>,
    ) -> Result<usize, &'static str> {
        for (start, end, new) in &mut changes {
            if !self.attachments.is_empty() {
                *start = crate::attachment::source_offset(self.source, *start, true);
                *end = crate::attachment::source_offset(self.source, *end, false);
            }
            *start = text::snap_grapheme(self.source, *start);
            *end = text::snap_grapheme(self.source, *end).max(*start);
            new.retain(|ch| ch != ATTACHMENT_MARKER);
            let count = self.markers_in(*start..*end);
            if count > 0 {
                text::insert_str(new, 0, &ATTACHMENT_MARKER.to_string().repeat(count));
            }
        }
        changes.sort_by_key(|&(start, end, _)| (start, end));
        if changes.windows(2).any(|pair| pair[1].0 < pair[0].1) {
            return Err("changes overlap");
        }
        let Some((_, end, last)) = changes.last() else {
            return Ok(cursor);
        };
        // The unchanged tail is independent of how much earlier edits shift.
        let tail = self.len() - end;
        self.begin_undo(UndoGroup::Own, cursor);
        for (start, end, new) in changes.iter().rev() {
            self.replace_range(*start..*end, new);
        }
        let after = self.len() - tail;
        Ok(if last.is_empty() {
            text::snap_grapheme(self.source, after)
        } else {
            text::ceil_grapheme(self.source, after)
        })
    }

    /// Replace `source[range]` with `new`. Attachments whose markers
    /// survive into `new` (e.g. case-mapped markers, which case-fold to
    /// themselves) are kept; only markers actually removed get
    /// dropped. Endpoints are snapped.
    pub fn replace_range(&mut self, range: Range<usize>, new: &str) {
        let start = text::snap(self.source, range.start);
        let end = text::snap(self.source, range.end).max(start);
        if &self.source[start..end] == new {
            return;
        }
        let edit = self.before_edit(start..end);
        let before = self.markers_in(0..start);
        let removed = self.markers_in(start..end);
        let kept = markers_in(new, self.attachments, 0..new.len());
        let drop = removed.saturating_sub(kept);
        self.source.replace_range(start..end, new);
        let drain_end = (before + drop).min(self.attachments.len());
        self.attachments.drain(before..drain_end);
        self.check();
        self.record_edit(edit, new.len());
    }

    /// Insert a plain string at `pos`. `s` must not contain
    /// `ATTACHMENT_MARKER` (debug-asserts). Returns the snapped offset.
    pub fn insert_str(&mut self, pos: usize, s: &str) -> usize {
        debug_assert!(
            !s.contains(ATTACHMENT_MARKER),
            "AttachedTextMut::insert_str: input contains attachment marker; use insert_marker"
        );
        let p = text::snap(self.source, pos);
        if !s.is_empty() {
            let edit = self.before_edit(p..p);
            self.source.insert_str(p, s);
            self.record_edit(edit, s.len());
        }
        p
    }

    /// Insert a single `char` at `pos`. The char must not be
    /// `ATTACHMENT_MARKER` (debug-asserts). Returns the snapped offset.
    pub fn insert(&mut self, pos: usize, c: char) -> usize {
        debug_assert!(
            c != ATTACHMENT_MARKER,
            "AttachedTextMut::insert: char is attachment marker; use insert_marker"
        );
        let p = text::snap(self.source, pos);
        let edit = self.before_edit(p..p);
        self.source.insert(p, c);
        self.record_edit(edit, c.len_utf8());
        p
    }

    /// Insert `attached` at `pos`, attachments included when this text holds
    /// them. Returns the inserted byte range.
    pub fn insert_attached(&mut self, pos: usize, attached: &AttachedText) -> Range<usize> {
        self.replace_attached(pos..pos, attached)
    }

    /// Replace `source[range]` with `attached`: the attachments in `range`
    /// go, and those of `attached` come in when this text holds them.
    /// Endpoints are snapped. Returns the inserted byte range.
    pub fn replace_attached(
        &mut self,
        range: Range<usize>,
        attached: &AttachedText,
    ) -> Range<usize> {
        let start = text::snap(self.source, range.start);
        let end = text::snap(self.source, range.end).max(start);
        let (new, incoming) = if self.holds_attachments {
            (Cow::Borrowed(attached.text()), attached.attachments())
        } else {
            (attached.plain_text(), &[][..])
        };
        if start == end && new.is_empty() {
            return start..start;
        }
        let edit = self.before_edit(start..end);
        let before = self.markers_in(0..start);
        let removed = self.markers_in(start..end);
        self.attachments
            .splice(before..before + removed, incoming.iter().cloned());
        self.source.replace_range(start..end, &new);
        self.check();
        let new_len = new.len();
        self.record_edit(edit, new_len);
        start..start + new_len
    }

    /// Atomically write an attachment marker + register `attachment` at the
    /// matching ordinal position. Returns the snapped offset of the marker.
    pub fn insert_marker(&mut self, pos: usize, attachment: Attachment) -> usize {
        let p = text::snap(self.source, pos);
        let edit = self.before_edit(p..p);
        let idx = self.markers_in(0..p);
        self.attachments.insert(idx, attachment);
        self.source.insert(p, ATTACHMENT_MARKER);
        self.check();
        self.record_edit(edit, ATTACHMENT_MARKER.len_utf8());
        p
    }

    /// Strip every `ATTACHMENT_MARKER` from `source` and drop every attachment.
    /// Returns the previous attachments so callers can re-bind them elsewhere.
    pub fn strip_attachments(&mut self) -> Vec<Attachment> {
        if self.attachments.is_empty() {
            return Vec::new();
        }
        let edit = self.before_edit(0..self.source.len());
        let drained = core::mem::take(self.attachments);
        *self.source = self.source.replace(ATTACHMENT_MARKER, "");
        self.record_edit(edit, self.source.len());
        drained
    }

    fn markers_in(&self, range: Range<usize>) -> usize {
        markers_in(self.source, self.attachments, range)
    }

    fn check(&self) {
        debug_assert_eq!(
            self.source.matches(ATTACHMENT_MARKER).count(),
            self.attachments.len(),
            "AttachedTextMut: source marker count ≠ attachments.len()"
        );
    }
}

impl Deref for AttachedTextMut<'_> {
    type Target = str;
    fn deref(&self) -> &str {
        self.source
    }
}

/// Attachment markers in `text[range]`. Text paired with no attachments holds
/// no markers, so it is not scanned.
pub fn markers_in(text: &str, attachments: &[Attachment], range: Range<usize>) -> usize {
    if attachments.is_empty() {
        return 0;
    }
    text[range].matches(ATTACHMENT_MARKER).count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u64) -> Attachment {
        Attachment::image(format!("{n}.png"), format!("data:{n}"))
    }

    #[test]
    fn from_labelled_inverts_labelled() {
        let m = ATTACHMENT_MARKER;
        let text = AttachedText::new(format!("a {m} b {m}{m}"), vec![id(1), id(2), id(1)]);
        let labelled = text.labelled();
        assert_eq!(labelled, "a [1.png] b [2.png][1.png]");
        assert_eq!(
            AttachedText::from_labelled(&labelled, text.attachments()),
            (text.clone(), Vec::new())
        );
    }

    #[test]
    fn from_labelled_follows_labels_moved_out_of_order() {
        let m = ATTACHMENT_MARKER;
        let (one, two) = (id(1), id(2));
        let rebound =
            AttachedText::from_labelled("[2.png] then [1.png]", &[one.clone(), two.clone()]);
        assert_eq!(
            rebound,
            (
                AttachedText::new(format!("{m} then {m}"), vec![two, one]),
                Vec::new()
            )
        );
    }

    #[test]
    fn from_labelled_returns_attachments_whose_label_was_removed() {
        let m = ATTACHMENT_MARKER;
        let (one, two) = (id(1), id(2));
        let rebound = AttachedText::from_labelled(
            &format!("edited [2.png] {m}tail"),
            &[one.clone(), two.clone()],
        );
        assert_eq!(
            rebound,
            (
                AttachedText::new(format!("edited {m} tail"), vec![two]),
                vec![one]
            )
        );
    }

    #[test]
    fn tracked_edits_record_the_changed_span() {
        let mut source = "a中bc".to_string();
        let mut ids = Vec::new();
        let mut changed = SourceChanges::default();
        {
            let mut text =
                AttachedTextMut::tracked(&mut source, &mut ids, &mut changed, None, true);
            text.insert(6, 'x');
            text.replace_range(4..5, "yy");
            text.insert_str(2, "z");
        }
        assert_eq!(source, "az中yycx");
        let edit = changed.edit(source.len());
        assert_eq!(
            edit,
            Some(SourceEdit {
                start: 1,
                old_end: 6,
                new_end: 9
            })
        );
        assert_eq!(changed.revision, 3);
    }

    #[test]
    fn unchanged_mutations_preserve_revision() {
        let mut source = "a中bc".to_string();
        let mut ids = Vec::new();
        let mut changes = SourceChanges::default();
        {
            let mut text =
                AttachedTextMut::tracked(&mut source, &mut ids, &mut changes, None, true);
            text.insert_str(2, "");
            text.replace_range(1..4, "中");
            assert!(text.strip_attachments().is_empty());
            text.install("a中bc".into(), Vec::new());
        }
        assert_eq!(changes.revision, 0);
        assert_eq!(changes.edit(source.len()), None);
        {
            let mut text =
                AttachedTextMut::tracked(&mut source, &mut ids, &mut changes, None, true);
            text.clear();
            text.clear();
        }
        assert_eq!(changes.revision, 1);
        assert_eq!(
            changes.edit(0),
            Some(SourceEdit {
                start: 0,
                old_end: 6,
                new_end: 0
            })
        );
    }

    #[test]
    fn visible_edits_keep_only_existing_attachments_and_track_the_last_edit() {
        let m = ATTACHMENT_MARKER;
        let mut s = format!("a{m}bc{m}de");
        let mut ids = vec![id(1), id(2)];
        let mut t = AttachedTextMut::new(&mut s, &mut ids);
        let cursor = t
            .replace_visible_ranges(0, vec![(3, 4, "D".into()), (0, 2, format!("{m}ABC"))])
            .unwrap();
        assert_eq!(t.as_str(), format!("{m}ABCc{m}De"));
        assert_eq!(cursor, t.len() - 1);
        assert_eq!(t.attachments().len(), 2);
    }

    #[test]
    fn replace_range_drops_markers_removed_from_source() {
        let mut s = format!("a{ATTACHMENT_MARKER}b");
        let mut ids = vec![id(1)];
        let mut t = AttachedTextMut::new(&mut s, &mut ids);
        let n = t.len();
        t.replace_range(0..n, "xyz");
        assert_eq!(s, "xyz");
        assert!(ids.is_empty());
    }

    #[test]
    fn replace_range_preserves_markers_that_survive_in_replacement() {
        let mut s = format!("a{ATTACHMENT_MARKER}b");
        let seven = id(7);
        let mut ids = vec![seven.clone()];
        let mut t = AttachedTextMut::new(&mut s, &mut ids);
        let upper = t.to_uppercase();
        let n = t.len();
        t.replace_range(0..n, &upper);
        assert_eq!(s, format!("A{ATTACHMENT_MARKER}B"));
        assert_eq!(ids, vec![seven]);
    }

    #[test]
    fn insert_marker_registers_id_at_ordinal_index() {
        let mut s = format!("{ATTACHMENT_MARKER}{ATTACHMENT_MARKER}");
        let (one, two, three) = (id(1), id(2), id(3));
        let mut ids = vec![one.clone(), three.clone()];
        let mut t = AttachedTextMut::new(&mut s, &mut ids);
        t.insert_marker(ATTACHMENT_MARKER.len_utf8(), two.clone());
        assert_eq!(ids, vec![one, two, three]);
        assert_eq!(s.matches(ATTACHMENT_MARKER).count(), 3);
    }

    #[test]
    fn strip_attachments_clears_both_halves() {
        let mut s = format!("a{ATTACHMENT_MARKER}b");
        let one = id(1);
        let mut ids = vec![one.clone()];
        let mut t = AttachedTextMut::new(&mut s, &mut ids);
        let drained = t.strip_attachments();
        assert_eq!(drained, vec![one]);
        assert_eq!(s, "ab");
        assert!(ids.is_empty());
    }

    #[test]
    fn sliced_text_pastes_back_with_its_attachments() {
        let (one, two) = (id(1), id(2));
        let mut s = format!("a{ATTACHMENT_MARKER}b{ATTACHMENT_MARKER}c");
        let mut ids = vec![one.clone(), two.clone()];
        let mut t = AttachedTextMut::new(&mut s, &mut ids);
        let cut = t.slice(1..t.len() - 1);
        assert_eq!(cut.attachments(), [one.clone(), two.clone()]);
        assert_eq!(cut.labelled(), "[1.png]b[2.png]");
        let range = t.insert_attached(0, &cut);
        assert_eq!(range, 0..cut.text().len());
        assert_eq!(ids, vec![one.clone(), two.clone(), one, two]);
    }

    #[test]
    fn text_without_attachment_slots_takes_pastes_as_plain_text() {
        let mut s = String::from("ab");
        let mut ids = Vec::new();
        let mut changes = SourceChanges::default();
        let mut t = AttachedTextMut::tracked(&mut s, &mut ids, &mut changes, None, false);
        let pasted = AttachedText::new(format!("x{ATTACHMENT_MARKER}y"), vec![id(1)]);
        assert_eq!(t.insert_attached(1, &pasted), 1..3);
        assert_eq!(s, "axyb");
        assert!(ids.is_empty());
    }
}
