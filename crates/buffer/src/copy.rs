//! Selection copy: the text a selected run of display rows copies as.
//!
//! Rows group in two levels, each told by [`LineDecoration`]:
//!
//! - A *line* is a row and the rows joined to it, `soft_wrapped` or
//!   `copy_continuation`: the rows of a wrapped paragraph, of a table, of an
//!   image. Its first row's
//!   `source_text` stands for the whole line once every row of it is covered.
//!   A line covered in part copies the cells it covers instead.
//! - A *block* is a run of lines with `external_source_text`: a fenced code
//!   block, a block quote, a heading. A selection that covers all of it and
//!   copies text outside it too copies the external text, the block's
//!   markdown, so code keeps its fence and a quote its `>` only when copied
//!   whole along with the text around them. Blank rows around a block don't
//!   count as text outside it.
//!
//! A copy that is one word, with no whitespace in it, is that word as shown
//! rather than its line's `source_text`: a path in inline code copies without
//! its backticks even when it is all of its line.
//!
//! Lines are joined by newlines, and empty lines at either end of the copy
//! are dropped. Inside a line covered in part, a row joins the one above it
//! with a newline unless it is `soft_wrapped`.

use crate::buffer::{Buffer, LineDecoration, Span};
use crate::{cell_width, text};

/// One display row a selection reaches, and the cells it covers there.
struct CopyRow<'a> {
    text: &'a str,
    highlights: &'a [Span],
    decoration: &'a LineDecoration,
}

/// When a copy that covers a markdown block whole yields the block's
/// markdown rather than its text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BlockMarkdown {
    /// When the copy also holds text outside the block.
    #[default]
    AlongsideText,
    /// Always, as when yanking around a code block.
    Always,
}

/// Builds the copy of a selection fed to it one row at a time, top to bottom.
/// Rows may come from several passes, so a selection longer than one loaded
/// window can be copied window by window.
#[derive(Default)]
pub struct CopyRangeAccumulator {
    markdown: BlockMarkdown,
    out: String,
    /// Lines with text written to `out`.
    lines_written: usize,
    /// The first line written as shown, when that is one word.
    word: Option<String>,
    /// Empty lines held back until a line with text follows them.
    blank_lines: usize,
    /// The line collecting rows.
    line: Option<CopyLine>,
    /// The markdown block collecting lines, held until the selection shows
    /// whether it copies text past the block.
    block: Option<CopyBlock>,
}

impl CopyRangeAccumulator {
    pub fn new(markdown: BlockMarkdown) -> Self {
        Self {
            markdown,
            ..Self::default()
        }
    }

    /// Copy an inclusive run of rows. The cell bounds apply to the first
    /// and last row respectively. Adjacent rows supply only group metadata.
    pub fn push_rows<'a>(
        &mut self,
        lines: &[String],
        rows: std::ops::RangeInclusive<usize>,
        first_cell: usize,
        end_cell: usize,
        highlights_at: impl Fn(usize) -> Vec<Span>,
        decoration_at: impl Fn(usize) -> &'a LineDecoration,
    ) {
        let (first, last) = rows.clone().into_inner();
        for index in rows {
            let row = CopyRow {
                text: &lines[index],
                highlights: &highlights_at(index),
                decoration: decoration_at(index),
            };
            self.push_row(
                row,
                if index == first { first_cell } else { 0 },
                if index == last { end_cell } else { usize::MAX },
            );
            if let Some(line) = &mut self.line {
                if index == first && index > 0 {
                    line.partial_block |= decoration_at(index - 1).external_source_text.is_some();
                }
                if index == last && index + 1 < lines.len() {
                    let next = decoration_at(index + 1);
                    line.truncated = next.soft_wrapped || next.copy_continuation;
                    line.partial_block |= next.external_source_text.is_some();
                }
            }
        }
    }

    fn push_row(&mut self, copy_row: CopyRow<'_>, cell_start: usize, cell_end: usize) {
        let row = CoveredRow::new(copy_row, cell_start, cell_end);
        if row.decorative() {
            self.finish_line();
            if let Some(block) = &mut self.block {
                block.closed = true;
            }
            return;
        }
        match self.line.as_mut() {
            Some(line) if row.continues_line() => line.rows.push(row),
            _ => {
                self.finish_line();
                self.line = Some(CopyLine {
                    rows: vec![row],
                    truncated: false,
                    partial_block: false,
                });
            }
        }
    }

    pub fn finish(mut self) -> String {
        self.finish_line();
        self.flush_block(false);
        match self.word {
            Some(word) if self.lines_written == 1 => word,
            _ => self.out,
        }
    }

    fn finish_line(&mut self) {
        let Some(line) = self.line.take() else {
            return;
        };
        if line.external_source().is_some() {
            match &mut self.block {
                Some(block) if !block.closed => block.lines.push(line),
                _ => {
                    self.flush_block(true);
                    self.block = Some(CopyBlock {
                        lines: vec![line],
                        preceded: self.lines_written > 0,
                        closed: false,
                        blank_lines: 0,
                    });
                }
            }
            return;
        }
        let text = line.text();
        match &mut self.block {
            Some(block) if text.is_empty() => {
                block.closed = true;
                block.blank_lines += 1;
            }
            _ => {
                if !text.is_empty() {
                    self.flush_block(true);
                }
                self.write_text_line(&line, &text);
            }
        }
    }

    /// Writes the held block. `followed` is whether the selection copies
    /// text after it.
    fn flush_block(&mut self, followed: bool) {
        let Some(block) = self.block.take() else {
            return;
        };
        let beside_text = followed || block.preceded;
        let markdown = (beside_text || self.markdown == BlockMarkdown::Always)
            && block
                .lines
                .iter()
                .all(|line| !line.partial_block && line.covered());
        for line in &block.lines {
            match line.external_source() {
                Some(external) if markdown => self.write_line(external),
                _ => self.write_text_line(line, &line.text()),
            }
        }
        for _ in 0..block.blank_lines {
            self.write_line("");
        }
    }

    /// Writes `text`, the copy of `line` without its block's markdown.
    fn write_text_line(&mut self, line: &CopyLine, text: &str) {
        if self.lines_written == 0 {
            self.word = line.word();
        }
        self.write_line(text);
    }

    /// Writes `text` as the next line. Empty lines show only between lines
    /// with text, so a selection that spills into blank rows copies none.
    fn write_line(&mut self, text: &str) {
        if text.is_empty() {
            if self.lines_written > 0 {
                self.blank_lines += 1;
            }
            return;
        }
        if self.lines_written > 0 {
            for _ in 0..=self.blank_lines {
                self.out.push('\n');
            }
        }
        self.blank_lines = 0;
        self.out.push_str(text);
        self.lines_written += 1;
    }
}

/// A run of lines that copy as markdown when the selection covers them all
/// and copies text outside them too: a fenced code block, a block quote.
struct CopyBlock {
    lines: Vec<CopyLine>,
    /// Whether the selection copies text before the block.
    preceded: bool,
    /// Whether a line outside the block has ended it.
    closed: bool,
    /// Empty lines between the block and whatever comes next.
    blank_lines: usize,
}

/// A row and the rows joined to it.
struct CopyLine {
    rows: Vec<CoveredRow>,
    truncated: bool,
    partial_block: bool,
}

impl CopyLine {
    fn first(&self) -> &CoveredRow {
        &self.rows[0]
    }

    fn external_source(&self) -> Option<&str> {
        self.first().decoration.external_source_text.as_deref()
    }

    /// Whether the selection covers every selectable cell of the line.
    fn covered(&self) -> bool {
        !self.truncated
            && !self.first().continues_line()
            && self.rows.iter().all(CoveredRow::covered)
    }

    fn text(&self) -> String {
        let first = self.first();
        if let Some(source) = &first.decoration.atomic_source_text {
            return if self.rows.iter().any(CoveredRow::selects_any) {
                source.to_string()
            } else {
                String::new()
            };
        }
        if let Some(source) = first
            .decoration
            .source_text
            .as_ref()
            .filter(|_| self.covered())
        {
            return source.clone();
        }
        self.shown_text()
    }

    /// The covered text as shown, when it is one word.
    fn word(&self) -> Option<String> {
        if self.first().decoration.atomic_source_text.is_some() {
            return None;
        }
        let shown = self.shown_text();
        (!shown.is_empty() && !shown.contains(char::is_whitespace)).then_some(shown)
    }

    /// The covered cells of the rows, without the line's source.
    fn shown_text(&self) -> String {
        let mut out = String::new();
        let mut rows = self
            .rows
            .iter()
            .filter(|row| !(row.decoration.cell_selectable && row.chrome_only()))
            .peekable();
        while let Some(row) = rows.next() {
            row.write_cells(&mut out);
            if rows
                .peek()
                .is_some_and(|next| !next.decoration.soft_wrapped)
            {
                out.push('\n');
            }
        }
        out
    }
}

/// A display row and the cells a selection covers on it.
struct CoveredRow {
    text: String,
    highlights: Vec<Span>,
    decoration: LineDecoration,
    /// Cell ranges of the row that are not selectable.
    unselectable: Vec<(usize, usize)>,
    width: usize,
    cell_start: usize,
    cell_end: usize,
}

impl CoveredRow {
    fn new(row: CopyRow<'_>, cell_start: usize, cell_end: usize) -> Self {
        let width = text::byte_to_cell(row.text, row.text.len());
        Self {
            text: row.text.to_owned(),
            highlights: row.highlights.to_vec(),
            decoration: row.decoration.clone(),
            unselectable: collect_unselectable(row.highlights, width),
            width,
            cell_start,
            cell_end: cell_end.min(width),
        }
    }

    fn selectable(&self, cell: usize) -> bool {
        cell < self.width
            && !self
                .unselectable
                .iter()
                .any(|&(start, end)| start <= cell && cell < end)
    }

    /// Whether the row belongs to the line above it: a wrapped row, or one
    /// the renderer joined to it for copy.
    fn continues_line(&self) -> bool {
        self.decoration.copy_continuation || self.decoration.soft_wrapped
    }

    /// A decorative row that has nothing to copy: dropped with its newline.
    fn decorative(&self) -> bool {
        self.decoration.copy_excluded
            && self.decoration.source_text.is_none()
            && self.decoration.external_source_text.is_none()
            && self.chrome_only()
    }

    /// Whether every cell of the row is chrome. An empty row is not.
    fn chrome_only(&self) -> bool {
        self.width > 0 && !(0..self.width).any(|cell| self.selectable(cell))
    }

    /// Whether the selection covers every selectable cell of the row.
    fn covered(&self) -> bool {
        (0..self.width)
            .filter(|&cell| self.selectable(cell))
            .all(|cell| self.cell_start <= cell && cell < self.cell_end)
    }

    fn selects_any(&self) -> bool {
        (self.cell_start..self.cell_end).any(|cell| self.selectable(cell))
    }

    /// The selectable cells the selection covers. A row delimited by chrome,
    /// such as a table row, copies its cells apart, one tab between each.
    fn write_cells(&self, out: &mut String) {
        if !self.decoration.cell_selectable {
            write_cell_range(
                &self.text,
                &self.highlights,
                self.cell_start,
                self.cell_end,
                out,
            );
            return;
        }
        let mut cells = Vec::new();
        let mut cell = self.cell_start;
        while cell < self.cell_end {
            if !self.selectable(cell) {
                cell += 1;
                continue;
            }
            let start = cell;
            while cell < self.cell_end && self.selectable(cell) {
                cell += 1;
            }
            let mut text = String::new();
            write_cell_range(&self.text, &self.highlights, start, cell, &mut text);
            let text = text::trim_whitespace(&text);
            if !text.is_empty() {
                cells.push(text.to_owned());
            }
        }
        out.push_str(&cells.join("\t"));
    }
}

/// The copy of `[start, end)` in `buf`, see the module docs.
pub fn copy_byte_range(buf: &Buffer, start: usize, end: usize) -> String {
    if start >= end {
        return String::new();
    }
    let lines = buf.lines();
    let (start_row, start_cell) = byte_to_row_cell(lines, start);
    let (end_row, end_cell) = byte_to_row_cell(lines, end);
    let end_row = end_row.min(lines.len().saturating_sub(1));
    let last_selected = if end_cell == 0 && end_row > start_row {
        end_row - 1
    } else {
        end_row
    };

    let mut out = CopyRangeAccumulator::new(BlockMarkdown::default());
    if !lines.is_empty() {
        out.push_rows(
            lines,
            start_row..=last_selected,
            start_cell,
            if last_selected == end_row {
                end_cell
            } else {
                usize::MAX
            },
            |row| buf.highlights_at(row),
            |row| buf.decoration_at(row),
        );
    }
    out.finish()
}

fn byte_to_row_cell(lines: &[String], byte: usize) -> (usize, usize) {
    let mut acc = 0usize;
    for (row, line) in lines.iter().enumerate() {
        let row_end = acc + line.len();
        if byte <= row_end {
            let col_byte = byte.saturating_sub(acc).min(line.len());
            return (row, text::byte_to_cell(line, col_byte));
        }
        acc = row_end + 1;
    }
    let last_row = lines.len().saturating_sub(1);
    let last_cell = lines
        .last()
        .map(|line| text::byte_to_cell(line, line.len()))
        .unwrap_or(0);
    (last_row, last_cell)
}

pub(crate) fn collect_unselectable(highlights: &[Span], line_width: usize) -> Vec<(usize, usize)> {
    highlights
        .iter()
        .filter(|span| !span.meta.selectable)
        .filter_map(|span| {
            let start = (span.col_start as usize).min(line_width);
            let end = (span.col_end as usize).min(line_width);
            (end > start).then_some((start, end))
        })
        .collect()
}

/// The selectable graphemes of `line` in cells `[start, end)`, with each
/// `copy_as` span written once as its substitute.
fn write_cell_range(line: &str, highlights: &[Span], start: usize, end: usize, out: &mut String) {
    let mut emitted_copy_as: Vec<usize> = Vec::new();
    let mut col = 0usize;
    for grapheme in cell_width::graphemes(line) {
        let width = cell_width::text_width(grapheme);
        let grapheme_end = col.saturating_add(width);
        if grapheme_end <= start || col >= end {
            col = grapheme_end;
            continue;
        }
        let mut selectable = true;
        let mut copy_as_hit: Option<(usize, &str)> = None;
        for (idx, span) in highlights.iter().enumerate() {
            let s = span.col_start as usize;
            let e = span.col_end as usize;
            if grapheme_end <= s || col >= e {
                continue;
            }
            if !span.meta.selectable {
                selectable = false;
                break;
            }
            if let Some(s_str) = span.meta.copy_as.as_deref() {
                copy_as_hit = Some((idx, s_str));
            }
        }
        if selectable {
            match copy_as_hit {
                Some((idx, s)) if !emitted_copy_as.contains(&idx) => {
                    out.push_str(s);
                    emitted_copy_as.push(idx);
                }
                Some(_) => {}
                None => out.push_str(grapheme),
            }
        }
        col = grapheme_end;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::{BufId, SpanMeta};

    fn unselectable_meta() -> SpanMeta {
        SpanMeta::unselectable()
    }

    fn copy_as_meta(s: &str) -> SpanMeta {
        SpanMeta::copy_as(s)
    }

    fn hl_for_test() -> crate::theme::HlGroup {
        crate::theme::intern("Normal")
    }

    #[test]
    fn copy_byte_range_basic_text() {
        let mut buf = Buffer::new(BufId(1), Default::default());
        buf.set_all_lines(vec!["hello".into(), "world".into()]);
        assert_eq!(copy_byte_range(&buf, 0, 5), "hello");
        assert_eq!(copy_byte_range(&buf, 0, 11), "hello\nworld");
        assert_eq!(copy_byte_range(&buf, 6, 11), "world");
    }

    #[test]
    fn copy_skips_non_selectable_chrome() {
        let mut buf = Buffer::new(BufId(1), Default::default());
        buf.set_all_lines(vec!["│ hi".into()]);
        buf.add_highlight_group_with_meta(0, 0, 2, hl_for_test(), unselectable_meta());
        let line_bytes = "│ hi".len();
        assert_eq!(copy_byte_range(&buf, 0, line_bytes), "hi");
    }

    #[test]
    fn copy_excludes_decorative_rows_without_removing_content_blank_lines() {
        let mut buf = Buffer::new(BufId(1), Default::default());
        let text = "header\nfirst\n\nchrome\nsecond\nfooter";
        buf.set_all_lines(text.lines().map(str::to_owned).collect());
        for row in [0, 3, 5] {
            buf.add_highlight_group_with_meta(row, 0, 6, hl_for_test(), unselectable_meta());
            buf.set_decoration(
                row,
                LineDecoration {
                    copy_excluded: true,
                    ..Default::default()
                },
            );
        }
        assert_eq!(copy_byte_range(&buf, 0, text.len()), "first\n\nsecond");
        assert_eq!(copy_byte_range(&buf, 1, 6), "");
    }

    #[test]
    fn composed_copyable_content_overrides_decorative_row_exclusion() {
        let mut buf = Buffer::new(BufId(1), Default::default());
        buf.set_all_lines(vec!["icon body".into()]);
        buf.set_decoration(
            0,
            LineDecoration {
                copy_excluded: true,
                ..Default::default()
            },
        );
        buf.add_highlight_group_with_meta(0, 0, 5, hl_for_test(), unselectable_meta());
        assert_eq!(copy_byte_range(&buf, 0, 9), "body");
        assert_eq!(copy_byte_range(&buf, 0, 4), "");

        buf.add_highlight_group_with_meta(0, 5, 9, hl_for_test(), unselectable_meta());
        buf.set_decoration(
            0,
            LineDecoration {
                copy_excluded: true,
                source_text: Some("canonical body".into()),
                ..Default::default()
            },
        );
        assert_eq!(copy_byte_range(&buf, 0, 9), "canonical body");
    }

    #[test]
    fn decorative_rows_separate_external_source_groups() {
        let mut buf = Buffer::new(BufId(1), Default::default());
        let text = "first\nchrome\nsecond";
        buf.set_all_lines(text.lines().map(str::to_owned).collect());
        for (row, source) in [(0, "first"), (2, "second")] {
            buf.set_decoration(
                row,
                LineDecoration {
                    source_text: Some(source.into()),
                    external_source_text: Some(format!("```\n{source}\n```")),
                    ..Default::default()
                },
            );
        }
        buf.add_highlight_group_with_meta(1, 0, 6, hl_for_test(), unselectable_meta());
        buf.set_decoration(
            1,
            LineDecoration {
                copy_excluded: true,
                ..Default::default()
            },
        );
        assert_eq!(
            copy_byte_range(&buf, 0, text.len()),
            "```\nfirst\n```\n```\nsecond\n```"
        );
    }

    #[test]
    fn copy_applies_copy_as_substitution_once_per_span() {
        let mut buf = Buffer::new(BufId(1), Default::default());
        buf.set_all_lines(vec!["+ add".into()]);
        buf.add_highlight_group_with_meta(0, 0, 2, hl_for_test(), copy_as_meta(""));
        assert_eq!(copy_byte_range(&buf, 0, "+ add".len()), "add");
    }

    #[test]
    fn copy_uses_inner_source_text_when_selection_stays_inside_external_group() {
        let mut buf = Buffer::new(BufId(1), Default::default());
        buf.set_all_lines(vec!["echo hi".into(), "echo bye".into()]);
        buf.set_decoration(
            0,
            LineDecoration {
                source_text: Some("echo hi".into()),
                external_source_text: Some("```sh\necho hi".into()),
                ..Default::default()
            },
        );
        buf.set_decoration(
            1,
            LineDecoration {
                source_text: Some("echo bye".into()),
                external_source_text: Some("echo bye\n```".into()),
                ..Default::default()
            },
        );

        assert_eq!(
            copy_byte_range(&buf, 0, "echo hi\necho bye".len()),
            "echo hi\necho bye"
        );
    }

    #[test]
    fn copy_uses_external_source_text_when_selection_spans_external_group() {
        let mut buf = Buffer::new(BufId(1), Default::default());
        buf.set_all_lines(vec!["before".into(), "echo hi".into(), "echo bye".into()]);
        buf.set_decoration(
            1,
            LineDecoration {
                source_text: Some("echo hi".into()),
                external_source_text: Some("```sh\necho hi".into()),
                ..Default::default()
            },
        );
        buf.set_decoration(
            2,
            LineDecoration {
                source_text: Some("echo bye".into()),
                external_source_text: Some("echo bye\n```".into()),
                ..Default::default()
            },
        );

        assert_eq!(
            copy_byte_range(&buf, 0, "before\necho hi\necho bye".len()),
            "before\n```sh\necho hi\necho bye\n```"
        );
    }

    #[test]
    fn copy_uses_source_text_when_full_row_selected_unless_it_is_one_word() {
        let mut buf = Buffer::new(BufId(1), Default::default());
        buf.set_all_lines(vec!["a.rs b.rs".into(), "c.rs".into()]);
        for (row, source) in [(0, "`a.rs` b.rs"), (1, "`c.rs`")] {
            buf.set_decoration(
                row,
                LineDecoration {
                    source_text: Some(source.into()),
                    ..Default::default()
                },
            );
        }
        let second = "a.rs b.rs\n".len();
        assert_eq!(copy_byte_range(&buf, 0, second), "`a.rs` b.rs");
        assert_eq!(copy_byte_range(&buf, 1, 4), ".rs");
        assert_eq!(copy_byte_range(&buf, second, second + 4), "c.rs");
        assert_eq!(copy_byte_range(&buf, 0, second + 4), "`a.rs` b.rs\n`c.rs`");
    }

    #[test]
    fn copy_coalesces_copy_continuation_rows_via_source_text() {
        let mut buf = Buffer::new(BufId(1), Default::default());
        buf.set_all_lines(vec!["hello".into(), "world".into()]);
        buf.set_decoration(
            0,
            LineDecoration {
                source_text: Some("hello world".into()),
                ..Default::default()
            },
        );
        buf.set_decoration(
            1,
            LineDecoration {
                copy_continuation: true,
                ..Default::default()
            },
        );
        assert_eq!(copy_byte_range(&buf, 0, 11), "hello world");
    }

    #[test]
    fn copy_continuation_rows_keep_their_own_lines_without_source_text() {
        let mut buf = Buffer::new(BufId(1), Default::default());
        buf.set_all_lines(vec!["abc".into(), "def".into()]);
        buf.set_decoration(
            1,
            LineDecoration {
                copy_continuation: true,
                ..Default::default()
            },
        );
        assert_eq!(copy_byte_range(&buf, 0, 7), "abc\ndef");
    }

    #[test]
    fn copy_soft_wrap_without_source_text_emits_all_rows() {
        let mut buf = Buffer::new(BufId(1), Default::default());
        buf.set_all_lines(vec!["abc".into(), "def".into()]);
        buf.set_decoration(
            1,
            LineDecoration {
                soft_wrapped: true,
                ..Default::default()
            },
        );
        assert_eq!(copy_byte_range(&buf, 0, 7), "abcdef");
    }

    #[test]
    fn streaming_copy_preserves_external_source_group_across_pushes() {
        let mut buf = Buffer::new(BufId(1), Default::default());
        buf.set_all_lines(vec!["before".into(), "echo hi".into(), "echo bye".into()]);
        buf.set_decoration(
            1,
            LineDecoration {
                source_text: Some("echo hi".into()),
                external_source_text: Some("```sh\necho hi".into()),
                ..Default::default()
            },
        );
        buf.set_decoration(
            2,
            LineDecoration {
                source_text: Some("echo bye".into()),
                external_source_text: Some("echo bye\n```".into()),
                ..Default::default()
            },
        );

        let mut out = CopyRangeAccumulator::new(BlockMarkdown::default());
        for row in 0..3 {
            let line = buf.get_line(row).expect("line");
            let highlights = buf.highlights_at(row);
            out.push_row(
                CopyRow {
                    text: line,
                    highlights: &highlights,
                    decoration: buf.decoration_at(row),
                },
                0,
                text::byte_to_cell(line, line.len()),
            );
        }

        assert_eq!(
            out.finish(),
            copy_byte_range(&buf, 0, "before\necho hi\necho bye".len())
        );
    }

    /// A wrapped paragraph: its source on the first row, the next row joined
    /// to it.
    fn wrapped_paragraph() -> Buffer {
        let mut buf = Buffer::new(BufId(1), Default::default());
        buf.set_all_lines(vec!["alpha beta ".into(), "gamma".into()]);
        buf.set_decoration(
            0,
            LineDecoration {
                source_text: Some("alpha **beta** gamma".into()),
                ..Default::default()
            },
        );
        buf.set_decoration(
            1,
            LineDecoration {
                soft_wrapped: true,
                copy_continuation: true,
                ..Default::default()
            },
        );
        buf
    }

    #[test]
    fn wrapped_line_copies_source_only_when_covered_whole() {
        let buf = wrapped_paragraph();
        let whole = "alpha beta \ngamma".len();
        assert_eq!(copy_byte_range(&buf, 0, whole), "alpha **beta** gamma");
        assert_eq!(copy_byte_range(&buf, 0, whole - 2), "alpha beta gam");
        assert_eq!(copy_byte_range(&buf, 0, "alpha beta ".len()), "alpha beta ");
    }

    /// A table: chrome borders and padding, cells delimited by chrome, the
    /// markdown source on the first row.
    fn table() -> Buffer {
        let mut buf = Buffer::new(BufId(1), Default::default());
        let rows = [
            "┏━━━━━┳━━━━━┓",
            "┃ a b ┃ c   ┃",
            "┃ d   ┃ e f ┃",
            "┗━━━━━┻━━━━━┛",
        ];
        buf.set_all_lines(rows.iter().map(|row| row.to_string()).collect());
        for row in [0, 3] {
            buf.add_highlight_group_with_meta(row, 0, 13, hl_for_test(), unselectable_meta());
        }
        for row in [1, 2] {
            for (start, end) in [(0, 2), (5, 8), (9, 13)] {
                buf.add_highlight_group_with_meta(
                    row,
                    start,
                    end,
                    hl_for_test(),
                    unselectable_meta(),
                );
            }
        }
        for row in 0..4 {
            buf.set_decoration(
                row,
                LineDecoration {
                    cell_selectable: true,
                    copy_continuation: row > 0,
                    source_text: (row == 0).then(|| "| a b | c |\n| d | e f |".into()),
                    ..Default::default()
                },
            );
        }
        buf
    }

    #[test]
    fn table_copies_source_whole_and_tab_separated_cells_in_part() {
        let buf = table();
        let text = buf.text();
        assert_eq!(
            copy_byte_range(&buf, 0, text.len()),
            "| a b | c |\n| d | e f |"
        );
        let second = text.find("┃ d").unwrap();
        assert_eq!(copy_byte_range(&buf, 0, second), "a b\tc");
        let from = text.find("a b").unwrap();
        let to = text.find("e f").unwrap() + 1;
        assert_eq!(copy_byte_range(&buf, from, to), "a b\tc\nd\te");
    }

    /// Prose, then a two-line fenced code block.
    fn prose_and_code() -> Buffer {
        let mut buf = Buffer::new(BufId(1), Default::default());
        buf.set_all_lines(vec!["before".into(), "echo hi".into(), "echo bye".into()]);
        for (row, source, external) in [
            (1, "echo hi", "```sh\necho hi"),
            (2, "echo bye", "echo bye\n```"),
        ] {
            buf.set_decoration(
                row,
                LineDecoration {
                    source_text: Some(source.into()),
                    external_source_text: Some(external.into()),
                    ..Default::default()
                },
            );
        }
        buf
    }

    #[test]
    fn code_keeps_its_fence_only_when_copied_whole() {
        let buf = prose_and_code();
        assert_eq!(
            copy_byte_range(&buf, 0, "before\necho hi\n".len()),
            "before\necho hi"
        );
        assert_eq!(
            copy_byte_range(&buf, 2, "before\necho hi\necho b".len()),
            "fore\necho hi\necho b"
        );
    }
}
