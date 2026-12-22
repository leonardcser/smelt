//! Wrap layout: a derived view that maps a buffer's logical lines onto visual rows.
//!
//! `WrappedLayout` is a pure function of (logical lines, width, wrap-enabled).
//! It records the byte ranges each logical row breaks into and the first visual
//! row index for each logical row, so renderers can iterate visual rows without
//! mutating the buffer and so coordinate translations (logical ↔ visual) are
//! single-source.

use crate::buffer::Buffer;
use crate::cell_width;
use crate::wrap::visit_line_ranges;

/// Mapping from logical lines to visual rows at a specific width.
#[derive(Clone, Debug, Default)]
pub struct WrappedLayout {
    /// One byte range per visual row, relative to its logical line.
    chunks: Vec<(usize, usize)>,
    /// `row_starts[crow]` is the absolute visual-row index of the first chunk
    /// of logical row `crow`.
    row_starts: Vec<usize>,
    /// Widest chunk for each logical row, in terminal cells.
    row_max_widths: Vec<u16>,
    /// Widest visual row, in terminal cells. Drives horizontal scroll math:
    /// callers clamp `scroll_left` to `max_row_width - viewport_cols` so the
    /// content never pans past its rightmost cell. Pre-formatted (non-wrapped)
    /// rows can exceed the viewport - that's exactly what `scroll_left` is for.
    max_row_width: u16,
}

impl WrappedLayout {
    /// Build a layout for `lines` at `width`. When `wrap` is false every logical
    /// row contributes exactly one identity chunk regardless of width.
    pub fn from_lines(lines: &[String], width: u16, wrap: bool) -> Self {
        Self::from_lines_with(lines, width, |_| wrap, false)
    }

    /// Build a layout that reserves an extra empty visual row when a wrapped row
    /// ends exactly at the right edge. Caret-style inputs use this so an
    /// end-of-line cursor has a visible cell; display-only panes should use
    /// [`Self::from_lines`] to avoid inserting blank rows into content.
    pub fn from_lines_with_cursor_padding(lines: &[String], width: u16, wrap: bool) -> Self {
        Self::from_lines_with(lines, width, |_| wrap, true)
    }

    /// Build a layout against `buf`'s lines, consulting each row's
    /// `decoration_at(row).pre_formatted` flag. Pre-formatted rows always
    /// contribute an identity chunk so the producer's layout (parser output,
    /// markdown tables, diff hunks) is preserved verbatim.
    pub fn from_buffer(buf: &Buffer, width: u16, wrap: bool) -> Self {
        Self::from_buffer_with(buf, width, wrap, false)
    }

    /// Like [`Self::from_buffer`], but reserves a visual cursor row after full-width
    /// wrapped rows. This is for editable prompt-style windows, not generic
    /// display panes.
    pub fn from_buffer_with_cursor_padding(buf: &Buffer, width: u16, wrap: bool) -> Self {
        Self::from_buffer_with(buf, width, wrap, true)
    }

    fn from_buffer_with(
        buf: &Buffer,
        width: u16,
        wrap: bool,
        reserve_full_width_cursor_row: bool,
    ) -> Self {
        let _perf = smelt_perf::perf::begin("wrap_layout:from_buffer");
        Self::from_lines_with(
            buf.lines(),
            width,
            |row| wrap && !buf.decoration_at(row).pre_formatted,
            reserve_full_width_cursor_row,
        )
    }

    fn from_lines_with<F: Fn(usize) -> bool>(
        lines: &[String],
        width: u16,
        row_wraps: F,
        reserve_full_width_cursor_row: bool,
    ) -> Self {
        let mut layout = Self::layout_rows(lines, width, row_wraps, reserve_full_width_cursor_row);
        layout.ensure_nonempty();
        layout
    }

    fn ensure_nonempty(&mut self) {
        if self.chunks.is_empty() {
            self.chunks.push((0, 0));
            self.row_starts.push(0);
            self.row_max_widths.push(0);
        }
    }

    fn layout_rows(
        lines: &[String],
        width: u16,
        wraps: impl Fn(usize) -> bool,
        cursor_padding: bool,
    ) -> Self {
        let mut chunks = Vec::with_capacity(lines.len());
        let mut row_starts = Vec::with_capacity(lines.len());
        let mut row_max_widths = Vec::with_capacity(lines.len());
        let mut max_row_width = 0;
        for (row, line) in lines.iter().enumerate() {
            row_starts.push(chunks.len());
            let row_max = if wraps(row) {
                let mut widest = 0;
                let mut last = 0;
                visit_line_ranges(line, width as usize, |start, end| {
                    chunks.push((start, end));
                    last = cell_width::text_width_u16(crate::text::slice(line, start..end));
                    widest = widest.max(last);
                });
                if cursor_padding && width > 0 && last >= width {
                    chunks.push((line.len(), line.len()));
                }
                widest
            } else {
                chunks.push((0, line.len()));
                cell_width::text_width_u16(line)
            };
            max_row_width = max_row_width.max(row_max);
            row_max_widths.push(row_max);
        }
        Self {
            chunks,
            row_starts,
            row_max_widths,
            max_row_width,
        }
    }

    /// Re-lay out the logical rows `old` became, `old.start..new_end` of
    /// `buf`, keeping every other row's layout. `cursor_padding` is as in
    /// [`Self::from_buffer_with_cursor_padding`].
    pub fn replace_rows_from_buffer(
        &mut self,
        buf: &Buffer,
        old: std::ops::Range<usize>,
        new_end: usize,
        width: u16,
        wrap: bool,
        cursor_padding: bool,
    ) {
        let rows = self.logical_count();
        let start = old.start.min(rows);
        let old_end = old.end.clamp(start, rows);
        let new_end = new_end.clamp(start, buf.line_count());
        let changed = Self::layout_rows(
            buf.get_lines(start, new_end),
            width,
            |row| wrap && !buf.decoration_at(start + row).pre_formatted,
            cursor_padding,
        );
        let first = self.row_start(start).unwrap_or(self.visual_count());
        let end = self.row_start(old_end).unwrap_or(self.visual_count());
        let shift = changed.visual_count() as isize - (end - first) as isize;
        let removed_max = self.row_max_widths[start..old_end].contains(&self.max_row_width);
        self.chunks.splice(first..end, changed.chunks);
        self.row_max_widths
            .splice(start..old_end, changed.row_max_widths);
        self.row_starts.splice(
            start..old_end,
            changed.row_starts.into_iter().map(|row| first + row),
        );
        if shift != 0 {
            for row_start in &mut self.row_starts[new_end..] {
                *row_start = row_start.saturating_add_signed(shift);
            }
        }
        self.ensure_nonempty();
        self.max_row_width = if removed_max && changed.max_row_width < self.max_row_width {
            self.row_max_widths.iter().copied().max().unwrap_or(0)
        } else {
            self.max_row_width.max(changed.max_row_width)
        };
    }

    pub fn visual_count(&self) -> usize {
        self.chunks.len()
    }

    pub fn logical_count(&self) -> usize {
        self.row_starts.len()
    }

    /// Widest visual row in terminal cells. Used to clamp `scroll_left` so
    /// horizontal pan stops at the last content column.
    pub fn max_row_width(&self) -> u16 {
        self.max_row_width
    }

    /// Visual-row slices of `lines`. One iteration step per visual row, in order.
    pub fn visual_lines<'a>(&'a self, lines: &'a [String]) -> impl Iterator<Item = &'a str> + 'a {
        (0..self.logical_count()).flat_map(move |row| {
            let line = lines.get(row).map(String::as_str).unwrap_or("");
            self.chunks_of(row)
                .iter()
                .map(move |&(s, e)| crate::text::slice(line, s..e))
        })
    }

    /// Random-access visual-row lookup. `None` when `vrow >= visual_count`.
    pub fn visual_line<'a>(&self, lines: &'a [String], vrow: usize) -> Option<&'a str> {
        let (crow, _) = self.logical_at_visual(vrow)?;
        let (s, e) = self.chunks[vrow];
        lines.get(crow).map(|l| crate::text::slice(l, s..e))
    }

    /// Byte ranges for the chunks of logical row `crow`.
    pub fn chunks_of(&self, crow: usize) -> &[(usize, usize)] {
        let Some(start) = self.row_start(crow) else {
            return &[];
        };
        &self.chunks[start..self.row_start(crow + 1).unwrap_or(self.visual_count())]
    }

    /// First visual-row index of logical row `crow`.
    pub fn row_start(&self, crow: usize) -> Option<usize> {
        self.row_starts.get(crow).copied()
    }

    /// Reverse-map a visual row to `(logical_row, chunk_idx)`.
    pub fn logical_at_visual(&self, vrow: usize) -> Option<(usize, usize)> {
        if vrow >= self.visual_count() {
            return None;
        }
        if self.logical_count() == self.visual_count() {
            return Some((vrow, 0));
        }
        let crow = self
            .row_starts
            .partition_point(|&s| s <= vrow)
            .saturating_sub(1);
        let chunk_idx = vrow - self.row_starts[crow];
        Some((crow, chunk_idx))
    }

    /// Project a logical `(row, byte_col)` to its visual `(row, byte_col)`. The
    /// returned column is the byte offset inside the visual row's content (still
    /// pre-`byte_to_cell`). Out-of-range inputs clamp to the last chunk.
    pub fn visual_for_logical(&self, crow: usize, byte_col: usize) -> (usize, usize) {
        let chunks = self.chunks_of(crow);
        if chunks.is_empty() {
            return (0, 0);
        }
        for (i, &(s, e)) in chunks.iter().enumerate() {
            if byte_col < e || (s == e && byte_col == s) {
                let new_col = byte_col.saturating_sub(s);
                return (self.row_starts[crow] + i, new_col);
            }
        }
        let last = chunks.len() - 1;
        let (ls, le) = chunks[last];
        (self.row_starts[crow] + last, le - ls)
    }

    /// Project a visual `(row, byte_col_in_visual)` back to a logical
    /// `(row, byte_col)`. Out-of-range visual row falls back to the buffer's
    /// last logical row.
    pub fn logical_for_visual(&self, vrow: usize, byte_col: usize) -> (usize, usize) {
        let Some((crow, _)) = self.logical_at_visual(vrow) else {
            return (self.logical_count().saturating_sub(1), 0);
        };
        let (s, _) = self.chunks[vrow];
        (crow, s + byte_col)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn wrap_disabled_is_identity() {
        let ls = lines(&["hello world", "abc"]);
        let layout = WrappedLayout::from_lines(&ls, 5, false);
        assert_eq!(layout.visual_count(), 2);
        let visuals: Vec<&str> = layout.visual_lines(&ls).collect();
        assert_eq!(visuals, vec!["hello world", "abc"]);
    }

    #[test]
    fn wrap_splits_long_lines() {
        let ls = lines(&["hello world"]);
        let layout = WrappedLayout::from_lines(&ls, 5, true);
        assert_eq!(layout.visual_count(), 2);
        let visuals: Vec<&str> = layout.visual_lines(&ls).collect();
        assert_eq!(visuals, vec!["hello", "world"]);
    }

    #[test]
    fn logical_at_visual_round_trips_row_start() {
        let ls = lines(&["aaa", "bbbbb bbbbb", "ccc"]);
        let layout = WrappedLayout::from_lines(&ls, 5, true);
        assert_eq!(layout.logical_at_visual(0), Some((0, 0)));
        assert_eq!(layout.logical_at_visual(1), Some((1, 0)));
        assert_eq!(layout.logical_at_visual(2), Some((1, 1)));
        assert_eq!(layout.logical_at_visual(3), Some((2, 0)));
        assert_eq!(layout.logical_at_visual(4), None);
    }

    #[test]
    fn wrap_reserves_empty_row_when_final_chunk_is_full() {
        let ls = lines(&["abcdefghij"]);
        let layout = WrappedLayout::from_lines_with_cursor_padding(&ls, 5, true);
        assert_eq!(layout.chunks_of(0), &[(0, 5), (5, 10), (10, 10)]);
        assert_eq!(layout.visual_for_logical(0, 10), (2, 0));
    }

    #[test]
    fn empty_lines_keep_one_empty_chunk() {
        let ls = lines(&[""]);
        let layout = WrappedLayout::from_lines(&ls, 5, true);
        assert_eq!(layout.visual_count(), 1);
        assert_eq!(layout.chunks_of(0), &[(0, 0)]);
    }

    #[test]
    fn max_row_width_tracks_widest_visual_row_when_wrap_disabled() {
        let ls = lines(&["short", "much longer line"]);
        let layout = WrappedLayout::from_lines(&ls, 80, false);
        assert_eq!(layout.max_row_width(), 16);
    }

    #[test]
    fn max_row_width_clamps_to_wrap_width_when_wrap_enabled() {
        let ls = lines(&["aaaa aaaa aaaa"]);
        let layout = WrappedLayout::from_lines(&ls, 5, true);
        // Each wrapped chunk is ≤ 5 cells.
        assert!(layout.max_row_width() <= 5);
    }

    #[test]
    fn max_row_width_counts_cells_not_bytes_for_wide_chars() {
        // CJK glyphs are width-2 in terminal cells.
        let ls = lines(&["漢字"]);
        let layout = WrappedLayout::from_lines(&ls, 80, false);
        assert_eq!(layout.max_row_width(), 4);
    }

    #[test]
    fn empty_input_yields_single_empty_visual_row() {
        let ls: Vec<String> = Vec::new();
        let layout = WrappedLayout::from_lines(&ls, 5, true);
        assert_eq!(layout.visual_count(), 1);
        assert_eq!(layout.logical_count(), 1);
    }

    #[test]
    fn pre_formatted_row_skips_wrap_even_when_window_wraps() {
        use crate::buffer::{BufCreateOpts, BufId, Buffer, LineDecoration};
        let mut buf = Buffer::new(BufId(0), BufCreateOpts::default());
        buf.set_all_lines(vec![
            "this row is far too long for the narrow width".to_string(),
            "wrappable row that should split".to_string(),
        ]);
        let pre = LineDecoration {
            pre_formatted: true,
            ..LineDecoration::default()
        };
        buf.set_decoration(0, pre);
        let layout = WrappedLayout::from_buffer(&buf, 5, true);
        assert_eq!(
            layout.chunks_of(0).len(),
            1,
            "pre_formatted row must not wrap"
        );
        assert!(
            layout.chunks_of(1).len() > 1,
            "neighbouring non-pre_formatted row should still wrap"
        );
    }

    #[test]
    fn unwrapped_width_tracks_growth_and_removal_of_the_widest_line() {
        use crate::buffer::{BufId, Buffer};
        let mut buf = Buffer::new(BufId(0), Default::default());
        buf.set_all_lines(lines(&["hello", "x", "猫猫猫"]));
        let mut layout = WrappedLayout::from_buffer(&buf, 4, false);
        for (row, replacement, width) in [(1, "much wider", 10), (1, "x", 6), (2, "", 5)] {
            buf.set_lines(row, row + 1, lines(&[replacement]));
            layout.replace_rows_from_buffer(&buf, row..row + 1, row + 1, 4, false, false);
            assert_eq!(layout.max_row_width(), width);
            assert!(layout.visual_lines(buf.lines()).eq(buf.lines().iter()));
        }
    }

    #[test]
    fn replacing_rows_matches_full_rebuild() {
        use crate::buffer::{BufCreateOpts, BufId, Buffer};
        let mut buf = Buffer::new(BufId(0), BufCreateOpts::default());
        buf.set_all_lines(vec![
            "stable prefix row".to_string(),
            "old middle".to_string(),
            "a stable suffix row that wraps".to_string(),
        ]);
        let mut incremental = WrappedLayout::from_buffer_with_cursor_padding(&buf, 8, true);

        buf.set_lines(
            1,
            2,
            vec![
                "new middle wraps differently".to_string(),
                "short".to_string(),
            ],
        );
        incremental.replace_rows_from_buffer(&buf, 1..2, 3, 8, true, true);
        let full = WrappedLayout::from_buffer_with_cursor_padding(&buf, 8, true);

        assert_eq!(incremental.visual_count(), full.visual_count());
        assert_eq!(incremental.max_row_width(), full.max_row_width());
        for row in 0..buf.line_count() {
            assert_eq!(incremental.chunks_of(row), full.chunks_of(row));
            assert_eq!(incremental.row_start(row), full.row_start(row));
        }
    }
}
