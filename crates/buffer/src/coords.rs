//! Source ↔ display coordinate mapping.
//!
//! [`ProjectionMaps`] maps source bytes to display rows for parsers whose
//! display differs from their source (e.g. the prompt's attachment markers
//! expanding to `[label]`). Each display row shows one source line, or the
//! part of one after shown text breaks it, and each display char stands for
//! one source char except where a source char expands or text is shown that
//! is not in the source. Rows hold only what is local to them, so an edit
//! re-projects the rows it touched and leaves the others as they are.
//! Buffers without maps
//! fall through to identity walks of `Buffer::lines()` inside
//! [`Buffer::display_cursor_pos`] / [`Buffer::byte_at_display_pos`]. Columns
//! here count display chars; `Buffer` converts them to and from terminal cells.

use crate::buffer::{Buffer, SelectionRange};
use crate::{cell_width, text};

/// How one display row shows its source line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RowProjection {
    /// Source byte where the row starts.
    pub source_start: usize,
    /// Whether the row goes on with the line of the row before, after shown
    /// text broke it, rather than starting a line after a newline.
    pub continues: bool,
    /// Whether a parse can start over at this row, without the rows before.
    pub restart: bool,
    /// Source chars shown as more or fewer than one display char, in order:
    /// `(byte offset in the row, display chars)`.
    pub expansions: Vec<(usize, usize)>,
    /// Display chars shown before the source char at a byte offset in the
    /// row that are not in the source, in order: `(byte offset in the row,
    /// display chars)`.
    pub inserts: Vec<(usize, usize)>,
}

/// One [`RowProjection`] per display row.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProjectionMaps {
    rows: Vec<RowProjection>,
}

impl ProjectionMaps {
    pub fn new(rows: Vec<RowProjection>) -> Self {
        Self { rows }
    }

    pub fn rows(&self) -> &[RowProjection] {
        &self.rows
    }

    /// The row that holds `source_byte`. The byte where shown text breaks a
    /// line stays on the row before that text.
    pub fn row_at(&self, source_byte: usize) -> usize {
        let mut index = self
            .rows
            .partition_point(|row| row.source_start <= source_byte)
            .saturating_sub(1);
        while index > 0
            && self.rows[index].continues
            && self.rows[index].source_start == source_byte
        {
            index -= 1;
        }
        index
    }

    /// The source bytes row `index` shows.
    fn row_range(&self, source: &str, index: usize) -> std::ops::Range<usize> {
        let start = self.rows[index].source_start.min(source.len());
        let end = match self.rows.get(index + 1) {
            Some(next) if next.continues => next.source_start,
            Some(next) => next.source_start.saturating_sub(1),
            None => source.len(),
        };
        start..end.clamp(start, source.len())
    }

    /// The display column of source byte `byte` on row `index`, before the
    /// text shown at that byte, or after it with `after_inserts`.
    fn col_at(&self, source: &str, index: usize, byte: usize, after_inserts: bool) -> usize {
        let row = &self.rows[index];
        let start = row.source_start.min(byte);
        let at = byte - start;
        let mut col = text::slice(source, start..byte).chars().count();
        for &(_, display) in row.expansions.iter().take_while(|(o, _)| *o < at) {
            col = col + display - 1;
        }
        col += row
            .inserts
            .iter()
            .take_while(|(o, _)| *o < at || (after_inserts && *o == at))
            .map(|(_, display)| display)
            .sum::<usize>();
        col
    }

    /// The last row at or before the one holding `source_byte` where a parse
    /// can start over.
    pub fn restart_row_at(&self, source_byte: usize) -> Option<usize> {
        let rows = &self.rows[..self.rows.len().min(self.row_at(source_byte) + 1)];
        rows.iter().rposition(|row| row.restart)
    }

    /// Replace `range` of rows with `rows`, moving the lines of the rows after
    /// by `shift` source bytes.
    pub fn splice(
        &mut self,
        range: std::ops::Range<usize>,
        rows: Vec<RowProjection>,
        shift: isize,
    ) {
        let kept = range.start + rows.len();
        self.rows.splice(range, rows);
        for row in &mut self.rows[kept..] {
            row.source_start = row.source_start.saturating_add_signed(shift);
        }
    }

    /// Map a source byte offset to a display `(row, col)` pair. `col` is in
    /// display chars; `Buffer::display_cursor_pos` converts it to cells for
    /// callers.
    pub fn cursor_pos(&self, source: &str, src_byte: usize) -> (usize, usize) {
        if self.rows.is_empty() {
            return (0, 0);
        }
        let src_byte = text::snap(source, src_byte);
        let index = self.row_at(src_byte);
        (index, self.col_at(source, index, src_byte, false))
    }

    /// The display columns the source bytes `range` show at, by row, as
    /// `(row, cols)`. Text shown at either end is outside them.
    pub fn display_ranges(
        &self,
        source: &str,
        range: std::ops::Range<usize>,
    ) -> Vec<(usize, std::ops::Range<usize>)> {
        let (start, end) = (
            text::snap(source, range.start),
            text::snap(source, range.end),
        );
        if self.rows.is_empty() || start >= end {
            return Vec::new();
        }
        (self.row_at(start)..=self.row_at(end))
            .filter_map(|index| {
                let row = self.row_range(source, index);
                let (from, to) = (start.max(row.start), end.min(row.end));
                let cols =
                    self.col_at(source, index, from, true)..self.col_at(source, index, to, false);
                (from < to && !cols.is_empty()).then_some((index, cols))
            })
            .collect()
    }

    /// Map a display `(row, col)` (display chars within the row) to a source
    /// byte offset. A column inside an expanded char maps to its start, and
    /// one inside shown text to the byte it is shown at.
    pub fn byte_at(&self, source: &str, row: usize, col: usize) -> usize {
        let Some(index) = self.rows.len().checked_sub(1).map(|last| row.min(last)) else {
            return 0;
        };
        let std::ops::Range { start, end } = self.row_range(source, index);
        let mut expansions = self.rows[index].expansions.iter().peekable();
        let mut inserts = self.rows[index].inserts.iter().peekable();
        let mut display = 0;
        for (offset, _) in text::slice(source, start..end).char_indices() {
            while let Some(&(_, width)) = inserts.next_if(|(at, _)| *at == offset) {
                if col < display + width {
                    return start + offset;
                }
                display += width;
            }
            let width = match expansions.next_if(|(at, _)| *at == offset) {
                Some(&(_, width)) => width,
                None => 1,
            };
            if width > 0 && col < display + width {
                return start + offset;
            }
            display += width;
        }
        end
    }
}

/// Per-row visual-mode selection ranges for a source byte range.
///
/// Routes through `buf.display_cursor_pos` so it works identically for buffers
/// with and without a `ProjectionMaps`. Caller passes already-snapped source
/// byte offsets; this helper does no further snapping.
///
/// Paints one virtual cell when a row is included in the selection but has
/// nothing to highlight on its own (empty middle row, empty start row whose
/// selection extends past it, end-of-line cursor past the last char). This
/// mirrors vim's visible-newline behavior so multi-line selections always show
/// the empty rows as part of the range.
///
/// For rows that contain only non-selectable chrome (e.g. a thinking-block
/// gutter `│ ` or a user-block padding space), the virtual cell is placed
/// *after* the chrome so the selection highlight doesn't paint over it.
pub fn byte_range_to_row_ranges(
    buf: &Buffer,
    start_byte: usize,
    end_byte: usize,
) -> Vec<SelectionRange> {
    if start_byte >= end_byte {
        return Vec::new();
    }
    let (start_row, start_col) = buf.display_cursor_pos(start_byte);
    let (end_row, end_col) = buf.display_cursor_pos(end_byte);
    let mut ranges = Vec::with_capacity(end_row - start_row + 1);
    for row in start_row..=end_row {
        let line = buf.get_line(row).unwrap_or_default();
        let line_width = cell_width::text_width(line);
        let mut cs = if row == start_row { start_col } else { 0 };
        let mut ce = if row == end_row {
            if end_col > line_width {
                line_width + 1
            } else {
                end_col
            }
        } else {
            line_width
        };
        // A row that's part of the selection but has no selectable text gets a
        // one-cell virtual span placed after any leading non-selectable chrome
        // (gutter, padding) so the highlight doesn't paint over chrome cells.
        if !range_contains_selectable(buf, row, 0, line_width) {
            let chrome_end = last_non_selectable_end(buf, row, line_width);
            cs = cs.max(chrome_end);
            ce = cs + 1;
        }
        ranges.push(SelectionRange {
            line: row,
            col_start: cs as u16,
            col_end: ce as u16,
        });
    }
    ranges
}

/// True if any column in `[col_start, col_end)` on `row` is selectable.
/// Unstyled cells (not covered by any highlight span) are implicitly
/// selectable. Empty ranges always return `false`.
pub fn range_contains_selectable(
    buf: &Buffer,
    row: usize,
    col_start: usize,
    col_end: usize,
) -> bool {
    let line = buf.get_line(row).unwrap_or_default();
    let line_width = cell_width::text_width(line);
    if col_start >= col_end || line_width == 0 {
        return false;
    }
    let highlights = buf.highlights_at(row);
    let mut unselectable = vec![false; line_width];
    for span in highlights {
        if !span.meta.selectable {
            for i in span.col_start as usize..span.col_end as usize {
                if i < unselectable.len() {
                    unselectable[i] = true;
                }
            }
        }
    }
    for cell in unselectable
        .iter()
        .take(col_end.min(line_width))
        .skip(col_start)
    {
        if !cell {
            return true;
        }
    }
    false
}

/// The largest `col_end` among non-selectable spans on `row`, clamped to the
/// row display width. Returns `0` when there is no non-selectable span.
pub fn last_non_selectable_end(buf: &Buffer, row: usize, line_width: usize) -> usize {
    let highlights = buf.highlights_at(row);
    let mut max_end = 0;
    for span in highlights {
        if !span.meta.selectable {
            max_end = max_end.max(span.col_end as usize);
        }
    }
    max_end.min(line_width)
}

/// Snap `col` (display cell on `row`) to the nearest selectable cell.
pub fn snap_col_to_selectable(buf: &Buffer, row: usize, col: usize) -> usize {
    let Some(line) = buf.get_line(row) else {
        return col;
    };
    let line_width = text::byte_to_cell(line, line.len());
    if line_width == 0 {
        return col;
    }
    let highlights = buf.highlights_at(row);
    let unselectable = crate::copy::collect_unselectable(&highlights, line_width);
    let is_selectable =
        |c: usize| c < line_width && !unselectable.iter().any(|(s, e)| c >= *s && c < *e);
    if is_selectable(col) {
        return col;
    }
    for c in (col + 1)..line_width {
        if is_selectable(c) {
            return c;
        }
    }
    if col > 0 {
        for c in (0..col.min(line_width)).rev() {
            if is_selectable(c) {
                return c;
            }
        }
    }
    col
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::buffer::{BufCreateOpts, BufId, Buffer};

    #[test]
    fn selection_paints_one_cell_on_empty_middle_row() {
        // Source "aaa\n\nccc": row 1 is empty. Selecting bytes 0..8 spans all
        // three rows. The empty middle row must still appear in the highlight
        // as a 1-cell virtual span at col 0; otherwise the gap looks like a
        // selection break.
        let mut buf = Buffer::new(BufId(0), BufCreateOpts::default());
        buf.set_source("aaa\n\nccc".into());
        buf.set_all_lines(vec!["aaa".into(), "".into(), "ccc".into()]);
        let ranges = byte_range_to_row_ranges(&buf, 0, 8);
        assert_eq!(ranges.len(), 3);
        assert_eq!((ranges[0].col_start, ranges[0].col_end), (0, 3));
        assert_eq!((ranges[1].col_start, ranges[1].col_end), (0, 1));
        assert_eq!((ranges[2].col_start, ranges[2].col_end), (0, 3));
    }

    #[test]
    fn selection_paints_one_cell_on_empty_start_row() {
        // Selection begins on an empty row and extends into the next row.
        let mut buf = Buffer::new(BufId(0), BufCreateOpts::default());
        buf.set_source("\nbbb".into());
        buf.set_all_lines(vec!["".into(), "bbb".into()]);
        let ranges = byte_range_to_row_ranges(&buf, 0, 3);
        assert_eq!(ranges.len(), 2);
        assert_eq!((ranges[0].col_start, ranges[0].col_end), (0, 1));
        assert_eq!((ranges[1].col_start, ranges[1].col_end), (0, 2));
    }

    #[test]
    fn selection_paints_virtual_cell_after_chrome_on_empty_middle_row() {
        // Thinking-block empty line: gutter "│ " is non-selectable chrome.
        // Selecting across the block should place the virtual cell after the
        // gutter so the bar itself doesn't receive the visual bg.
        let mut buf = Buffer::new(BufId(0), BufCreateOpts::default());
        buf.set_all_lines(vec!["│ hello".into(), "│ ".into(), "│ world".into()]);
        buf.add_highlight_group_with_meta(
            1,
            0,
            2,
            crate::theme::intern("Normal"),
            crate::buffer::SpanMeta::unselectable(),
        );
        // "│ hello" = 9 bytes + newline + "│ " = 4 bytes + newline + "│ world" = 9 bytes
        // Total bytes = 9 + 1 + 4 + 1 + 9 = 24. Select all: 0..24.
        let ranges = byte_range_to_row_ranges(&buf, 0, 24);
        assert_eq!(ranges.len(), 3);
        // Row 0: content row, normal range.
        assert_eq!((ranges[0].col_start, ranges[0].col_end), (0, 7));
        // Row 1: empty chrome-only row; virtual span placed after the 2-char gutter.
        assert_eq!((ranges[1].col_start, ranges[1].col_end), (2, 3));
        // Row 2: end row.
        assert_eq!((ranges[2].col_start, ranges[2].col_end), (0, 7));
    }

    #[test]
    fn selection_paints_virtual_cell_after_padding_on_user_empty_row() {
        // User-block blank row: one padding space is non-selectable chrome.
        let mut buf = Buffer::new(BufId(0), BufCreateOpts::default());
        buf.set_all_lines(vec![" hello ".into(), " ".into(), " world ".into()]);
        buf.add_highlight_group_with_meta(
            1,
            0,
            1,
            crate::theme::intern("Normal"),
            crate::buffer::SpanMeta::unselectable(),
        );
        // " hello " = 7 bytes + newline + " " = 1 byte + newline + " world " = 7 bytes
        // Total = 7 + 1 + 1 + 1 + 7 = 17.
        let ranges = byte_range_to_row_ranges(&buf, 0, 17);
        assert_eq!(ranges.len(), 3);
        assert_eq!((ranges[0].col_start, ranges[0].col_end), (0, 7));
        // Virtual span after the 1-char padding.
        assert_eq!((ranges[1].col_start, ranges[1].col_end), (1, 2));
        assert_eq!((ranges[2].col_start, ranges[2].col_end), (0, 7));
    }

    #[test]
    fn selection_does_not_override_chrome_on_start_row_with_no_selectable_cells() {
        // Selection starts on an empty chrome-only row and extends down.
        // The virtual span should be after the chrome, not at col 0.
        let mut buf = Buffer::new(BufId(0), BufCreateOpts::default());
        buf.set_all_lines(vec!["│ ".into(), "│ content".into()]);
        buf.add_highlight_group_with_meta(
            0,
            0,
            3,
            crate::theme::intern("Normal"),
            crate::buffer::SpanMeta::unselectable(),
        );
        // "│ " = 4 bytes + newline + "│ content" = 11 bytes. Total = 16.
        let ranges = byte_range_to_row_ranges(&buf, 0, 16);
        assert_eq!(ranges.len(), 2);
        // Start row (also middle row): virtual span after gutter.
        assert_eq!((ranges[0].col_start, ranges[0].col_end), (2, 3));
        assert_eq!((ranges[1].col_start, ranges[1].col_end), (0, 9));
    }

    #[test]
    fn selection_ranges_use_display_cells_for_wide_chars() {
        let mut buf = Buffer::new(BufId(0), BufCreateOpts::default());
        buf.set_source("a\n你b".into());
        buf.set_all_lines(vec!["a".into(), "你b".into()]);

        let ranges = byte_range_to_row_ranges(&buf, 0, "a\n你b".len());
        assert_eq!(ranges.len(), 2);
        assert_eq!((ranges[0].col_start, ranges[0].col_end), (0, 1));
        assert_eq!((ranges[1].col_start, ranges[1].col_end), (0, 3));
    }

    #[test]
    fn virtual_span_after_chrome_uses_display_cells() {
        let mut buf = Buffer::new(BufId(0), BufCreateOpts::default());
        buf.set_all_lines(vec!["你 ".into(), "done".into()]);
        buf.add_highlight_group_with_meta(
            0,
            0,
            3,
            crate::theme::intern("Normal"),
            crate::buffer::SpanMeta::unselectable(),
        );

        let ranges = byte_range_to_row_ranges(&buf, 0, "你 \ndone".len());
        assert_eq!(ranges.len(), 2);
        assert_eq!((ranges[0].col_start, ranges[0].col_end), (3, 4));
        assert_eq!((ranges[1].col_start, ranges[1].col_end), (0, 4));
    }

    #[test]
    fn projection_maps_round_trip_through_expansion() {
        // Source "a<M>b\nc": the marker shows as "[X]" (3 display chars).
        let marker_len = '\u{FFFC}'.len_utf8();
        let source = "a\u{FFFC}b\nc";
        let maps = ProjectionMaps::new(vec![
            RowProjection {
                source_start: 0,
                restart: true,
                expansions: vec![(1, 3)],
                ..Default::default()
            },
            RowProjection {
                source_start: 2 + marker_len + 1,
                restart: true,
                ..Default::default()
            },
        ]);
        let b_byte = 1 + marker_len;
        assert_eq!(maps.cursor_pos(source, b_byte), (0, 4));
        assert_eq!(maps.byte_at(source, 0, 4), b_byte);
        assert_eq!(
            maps.byte_at(source, 0, 2),
            1,
            "inside the label is its start"
        );
        assert_eq!(
            maps.byte_at(source, 0, 99),
            b_byte + 1,
            "past the end is the line end"
        );
        assert_eq!(maps.cursor_pos(source, source.len()), (1, 1));
        assert_eq!(maps.byte_at(source, 1, 0), source.len() - 1);
    }

    #[test]
    fn shown_text_moves_display_columns_and_breaks_rows_without_holding_the_cursor() {
        // Source "ab\ncd" shows "XY" before "b" and "P\nQ" before "d":
        // rows "aXYb", "cP" and "Qd".
        let source = "ab\ncd";
        let maps = ProjectionMaps::new(vec![
            RowProjection {
                source_start: 0,
                inserts: vec![(1, 2)],
                ..Default::default()
            },
            RowProjection {
                source_start: 3,
                inserts: vec![(1, 1)],
                ..Default::default()
            },
            RowProjection {
                source_start: 4,
                continues: true,
                inserts: vec![(0, 1)],
                ..Default::default()
            },
        ]);
        assert_eq!(maps.cursor_pos(source, 1), (0, 1), "before the shown text");
        assert_eq!(maps.cursor_pos(source, 2), (0, 4));
        assert_eq!(maps.cursor_pos(source, 4), (1, 1), "before the shown rows");
        assert_eq!(maps.cursor_pos(source, 5), (2, 2));
        assert_eq!(maps.byte_at(source, 0, 2), 1, "shown text maps to its byte");
        assert_eq!(maps.byte_at(source, 0, 3), 1);
        assert_eq!(maps.byte_at(source, 1, 9), 4);
        assert_eq!(maps.byte_at(source, 2, 0), 4);
        assert_eq!(maps.byte_at(source, 2, 1), 4);
        assert_eq!(maps.byte_at(source, 2, 2), 5);
        assert_eq!(
            maps.display_ranges(source, 0..5),
            [(0, 0..4), (1, 0..1), (2, 1..2)],
            "text shown at the ends is left out"
        );
        assert_eq!(maps.display_ranges(source, 4..5), [(2, 1..2)]);
    }
}
