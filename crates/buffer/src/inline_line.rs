//! Run-aware text wrapping shared by transcript renderers.
//!
//! `InlineLine` is width-independent: it stores text runs plus per-run metadata
//! and can measure or wrap them for any column budget. Rendering code decides
//! what the metadata means.

use std::ops::Range;

use serde::{Deserialize, Serialize};
use smelt_style::cell_width::{grapheme_indices, joined_text_width, text_width};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum BreakPolicy {
    /// Prefer spaces as break points; spaces remain part of wrapped rows.
    #[default]
    Normal,
    /// Prefer spaces as break points; a space that causes a row break is omitted.
    BreakOnSpaces,
    /// Keep the run together. It may exceed the width when it starts a row.
    Unbreakable,
    /// Preserve every grapheme and break strictly by display width.
    PreserveSpaces,
    /// Keep this run attached to the start of the next run. If the next run
    /// wraps to a new row, this run moves with it.
    AttachNext,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InlineRun<T> {
    pub text: String,
    pub meta: T,
    pub break_policy: BreakPolicy,
}

impl<T> InlineRun<T> {
    pub fn new(text: impl Into<String>, meta: T, break_policy: BreakPolicy) -> Self {
        Self {
            text: text.into(),
            meta,
            break_policy,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WrappedRun<T> {
    pub run_index: usize,
    pub range: Range<usize>,
    pub meta: T,
    pub break_policy: BreakPolicy,
}

/// A row that [`InlineLine::fill_row`] filled.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FilledRow<T> {
    pub fragments: Vec<WrappedRun<T>>,
    pub cells: usize,
    /// More than blanks did not fit.
    pub cut: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InlineLine<T> {
    pub runs: Vec<InlineRun<T>>,
}

/// A terminal cannot style or wrap individual scalars inside one grapheme.
/// When a producer splits a grapheme across runs, assign the complete cluster
/// to the run containing its first scalar and leave the later runs empty.
fn normalize_graphemes_across_runs<T>(runs: &mut [InlineRun<T>]) {
    if runs.len() < 2 {
        return;
    }

    let capacity = runs.iter().map(|run| run.text.len()).sum();
    let mut text = String::with_capacity(capacity);
    let mut run_ends = Vec::with_capacity(runs.len());
    for run in runs.iter() {
        text.push_str(&run.text);
        run_ends.push(text.len());
    }
    if text.is_empty() {
        return;
    }

    for run in runs.iter_mut() {
        run.text.clear();
    }
    let mut run_index = 0usize;
    for (byte, grapheme) in grapheme_indices(&text) {
        while run_ends.get(run_index).is_some_and(|end| byte >= *end) {
            run_index += 1;
        }
        if let Some(run) = runs.get_mut(run_index) {
            run.text.push_str(grapheme);
        }
    }
}

impl<T> InlineLine<T> {
    pub fn new(mut runs: Vec<InlineRun<T>>) -> Self {
        normalize_graphemes_across_runs(&mut runs);
        Self { runs }
    }

    pub fn is_empty(&self) -> bool {
        self.runs.is_empty() || self.runs.iter().all(|run| run.text.is_empty())
    }

    pub fn measure_unwrapped(&self) -> usize {
        joined_text_width(self.runs.iter().map(|run| run.text.as_str()))
    }

    /// Width of the widest segment the wrapper keeps on one row: a word, an
    /// unbreakable run, or a grapheme of preserved text, together with any
    /// `AttachNext` runs that lead into it. Wrapping at this width or wider
    /// never splits such a segment.
    pub fn min_width(&self) -> usize {
        let mut max_width = 0usize;
        let mut attached = 0usize;
        for run in &self.runs {
            let text = run.text.as_str();
            if text.is_empty() {
                continue;
            }
            let mut segment = |width: usize| {
                max_width = max_width.max(std::mem::take(&mut attached) + width);
            };
            match run.break_policy {
                BreakPolicy::AttachNext => attached += text_width(text),
                BreakPolicy::Unbreakable => segment(text_width(text)),
                BreakPolicy::Normal | BreakPolicy::BreakOnSpaces => {
                    for word in words(text) {
                        segment(text_width(&text[word.text]));
                    }
                }
                BreakPolicy::PreserveSpaces => {
                    for (_, grapheme) in grapheme_indices(text) {
                        segment(text_width(grapheme));
                    }
                }
            }
        }
        max_width.max(attached)
    }

    /// Wrap the concatenated plain text into byte ranges using the transcript
    /// output's word-boundary behavior. If a separating space does not fit at
    /// the end of a row, it is treated as the break point rather than emitted
    /// as the first cell of the continuation row.
    pub fn wrap_plain_ranges(&self, max_cells: usize) -> Vec<(usize, usize)> {
        if let [run] = self.runs.as_slice() {
            return crate::wrap::wrap_line_ranges(&run.text, max_cells);
        }

        let mut plain = String::new();
        for run in &self.runs {
            plain.push_str(&run.text);
        }
        crate::wrap::wrap_line_ranges(&plain, max_cells)
    }
}

impl<T: Clone> InlineLine<T> {
    pub fn plain(text: impl Into<String>, meta: T) -> Self {
        Self {
            runs: vec![InlineRun::new(text, meta, BreakPolicy::BreakOnSpaces)],
        }
    }

    pub fn fragment_text<'a>(&'a self, fragment: &WrappedRun<T>) -> &'a str {
        &self.runs[fragment.run_index].text[fragment.range.clone()]
    }

    /// Fill a row of `max_cells` cells with the text from the start of `start`
    /// up to run `end_run`. It breaks between graphemes instead of words and
    /// drops trailing blanks.
    pub fn fill_row(
        &self,
        start: &WrappedRun<T>,
        end_run: usize,
        max_cells: usize,
    ) -> FilledRow<T> {
        let mut fragments = Vec::new();
        let mut room = max_cells;
        let mut rest = self
            .runs
            .iter()
            .enumerate()
            .take(end_run)
            .skip(start.run_index)
            .map(|(run_index, run)| {
                let from = if run_index == start.run_index {
                    start.range.start
                } else {
                    0
                };
                (run_index, run, from)
            });
        let mut cut = false;
        for (run_index, run, from) in rest.by_ref() {
            let text = smelt_text::slice(&run.text, from..run.text.len());
            let end = from + smelt_text::cell_to_byte(text, room);
            let kept = smelt_text::slice(&run.text, from..end);
            room = room.saturating_sub(text_width(kept));
            fragments.push(WrappedRun {
                run_index,
                range: from..end,
                meta: run.meta.clone(),
                break_policy: run.break_policy,
            });
            if end < run.text.len() {
                cut = !smelt_text::slice(&run.text, end..run.text.len())
                    .trim()
                    .is_empty();
                break;
            }
        }
        cut |= rest.any(|(_, run, _)| !run.text.trim().is_empty());
        while let Some(last) = fragments.last_mut() {
            last.range.end = last.range.start + self.fragment_text(last).trim_end().len();
            if !last.range.is_empty() {
                break;
            }
            fragments.pop();
        }
        let cells = joined_text_width(fragments.iter().map(|run| self.fragment_text(run)));
        FilledRow {
            fragments,
            cells,
            cut,
        }
    }

    pub fn wrap_fragments(&self, max_cells: usize) -> Vec<Vec<WrappedRun<T>>> {
        self.wrap_fragments_with_widths(max_cells, max_cells)
    }

    pub fn wrap_fragments_with_widths(
        &self,
        first_cells: usize,
        continuation_cells: usize,
    ) -> Vec<Vec<WrappedRun<T>>> {
        if first_cells == 0 || continuation_cells == 0 {
            let row: Vec<WrappedRun<T>> = self
                .runs
                .iter()
                .enumerate()
                .filter(|(_, run)| !run.text.is_empty())
                .map(|(run_index, run)| WrappedRun {
                    run_index,
                    range: 0..run.text.len(),
                    meta: run.meta.clone(),
                    break_policy: run.break_policy,
                })
                .collect();
            return vec![row];
        }

        self.wrap_fragments_with_occupied_widths(first_cells, 0, continuation_cells, 0)
    }

    /// Wrap content after fixed chrome has already occupied cells on each row.
    /// Empty first rows are retained when the first content grapheme only fits
    /// after moving to a continuation row.
    pub fn wrap_fragments_with_occupied_widths(
        &self,
        first_cells: usize,
        first_occupied: usize,
        continuation_cells: usize,
        continuation_occupied: usize,
    ) -> Vec<Vec<WrappedRun<T>>> {
        let mut state = WrapState::new(
            first_cells,
            first_occupied,
            continuation_cells,
            continuation_occupied,
        );
        for (run_index, run) in self.runs.iter().enumerate() {
            match run.break_policy {
                BreakPolicy::Normal => append_normal_fragments(run_index, run, false, &mut state),
                BreakPolicy::BreakOnSpaces => {
                    append_normal_fragments(run_index, run, true, &mut state)
                }
                BreakPolicy::Unbreakable => append_unbreakable_fragment(run_index, run, &mut state),
                BreakPolicy::PreserveSpaces => {
                    state.flush_pending_attach();
                    append_preserve_space_fragments(run_index, run, &mut state)
                }
                BreakPolicy::AttachNext => state.push_pending_attach(run_index, run),
            }
        }

        state.finish()
    }
}

impl<T: Clone + PartialEq> InlineLine<T> {
    pub fn wrap_rows(&self, max_cells: usize) -> usize {
        if let [run] = self.runs.as_slice() {
            if max_cells > 0
                && run.break_policy == BreakPolicy::PreserveSpaces
                && run.text.bytes().all(|byte| (b' '..=b'~').contains(&byte))
            {
                return run.text.len().div_ceil(max_cells).max(1);
            }
        }
        self.wrap_fragments(max_cells).len()
    }

    pub fn wrap_ranges(&self, max_cells: usize) -> Vec<Vec<InlineRun<T>>> {
        if max_cells == 0 {
            return vec![self.runs.clone()];
        }

        self.wrap_fragments(max_cells)
            .into_iter()
            .map(|row| {
                let mut out = Vec::new();
                for fragment in row {
                    append_text(
                        &mut out,
                        self.fragment_text(&fragment),
                        &InlineRun::new("", fragment.meta, fragment.break_policy),
                    );
                }
                out
            })
            .collect()
    }
}

struct WrapState<T> {
    rows: Vec<Vec<WrappedRun<T>>>,
    cur: Vec<WrappedRun<T>>,
    pending_attach: Vec<WrappedRun<T>>,
    pending_attach_width: usize,
    col: usize,
    first_cells: usize,
    continuation_cells: usize,
    continuation_occupied: usize,
}

impl<T: Clone> WrapState<T> {
    fn new(
        first_cells: usize,
        first_occupied: usize,
        continuation_cells: usize,
        continuation_occupied: usize,
    ) -> Self {
        Self {
            rows: Vec::new(),
            cur: Vec::new(),
            pending_attach: Vec::new(),
            pending_attach_width: 0,
            col: first_occupied.min(first_cells),
            first_cells,
            continuation_cells,
            continuation_occupied: continuation_occupied.min(continuation_cells),
        }
    }

    fn max_cells(&self) -> usize {
        if self.rows.is_empty() {
            self.first_cells
        } else {
            self.continuation_cells
        }
    }

    /// Cells left for content on a row after the current one.
    fn fresh_row_cells(&self) -> usize {
        self.continuation_cells - self.continuation_occupied
    }

    fn push_row(&mut self) {
        self.rows.push(std::mem::take(&mut self.cur));
        self.col = self.continuation_occupied;
    }

    fn append_fragment(&mut self, run_index: usize, range: Range<usize>, run: &InlineRun<T>) {
        self.flush_pending_attach();
        if range.is_empty() {
            return;
        }
        if let Some(last) = self.cur.last_mut() {
            if last.run_index == run_index && last.range.end == range.start {
                last.range.end = range.end;
                return;
            }
        }
        self.cur.push(WrappedRun {
            run_index,
            range,
            meta: run.meta.clone(),
            break_policy: run.break_policy,
        });
    }

    fn push_pending_attach(&mut self, run_index: usize, run: &InlineRun<T>) {
        if run.text.is_empty() {
            return;
        }
        self.pending_attach.push(WrappedRun {
            run_index,
            range: 0..run.text.len(),
            meta: run.meta.clone(),
            break_policy: run.break_policy,
        });
        self.pending_attach_width += text_width(&run.text);
    }

    fn flush_pending_attach(&mut self) {
        if self.pending_attach.is_empty() {
            return;
        }
        self.cur.append(&mut self.pending_attach);
        self.col += self.pending_attach_width;
        self.pending_attach_width = 0;
    }

    fn pending_width(&self) -> usize {
        self.pending_attach_width
    }

    fn finish(mut self) -> Vec<Vec<WrappedRun<T>>> {
        self.flush_pending_attach();
        if !self.cur.is_empty() || self.rows.is_empty() {
            self.rows.push(self.cur);
        }
        self.rows
    }
}

/// A word of a breakable run and the space grapheme that follows it, if any.
struct Word {
    text: Range<usize>,
    space_end: usize,
}

impl Word {
    fn has_space(&self) -> bool {
        self.space_end > self.text.end
    }
}

/// Words of `text` split at space graphemes, the break points of `Normal`
/// and `BreakOnSpaces` runs.
fn words(text: &str) -> impl Iterator<Item = Word> + '_ {
    let mut offset = 0usize;
    std::iter::from_fn(move || {
        if offset >= text.len() {
            return None;
        }
        let next_space = grapheme_indices(&text[offset..]).find(|(_, grapheme)| *grapheme == " ");
        let word = match next_space {
            Some((space, grapheme)) => Word {
                text: offset..offset + space,
                space_end: offset + space + grapheme.len(),
            },
            None => Word {
                text: offset..text.len(),
                space_end: text.len(),
            },
        };
        offset = word.space_end;
        Some(word)
    })
}

fn append_normal_fragments<T: Clone>(
    run_index: usize,
    run: &InlineRun<T>,
    break_on_spaces: bool,
    state: &mut WrapState<T>,
) {
    let text = run.text.as_str();
    for word in words(text) {
        let Range {
            start: word_start,
            end: word_end,
        } = word.text;
        let has_space = word.has_space();
        let space_end = word.space_end;
        let segment_width = text_width(&text[word_start..space_end]);
        let word_width = text_width(&text[word_start..word_end]);
        let attached_width = state.pending_width() + word_width;

        let word_overflows_current_row =
            state.col + state.pending_width() + segment_width > state.max_cells() && state.col > 0;
        if word_overflows_current_row && attached_width <= state.fresh_row_cells() {
            state.push_row();
        }

        if state.col + attached_width > state.max_cells() {
            append_grapheme_fragments(run_index, run, word_start..word_end, state);
        } else {
            state.append_fragment(run_index, word_start..word_end, run);
            state.col += word_width;
        }

        if has_space {
            if state.col + state.pending_width() + 1 > state.max_cells()
                && state.col > 0
                && break_on_spaces
            {
                state.push_row();
            } else {
                if state.col + state.pending_width() + 1 > state.max_cells() && state.col > 0 {
                    state.push_row();
                }
                state.append_fragment(run_index, word_end..space_end, run);
                state.col += 1;
            }
        }
    }
}

fn append_unbreakable_fragment<T: Clone>(
    run_index: usize,
    run: &InlineRun<T>,
    state: &mut WrapState<T>,
) {
    let width = text_width(&run.text);
    if state.col + state.pending_width() + width > state.max_cells() && state.col > 0 {
        state.push_row();
    }
    state.append_fragment(run_index, 0..run.text.len(), run);
    state.col += width;
}

fn append_preserve_space_fragments<T: Clone>(
    run_index: usize,
    run: &InlineRun<T>,
    state: &mut WrapState<T>,
) {
    append_grapheme_fragments(run_index, run, 0..run.text.len(), state);
}

fn append_grapheme_fragments<T: Clone>(
    run_index: usize,
    run: &InlineRun<T>,
    range: Range<usize>,
    state: &mut WrapState<T>,
) {
    let text = &run.text[range.clone()];
    if text.bytes().all(|byte| (b' '..=b'~').contains(&byte)) {
        let mut start = range.start;
        while start < range.end {
            if state.col + state.pending_width() >= state.max_cells() && state.col > 0 {
                state.push_row();
            }
            let available = state
                .max_cells()
                .saturating_sub(state.col + state.pending_width());
            let len = available.max(1).min(range.end - start);
            state.append_fragment(run_index, start..start + len, run);
            state.col += len;
            start += len;
        }
        return;
    }
    for (offset, grapheme) in grapheme_indices(text) {
        let start = range.start + offset;
        let end = start + grapheme.len();
        let width = text_width(grapheme);
        if state.col + state.pending_width() + width > state.max_cells() && state.col > 0 {
            state.push_row();
        }
        state.append_fragment(run_index, start..end, run);
        state.col += width;
    }
}

fn append_text<T: Clone + PartialEq>(row: &mut Vec<InlineRun<T>>, text: &str, run: &InlineRun<T>) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = row.last_mut() {
        if last.meta == run.meta && last.break_policy == run.break_policy {
            last.text.push_str(text);
            return;
        }
    }
    row.push(InlineRun::new(text, run.meta.clone(), run.break_policy));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(rows: Vec<Vec<InlineRun<()>>>) -> Vec<Vec<String>> {
        rows.into_iter()
            .map(|row| row.into_iter().map(|run| run.text).collect())
            .collect()
    }

    #[test]
    fn ascii_chunks_match_grapheme_wrapping_with_occupied_cells() {
        for first_cells in 1..=4 {
            for continuation_cells in 1..=4 {
                for first_occupied in 0..=first_cells {
                    for continuation_occupied in 0..=continuation_cells {
                        for prefix in ["", ">", "oversized prefix"] {
                            for text in ["", "abcdefghij", " aa bb cc "] {
                                let run = InlineRun::new(text, (), BreakPolicy::PreserveSpaces);
                                let make_state = || {
                                    let mut state = WrapState::new(
                                        first_cells,
                                        first_occupied,
                                        continuation_cells,
                                        continuation_occupied,
                                    );
                                    state.push_pending_attach(
                                        1,
                                        &InlineRun::new(prefix, (), BreakPolicy::AttachNext),
                                    );
                                    state
                                };
                                let mut actual = make_state();
                                append_grapheme_fragments(0, &run, 0..text.len(), &mut actual);
                                let mut expected = make_state();
                                for (offset, grapheme) in grapheme_indices(text) {
                                    let width = text_width(grapheme);
                                    if expected.col + expected.pending_width() + width
                                        > expected.max_cells()
                                        && expected.col > 0
                                    {
                                        expected.push_row();
                                    }
                                    expected.append_fragment(
                                        0,
                                        offset..offset + grapheme.len(),
                                        &run,
                                    );
                                    expected.col += width;
                                }
                                assert_eq!(actual.finish(), expected.finish());
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn measured_preserved_rows_match_wrapped_fragments() {
        for text in [
            "",
            "abcdefghij",
            " aa bb cc ",
            "a\tbc",
            "a\0bc",
            "aé漢👩‍💻e\u{301}",
        ] {
            for width in [0, 1, 2, 3, 8, 80] {
                let line =
                    InlineLine::new(vec![InlineRun::new(text, (), BreakPolicy::PreserveSpaces)]);
                assert_eq!(line.wrap_rows(width), line.wrap_fragments(width).len());
            }
        }
    }

    #[test]
    fn normal_wraps_on_word_boundaries() {
        let line = InlineLine::plain("hello world", ());
        assert_eq!(
            texts(line.wrap_ranges(7)),
            vec![vec![String::from("hello ")], vec![String::from("world")]]
        );
    }

    #[test]
    fn oversized_control_word_counts_controls_as_cells() {
        let line = InlineLine::plain("\0\0\0\0x", ());
        assert_eq!(
            texts(line.wrap_ranges(3)),
            vec![vec![String::from("\0\0\0")], vec![String::from("\0x")]]
        );
    }

    #[test]
    fn normal_breaks_oversized_words_by_grapheme() {
        let line = InlineLine::plain("abcdef", ());
        assert_eq!(
            texts(line.wrap_ranges(3)),
            vec![vec![String::from("abc")], vec![String::from("def")]]
        );
    }

    #[test]
    fn run_boundaries_never_split_graphemes() {
        for (runs, expected, width) in [
            (
                vec![
                    InlineRun::new("e", 1, BreakPolicy::Normal),
                    InlineRun::new("\u{301}", 2, BreakPolicy::Normal),
                ],
                "e\u{301}",
                1,
            ),
            (
                vec![
                    InlineRun::new("👩", 1, BreakPolicy::Normal),
                    InlineRun::new("\u{200d}", 2, BreakPolicy::Normal),
                    InlineRun::new("💻", 3, BreakPolicy::Normal),
                ],
                "👩\u{200d}💻",
                2,
            ),
            (
                vec![
                    InlineRun::new("9", 1, BreakPolicy::Normal),
                    InlineRun::new("\u{fe0f}", 2, BreakPolicy::Normal),
                ],
                "9\u{fe0f}",
                2,
            ),
        ] {
            let line = InlineLine::new(runs);

            assert_eq!(line.measure_unwrapped(), width);
            assert_eq!(line.runs[0].text, expected);
            assert!(line.runs[1..].iter().all(|run| run.text.is_empty()));
            assert_eq!(
                line.wrap_ranges(width),
                vec![vec![InlineRun::new(expected, 1, BreakPolicy::Normal)]]
            );
        }
    }

    #[test]
    fn normal_wrap_never_breaks_at_a_space_inside_a_grapheme() {
        let source = "\u{600} x";
        let boundaries: Vec<usize> = grapheme_indices(source)
            .map(|(start, _)| start)
            .chain(std::iter::once(source.len()))
            .collect();
        let line = InlineLine::plain(source, ());

        for fragment in line.wrap_fragments(1).into_iter().flatten() {
            assert!(boundaries.contains(&fragment.range.start));
            assert!(boundaries.contains(&fragment.range.end));
        }
    }

    #[test]
    fn oversized_word_uses_remaining_row_width() {
        let line = InlineLine::plain("tool {\"files\":[\"long/path.rs\"]}", ());
        assert_eq!(
            texts(line.wrap_ranges(14)),
            vec![
                vec![String::from("tool {\"files\":")],
                vec![String::from("[\"long/path.rs")],
                vec![String::from("\"]}")]
            ]
        );
    }

    #[test]
    fn break_on_spaces_keeps_indent_with_oversized_word() {
        let line = InlineLine::plain("  abcdef", ());
        assert_eq!(
            texts(line.wrap_ranges(4)),
            vec![vec![String::from("  ab")], vec![String::from("cdef")]]
        );
    }

    #[test]
    fn word_too_wide_for_any_row_starts_after_occupied_cells() {
        let line = InlineLine::plain("abcdefgh", ());
        let rows: Vec<Vec<&str>> = line
            .wrap_fragments_with_occupied_widths(10, 4, 10, 4)
            .iter()
            .map(|row| row.iter().map(|run| line.fragment_text(run)).collect())
            .collect();
        assert_eq!(rows, vec![vec!["abcdef"], vec!["gh"]]);
    }

    #[test]
    fn preserve_spaces_breaks_by_cells() {
        let line = InlineLine::new(vec![InlineRun::new(
            "ab cd",
            (),
            BreakPolicy::PreserveSpaces,
        )]);
        assert_eq!(
            texts(line.wrap_ranges(3)),
            vec![vec![String::from("ab ")], vec![String::from("cd")]]
        );
    }

    #[test]
    fn normal_preserves_overflow_space() {
        let line = InlineLine::new(vec![InlineRun::new("abc def", (), BreakPolicy::Normal)]);
        assert_eq!(
            texts(line.wrap_ranges(3)),
            vec![
                vec![String::from("abc")],
                vec![String::from(" ")],
                vec![String::from("def")]
            ]
        );
    }

    #[test]
    fn break_on_spaces_uses_overflow_space_as_break_point() {
        let line = InlineLine::plain("abc def", ());
        assert_eq!(
            texts(line.wrap_ranges(3)),
            vec![vec![String::from("abc")], vec![String::from("def")]]
        );
    }

    #[test]
    fn fragments_preserve_run_indices_and_ranges() {
        let line = InlineLine::new(vec![
            InlineRun::new("abc ", (), BreakPolicy::BreakOnSpaces),
            InlineRun::new("def", (), BreakPolicy::BreakOnSpaces),
        ]);
        let rows = line.wrap_fragments(3);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0][0].run_index, 0);
        assert_eq!(rows[0][0].range, 0..3);
        assert_eq!(rows[1][0].run_index, 1);
        assert_eq!(rows[1][0].range, 0..3);
    }

    #[test]
    fn plain_ranges_use_overflow_space_as_break_point() {
        let line = InlineLine::plain("abc def", ());
        let ranges = line.wrap_plain_ranges(3);
        let chunks: Vec<&str> = ranges.iter().map(|(s, e)| &"abc def"[*s..*e]).collect();
        assert_eq!(chunks, vec!["abc", "def"]);
    }

    #[test]
    fn fragments_support_narrower_continuation_rows() {
        let line = InlineLine::new(vec![
            InlineRun::new("abc ", 1, BreakPolicy::BreakOnSpaces),
            InlineRun::new("def ghi", 2, BreakPolicy::BreakOnSpaces),
        ]);
        let rows = line.wrap_fragments_with_widths(8, 3);
        assert_eq!(rows.len(), 2);
        assert_eq!(line.fragment_text(&rows[0][0]), "abc ");
        assert_eq!(line.fragment_text(&rows[0][1]), "def ");
        assert_eq!(line.fragment_text(&rows[1][0]), "ghi");
        assert_eq!(rows[0][0].meta, 1);
        assert_eq!(rows[0][1].meta, 2);
        assert_eq!(rows[1][0].meta, 2);
    }

    #[test]
    fn attach_next_moves_prefix_with_wrapped_word() {
        let line = InlineLine::new(vec![
            InlineRun::new("see ", (), BreakPolicy::Normal),
            InlineRun::new("I ", (), BreakPolicy::AttachNext),
            InlineRun::new("verylongfilename", (), BreakPolicy::Normal),
        ]);
        assert_eq!(
            texts(line.wrap_ranges(6)),
            vec![
                vec![String::from("see ")],
                vec![String::from("I "), String::from("very")],
                vec![String::from("longfi")],
                vec![String::from("lename")],
            ]
        );
    }

    #[test]
    fn attach_next_prefix_never_pushes_word_past_row_width() {
        let line = InlineLine::new(vec![
            InlineRun::new("I ", (), BreakPolicy::AttachNext),
            InlineRun::new("abcde", (), BreakPolicy::Normal),
        ]);
        assert_eq!(
            texts(line.wrap_ranges(6)),
            vec![
                vec![String::from("I "), String::from("abcd")],
                vec![String::from("e")],
            ]
        );
    }

    #[test]
    fn min_width_keeps_attached_prefix_with_next_word() {
        let line = InlineLine::new(vec![
            InlineRun::new("ab ", (), BreakPolicy::Normal),
            InlineRun::new("I ", (), BreakPolicy::AttachNext),
            InlineRun::new("abcde fg", (), BreakPolicy::Normal),
            InlineRun::new("x y z", (), BreakPolicy::Unbreakable),
        ]);
        assert_eq!(line.min_width(), 7);
        for width in line.min_width()..12 {
            assert!(
                line.wrap_ranges(width)
                    .iter()
                    .all(|row| joined_text_width(row.iter().map(|run| run.text.as_str())) <= width),
                "row overflows width {width}"
            );
        }
    }

    #[test]
    fn preserves_run_metadata_across_wraps() {
        let line = InlineLine::new(vec![
            InlineRun::new("hello ", 1, BreakPolicy::Normal),
            InlineRun::new("world", 2, BreakPolicy::Normal),
        ]);
        let rows = line.wrap_ranges(7);
        assert_eq!(rows[0][0].meta, 1);
        assert_eq!(rows[1][0].meta, 2);
    }
}
