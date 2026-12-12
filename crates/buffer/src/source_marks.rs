//! Marks anchored to source bytes, which a parser that projects its source
//! shows in the display: text shown at a byte without being part of the
//! source, and styled source ranges. Edits of the source move them.

use std::collections::BTreeMap;
use std::ops::Range;

use crate::buffer::NsId;
use crate::theme::HlGroup;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceMark {
    /// `text` shown before source byte `at`. It may hold newlines, which
    /// start display rows of their own.
    Text {
        at: usize,
        text: String,
        hl: HlGroup,
    },
    /// The source bytes `range` shown with `hl`.
    Style { range: Range<usize>, hl: HlGroup },
}

impl SourceMark {
    /// The mark with its text byte, or its range start, mapped through
    /// `start`, and its range end through `end`.
    pub fn map_bytes(self, start: impl Fn(usize) -> usize, end: impl Fn(usize) -> usize) -> Self {
        match self {
            Self::Text { at, text, hl } => Self::Text {
                at: start(at),
                text,
                hl,
            },
            Self::Style { range, hl } => Self::Style {
                range: start(range.start)..end(range.end),
                hl,
            },
        }
    }
}

/// The marks of a buffer, by namespace.
#[derive(Clone, Debug, Default)]
pub struct SourceMarks {
    by_ns: BTreeMap<NsId, Vec<SourceMark>>,
}

impl SourceMarks {
    pub fn add(&mut self, ns: NsId, mark: SourceMark) {
        self.by_ns.entry(ns).or_default().push(mark);
    }

    /// Remove the marks of `ns`. Returns whether it had any.
    pub fn clear(&mut self, ns: NsId) -> bool {
        self.by_ns.remove(&ns).is_some()
    }

    /// Remove the marks of every namespace. Returns whether there were any.
    pub fn clear_all(&mut self) -> bool {
        !std::mem::take(&mut self.by_ns).is_empty()
    }

    /// Every text mark as `(at, text, hl)`, by `at`. Marks at one byte keep
    /// the order of their namespaces, then the order they were added in.
    pub fn texts(&self) -> Vec<(usize, &str, HlGroup)> {
        let mut out: Vec<_> = self
            .marks()
            .filter_map(|mark| match mark {
                SourceMark::Text { at, text, hl } => Some((*at, text.as_str(), *hl)),
                SourceMark::Style { .. } => None,
            })
            .collect();
        out.sort_by_key(|(at, ..)| *at);
        out
    }

    /// Every style mark as `(range, hl)`, in the order of their namespaces,
    /// then the order they were added in.
    pub fn styles(&self) -> Vec<(Range<usize>, HlGroup)> {
        self.marks()
            .filter_map(|mark| match mark {
                SourceMark::Style { range, hl } => Some((range.clone(), *hl)),
                SourceMark::Text { .. } => None,
            })
            .collect()
    }

    fn marks(&self) -> impl Iterator<Item = &SourceMark> {
        self.by_ns.values().flatten()
    }

    /// Follow an edit that replaced the `removed` bytes at `start` with
    /// `inserted` bytes. Text, and the start of a range, stay after text
    /// inserted where they sit; the end of a range stays before it. A range
    /// the edit empties goes.
    pub(crate) fn shift(&mut self, start: usize, removed: usize, inserted: usize) {
        let end = start + removed;
        let after = |p: usize| match p {
            p if p < start => p,
            p if p >= end => p - removed + inserted,
            _ => start + inserted,
        };
        let before = |p: usize| match p {
            p if p <= start => p,
            p if p > end => p - removed + inserted,
            _ => start,
        };
        for marks in self.by_ns.values_mut() {
            marks.retain_mut(|mark| match mark {
                SourceMark::Text { at, .. } => {
                    *at = after(*at);
                    true
                }
                SourceMark::Style { range, .. } => {
                    *range = after(range.start)..before(range.end);
                    range.start < range.end
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NS: NsId = NsId(1);

    fn hl() -> HlGroup {
        HlGroup(7)
    }

    fn text(at: usize) -> SourceMark {
        SourceMark::Text {
            at,
            text: "ghost".into(),
            hl: hl(),
        }
    }

    fn style(range: Range<usize>) -> SourceMark {
        SourceMark::Style { range, hl: hl() }
    }

    fn marks(marks: &SourceMarks) -> Vec<SourceMark> {
        marks.marks().cloned().collect()
    }

    #[test]
    fn text_stays_after_typing_at_it_and_moves_with_edits_before_it() {
        let mut m = SourceMarks::default();
        m.add(NS, text(5));
        m.shift(5, 0, 2);
        assert_eq!(marks(&m), [text(7)]);
        m.shift(0, 3, 1);
        assert_eq!(marks(&m), [text(5)]);
        m.shift(6, 4, 0);
        assert_eq!(marks(&m), [text(5)]);
        m.shift(4, 2, 3);
        assert_eq!(
            marks(&m),
            [text(7)],
            "replaced text leaves it after the new text"
        );
    }

    #[test]
    fn range_keeps_text_typed_at_its_ends_outside_and_goes_when_emptied() {
        let mut m = SourceMarks::default();
        m.add(NS, style(2..5));
        m.shift(2, 0, 1);
        m.shift(6, 0, 1);
        assert_eq!(marks(&m), [style(3..6)]);
        m.shift(4, 1, 0);
        assert_eq!(marks(&m), [style(3..5)]);
        m.shift(1, 5, 0);
        assert!(marks(&m).is_empty());
    }

    #[test]
    fn texts_come_by_position_and_styles_in_order() {
        let mut m = SourceMarks::default();
        m.add(NsId(2), text(4));
        m.add(NS, style(0..1));
        m.add(NS, text(9));
        m.add(NsId(2), style(2..3));
        assert_eq!(
            m.texts().iter().map(|(at, ..)| *at).collect::<Vec<_>>(),
            [4, 9]
        );
        assert_eq!(
            m.styles().into_iter().map(|(r, _)| r).collect::<Vec<_>>(),
            [0..1, 2..3]
        );
    }
}
