use super::document_motion::{
    clamp_to_row_text, find_row, over_rows, resolve_rows, Edges, RowEnv, ScanBound, SCAN_LIMIT_ROWS,
};
use super::*;
use crate::jumplist::JumpMove;
use crate::motions::{operator_span, resolve, Motion, Reach, Span, Use};
use crate::row::{DisplayDocument, DisplayRow, DisplayRows, DocMarks, RowBreak, TextRange};
use crate::text_objects::{select_object, TextObjectKind, TextObjectSpec, VisualArea};
use smelt_buffer::kill_ring::YANK_FLASH_DURATION;
use std::ops::Range;
use std::time::Instant;

/// A text object a viewer selects or yanks, such as `2i(`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DocumentTextObject {
    spec: TextObjectSpec,
    count: usize,
}

impl DocumentTextObject {
    pub fn new(inner: bool, kind: char) -> Option<Self> {
        Some(Self {
            spec: TextObjectSpec::new(inner, kind)?,
            count: 1,
        })
    }

    /// The same object, `count` of them.
    pub fn counted(self, count: usize) -> Self {
        Self {
            count: count.max(1),
            ..self
        }
    }
}

/// A move to the previous or next block of the kind a document binds to
/// `kind` (vim `[u`, `]u`); the command's count says how many blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockMotion {
    pub kind: char,
    pub forward: bool,
}

/// Where `zt`, `zz` and `zb` put the cursor row in the viewport.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollTo {
    Top,
    Center,
    Bottom,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DocumentCommand {
    /// Move the cursor by a signed number of rows, keeping its column.
    MoveRows(isize),
    PageRows(isize),
    HalfPageRows(isize),
    ScrollRows(isize),
    GotoPosition(DocPosition),
    Move {
        motion: Motion,
        count: Option<usize>,
    },
    Jump(JumpMove),
    /// `m{a-z}`: set a mark at the cursor.
    SetMark(char),
    StartVisual,
    StartVisualLine,
    YankSelection,
    YankSelectionLinewise,
    YankLines(RowIndex),
    YankMotion {
        motion: Motion,
        count: Option<usize>,
    },
    YankTextObject(DocumentTextObject),
    TextObject(DocumentTextObject),
    ScrollCursor(ScrollTo),
    PanColumns(isize),
    OpenAction,
    ClearSelection,
    ReselectVisual,
}

impl DocumentCommand {
    /// Move the cursor with `motion` once.
    pub fn moving(motion: Motion) -> Self {
        Self::Move {
            motion,
            count: None,
        }
    }

    /// Move the cursor to the zero-based display row `row`.
    pub fn goto_row(row: RowIndex) -> Self {
        Self::Move {
            motion: Motion::BufferStart,
            count: Some(row as usize + 1),
        }
    }

    /// `G` without a count, which a following transcript tail relies on.
    pub fn goes_to_buffer_end(self) -> bool {
        matches!(
            self,
            Self::Move {
                motion: Motion::BufferEnd,
                count: None
            }
        )
    }

    /// `gg` or `1gg`, which a transcript reveals from its first record.
    pub fn goes_to_buffer_start(self) -> bool {
        matches!(
            self,
            Self::Move {
                motion: Motion::BufferStart,
                count: None | Some(1)
            }
        )
    }

    /// A motion that takes the cursor somewhere far, which the jump list
    /// remembers the start of.
    pub fn is_jump(self) -> bool {
        matches!(self, Self::Move { motion, .. } if motion.is_jump())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DocumentKeyResult {
    Command(DocumentCommand),
    Consumed,
    Passthrough,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DocumentCopy {
    Bytes(Range<usize>),
    Rows(DocRange),
}

pub(super) fn document_row_string<D: DisplayDocument + ?Sized>(
    doc: &mut D,
    row: RowIndex,
) -> Option<String> {
    doc.materialize(row..row.saturating_add(1))
        .rows
        .into_iter()
        .next()
        .map(|row| row.text)
}

struct MaterializedBufferDocument<'a> {
    buf: &'a Buffer,
    materialized: MaterializedRows,
}

impl DisplayDocument for MaterializedBufferDocument<'_> {
    fn snapshot(&mut self) -> crate::DisplaySnapshot {
        crate::DisplaySnapshot {
            generation: 0,
            total_rows: self.materialized.total_rows,
        }
    }

    fn materialize(&mut self, range: Range<RowIndex>) -> DisplayRows {
        let start = range.start;
        let rows = (range.start..range.end.min(self.materialized.total_rows))
            .map(|row| {
                let local = row_to_usize(self.materialized.local_row(row));
                // A row outside the loaded slice reads as an empty one.
                let line = self
                    .materialized
                    .contains_abs_row(row)
                    .then(|| self.buf.get_line(local))
                    .flatten();
                let Some(line) = line else {
                    return DisplayRow::new(String::new(), Vec::new())
                        .with_break_before(RowBreak::Hard);
                };
                let display_row = DisplayRow::new(line.to_string(), Vec::new())
                    .with_atomic_spans(&self.buf.highlights_at(local));
                let decoration = self.buf.decoration_at(local);
                if row == start {
                    display_row
                } else if decoration.soft_wrapped || decoration.copy_continuation {
                    display_row.with_break_before(RowBreak::Soft)
                } else {
                    display_row.with_break_before(RowBreak::Hard)
                }
            })
            .collect();
        DisplayRows { rows }
    }

    fn copy_range(&mut self, _range: TextRange) -> Option<crate::CopyOutput> {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RowTextObjectSelection {
    start: DocPosition,
    cursor: DocPosition,
    include_cursor_cell: bool,
    linewise: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowYankFlash {
    pub range: DocRange,
    pub until: Instant,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DocumentViewState {
    pub active: bool,
    pub materialized: MaterializedRows,
    pub(crate) backing_lines_tick: Option<u64>,
    /// Authoritative row-document cursor position. `byte_col` is a byte column in
    /// the materialized/document row text, not a terminal cell column.
    pub cursor: DocPosition,
    /// Preferred display column for document-row vertical motion, measured in
    /// terminal cells so multibyte chrome/text does not drift.
    pub preferred_cell_col: Option<usize>,
    pub selection_anchor: Option<DocPosition>,
    pub drag_endpoint: Option<DocPosition>,
    pub yank_flash: Option<RowYankFlash>,
    /// Whether the active character-wise selection should include the cursor
    /// cell under the block (true for mouse drags and Visual mode, false for
    /// VisualLine and bare single clicks that never became a drag).
    pub selection_includes_cursor_cell: bool,
    /// Last Visual selection, restored by `gv`.
    pub(crate) last_visual: Option<RowVisual>,
    /// The word or line a double or triple click selected. A drag from that
    /// press grows the selection by the same unit and never shrinks it.
    pub(crate) unit_selection: Option<UnitSelection>,
}

/// The unit a multi-click mouse press selects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SelectionUnit {
    /// Double click: the whitespace-delimited word, or the atomic object.
    Word,
    /// Triple click: the soft-wrapped line.
    Line,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct UnitSelection {
    unit: SelectionUnit,
    range: DocRange,
}

impl DocumentViewState {
    pub fn marks(&self) -> DocMarks {
        DocMarks {
            selection_anchor: self.selection_anchor,
            drag_endpoint: self.drag_endpoint,
            unit_range: self.unit_selection.map(|selection| selection.range),
        }
    }

    pub fn set_marks(&mut self, marks: DocMarks) {
        self.selection_anchor = marks.selection_anchor;
        self.drag_endpoint = marks.drag_endpoint;
        self.unit_selection = self
            .unit_selection
            .zip(marks.unit_range)
            .map(|(selection, range)| UnitSelection { range, ..selection });
    }
}

/// A row-document Visual selection as `gv` restores it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RowVisual {
    anchor: DocPosition,
    cursor: DocPosition,
    mode: VimMode,
    includes_cursor_cell: bool,
}

impl Window {
    /// Configure the backing buffer as a materialized slice of a larger row
    /// document. Clears row-document mode only when the slice covers the whole
    /// row space; a top slice with more rows below must still keep `total_rows`.
    pub fn set_materialized_rows(
        &mut self,
        row_base: RowIndex,
        materialized_rows: RowIndex,
        total_rows: RowIndex,
    ) {
        self.apply_materialized_rows(MaterializedRows {
            clamped_scroll: self.scroll_top,
            row_base,
            total_rows,
            materialized_rows,
        });
    }

    pub fn apply_materialized_rows(&mut self, rows: MaterializedRows) {
        self.apply_materialized_rows_for_lines_tick(rows, None);
    }

    pub fn apply_materialized_rows_at_tick(&mut self, rows: MaterializedRows, lines_tick: u64) {
        self.apply_materialized_rows_for_lines_tick(rows, Some(lines_tick));
    }

    fn apply_materialized_rows_for_lines_tick(
        &mut self,
        rows: MaterializedRows,
        lines_tick: Option<u64>,
    ) {
        if rows.row_base == 0
            && rows.materialized_rows >= rows.total_rows
            && !self.document_view_state_ref().active
        {
            self.clear_materialized_rows();
        } else {
            self.set_row_materialization(rows);
            self.document_view_state_mut().backing_lines_tick = lines_tick;
        }
    }

    fn set_row_materialization(&mut self, rows: MaterializedRows) {
        let cursor = if self.document_view_state_ref().active {
            self.document_view_state_ref().cursor
        } else {
            DocPosition {
                row: rows.absolute_row(self.cursor_row()),
                byte_col: self.cursor_col() as usize,
            }
        };
        let state = self.document_view_state_mut();
        state.active = true;
        state.materialized = rows;
        state.cursor = DocPosition {
            row: cursor.row.min(rows.total_rows.saturating_sub(1)),
            byte_col: cursor.byte_col,
        };
    }

    pub fn clear_materialized_rows(&mut self) {
        *self.document_view_state_mut() = DocumentViewState::default();
    }

    pub(crate) fn clear_stale_materialized_rows(&mut self, buf: &Buffer) {
        if self
            .document_view_state_ref()
            .backing_lines_tick
            .is_some_and(|tick| tick != buf.lines_tick())
        {
            self.clear_materialized_rows();
        }
    }

    /// Re-resolve the row cursor and drag endpoint against freshly
    /// materialized rows: snap byte columns to the preferred cell, project
    /// the cursor into the local buffer and clamp byte anchors to it. Runs
    /// once per frame for every row document.
    pub fn refresh_document_view_position_from_buffer(&mut self, buf: &Buffer) -> bool {
        if !self.document_view_state_ref().active {
            return false;
        }
        let before = *self.document_view_state_ref();
        self.refresh_row_cursor_columns(buf);
        let projected = self.resync_row_display_coords(buf);
        self.clamp_anchors(buf.text_len(), |pos| {
            crate::text::snap_grapheme_in_lines(buf.lines(), pos)
        });
        projected || before != *self.document_view_state_ref()
    }

    fn refresh_row_cursor_columns(&mut self, buf: &Buffer) {
        let mut state = *self.document_view_state_ref();
        let cell = state
            .preferred_cell_col
            .or_else(|| {
                state
                    .drag_endpoint
                    .and_then(|pos| self.row_position_cell(state, buf, pos))
            })
            .or_else(|| self.row_position_cell(state, buf, state.cursor));
        let Some(cell) = cell else {
            return;
        };
        state.preferred_cell_col = Some(cell);
        if let Some(byte_col) = self.row_byte_col_at_cell(state, buf, state.cursor.row, cell) {
            state.cursor.byte_col = byte_col;
        }
        if let Some(mut endpoint) = state.drag_endpoint {
            if let Some(byte_col) = self.row_byte_col_at_cell(state, buf, endpoint.row, cell) {
                endpoint.byte_col = byte_col;
                if endpoint.row == state.cursor.row {
                    state.cursor.byte_col = byte_col;
                }
                state.drag_endpoint = Some(endpoint);
            }
        }
        *self.document_view_state_mut() = state;
    }

    pub fn scroll_row_total(&self, buf: &Buffer) -> RowIndex {
        // A native document may have grown since its rows were last
        // materialized; scroll writes follow its current length.
        if let Some(source) = self.row_source() {
            return source.snapshot().total_rows;
        }
        let state = self.document_view_state_ref();
        if state.active {
            state.materialized.total_rows
        } else {
            self.visual_row_total(buf)
        }
    }

    pub fn has_materialized_rows(&self) -> bool {
        self.document_view_state_ref().active
    }

    pub fn has_current_materialized_rows(&self, buf: &Buffer) -> bool {
        let state = self.document_view_state_ref();
        state.active
            && state
                .backing_lines_tick
                .is_none_or(|tick| tick == buf.lines_tick())
    }

    pub fn materialized_rows(&self) -> Option<MaterializedRows> {
        self.document_view_state_ref()
            .active
            .then_some(self.document_view_state_ref().materialized)
    }

    /// Commit viewport motion performed while synchronizing a materialized row view.
    pub fn sync_materialized_scroll_top(&mut self) -> Option<RowIndex> {
        let scroll_top = self.scroll_top;
        let state = self.document_view_state_mut();
        if !state.active || state.materialized.clamped_scroll == scroll_top {
            return None;
        }
        state.materialized.clamped_scroll = scroll_top;
        Some(scroll_top)
    }

    pub fn row_cursor(&self) -> Option<DocPosition> {
        self.document_view_state_ref()
            .active
            .then_some(self.document_view_state_ref().cursor)
    }

    pub fn set_row_cursor(&mut self, buf: &Buffer, position: DocPosition) -> bool {
        if !self.document_view_state_ref().active {
            return false;
        }
        let mut state = *self.document_view_state_ref();
        if !state.materialized.contains_abs_row(position.row) {
            return false;
        }
        state.cursor = DocPosition {
            row: position
                .row
                .min(state.materialized.total_rows.saturating_sub(1)),
            byte_col: position.byte_col,
        };
        state.preferred_cell_col = None;
        let projected = self.project_row_cursor_to_local(state, buf);
        *self.document_view_state_mut() = state;
        projected
    }

    pub fn viewer_doc_cursor(&self, buf: &Buffer) -> Option<DocPosition> {
        if let Some(cursor) = self.row_cursor() {
            return Some(cursor);
        }
        let (row, byte_col) = buf.display_byte_pos(self.cpos());
        Some(DocPosition {
            row: row as RowIndex,
            byte_col,
        })
    }

    pub fn viewer_doc_pos_at_mouse(
        &mut self,
        buf: &Buffer,
        event: MouseEvent,
        viewport: WindowViewport,
    ) -> Option<DocPosition> {
        let rel_row = match viewport.hit(event.column, event.row) {
            Some(ViewportHit::Content { row, .. }) => row,
            _ => return None,
        };
        let total_rows = if self.document_view_state_ref().active {
            self.document_view_state_ref().materialized.total_rows
        } else {
            self.visual_row_total(buf)
        };
        if total_rows == 0 || self.scroll_top.saturating_add(rel_row as RowIndex) >= total_rows {
            return None;
        }
        if self.document_view_state_ref().active {
            return Some(self.row_doc_pos_at_mouse(buf, event, viewport));
        }
        let hit = self.text_hit_at_mouse(buf, event, viewport);
        if matches!(hit.kind, TextHitKind::Outside) {
            return None;
        }
        let (row, byte_col) = buf.display_byte_pos(hit.cpos);
        Some(DocPosition {
            row: row as RowIndex,
            byte_col,
        })
    }

    pub fn drag_active(&self) -> bool {
        self.text_state().drag_endpoint.is_some()
            || (self.document_view_state_ref().active
                && self.document_view_state_ref().drag_endpoint.is_some())
    }

    pub fn row_selection_anchor_active(&self) -> bool {
        self.document_view_state_ref().active
            && self.document_view_state_ref().selection_anchor.is_some()
    }

    pub fn row_selection_range(&self, buf: &Buffer, now: Instant) -> Option<DocRange> {
        self.row_yank_flash_range(now)
            .or_else(|| self.row_selection_anchor_range(buf))
    }

    pub fn row_selection_anchor_range(&self, buf: &Buffer) -> Option<DocRange> {
        if !self.document_view_state_ref().active {
            return None;
        }
        let state = *self.document_view_state_ref();
        state.selection_anchor.map(|anchor| {
            if matches!(self.vim_mode(), VimMode::VisualLine) {
                let start = anchor.row.min(state.cursor.row);
                let end = anchor.row.max(state.cursor.row).saturating_add(1);
                DocRange {
                    start: DocPosition {
                        row: start,
                        byte_col: 0,
                    },
                    end: DocPosition {
                        row: end,
                        byte_col: 0,
                    },
                }
            } else {
                order_doc_range_including_cursor_cell(
                    buf,
                    state.materialized,
                    anchor,
                    state.cursor,
                    state.selection_includes_cursor_cell,
                )
            }
        })
    }

    /// First and last row (inclusive) of the active Vim Visual selection, in
    /// document rows for a row-backed viewer and buffer lines otherwise.
    /// `None` outside Visual and VisualLine modes.
    pub fn visual_rows(&self, buf: &Buffer) -> Option<(RowIndex, RowIndex)> {
        if !matches!(self.vim_mode(), VimMode::Visual | VimMode::VisualLine) {
            return None;
        }
        if self.document_view_state_ref().active {
            let range = self.row_selection_anchor_range(buf)?;
            let last = if range.end.byte_col == 0 && range.end.row > range.start.row {
                range.end.row - 1
            } else {
                range.end.row
            };
            return Some((range.start.row, last));
        }
        let (start, end) = self.selection_range(buf)?;
        let text = buf.text();
        let row = |byte: usize| {
            smelt_buffer::text::slice(&text, 0..byte)
                .matches('\n')
                .count()
        };
        let last_byte = crate::text::prev_char_boundary(&text, end).max(start);
        Some((row(start) as RowIndex, row(last_byte) as RowIndex))
    }

    pub fn row_yank_flash_range(&self, now: Instant) -> Option<DocRange> {
        if !self.document_view_state_ref().active {
            return None;
        }
        self.document_view_state_ref()
            .yank_flash
            .filter(|flash| now < flash.until)
            .map(|flash| flash.range)
    }

    pub fn row_selection_ranges(
        &self,
        buf: &Buffer,
        viewport_rows: u16,
        now: Instant,
    ) -> Vec<smelt_buffer::buffer::SelectionRange> {
        let Some(range) = self.row_selection_range(buf, now) else {
            return Vec::new();
        };
        self.doc_range_to_row_ranges(buf, viewport_rows, range)
    }

    pub fn doc_ranges_to_row_ranges(
        &self,
        buf: &Buffer,
        viewport_rows: u16,
        ranges: impl IntoIterator<Item = DocRange>,
    ) -> Vec<smelt_buffer::buffer::SelectionRange> {
        ranges
            .into_iter()
            .flat_map(|range| self.doc_range_to_row_ranges(buf, viewport_rows, range))
            .collect()
    }

    pub(crate) fn doc_range_to_row_ranges(
        &self,
        buf: &Buffer,
        viewport_rows: u16,
        range: DocRange,
    ) -> Vec<smelt_buffer::buffer::SelectionRange> {
        let rows = buf.lines();
        if rows.is_empty()
            || (range.start.row, range.start.byte_col) >= (range.end.row, range.end.byte_col)
        {
            return Vec::new();
        }
        let state = self.document_view_state_ref();
        let total_rows = if state.active {
            state.materialized.total_rows
        } else {
            self.visual_row_total(buf)
        };
        if total_rows == 0 {
            return Vec::new();
        }

        let visible_start = self.scroll_top;
        let visible_end = self.scroll_top.saturating_add(viewport_rows as RowIndex);
        let start_row = range.start.row.max(visible_start);
        let selection_end_row = if range.end.byte_col == 0 {
            range.end.row.saturating_sub(1)
        } else {
            range.end.row
        };
        let end_row = selection_end_row.min(visible_end.saturating_sub(1));
        if start_row > end_row {
            return Vec::new();
        }

        let mut out = Vec::new();
        for abs_row in start_row..=end_row {
            let Some(local) = self.backed_display_row(buf, abs_row) else {
                continue;
            };
            let Some(line) = rows.get(row_to_usize(local)) else {
                continue;
            };
            let line_width = text::byte_to_cell(line, line.len()) as u16;
            let mut col_start = if abs_row == range.start.row {
                text::byte_to_cell(
                    line,
                    text::snap_grapheme(line, range.start.byte_col.min(line.len())),
                ) as u16
            } else {
                0
            };
            let mut col_end = if abs_row == range.end.row {
                text::byte_to_cell(
                    line,
                    text::snap_grapheme(line, range.end.byte_col.min(line.len())),
                ) as u16
            } else {
                line_width
            };
            // A row that's part of the selection but has no selectable text gets a
            // one-cell fallback span placed after any leading non-selectable chrome
            // (gutter, padding) so the highlight doesn't paint over chrome cells.
            // This mirrors the rule in `smelt_buffer::coords::byte_range_to_row_ranges`.
            if line_width > 0
                && !smelt_buffer::coords::range_contains_selectable(
                    buf,
                    row_to_usize(local),
                    0,
                    line_width as usize,
                )
            {
                let chrome_end = smelt_buffer::coords::last_non_selectable_end(
                    buf,
                    row_to_usize(local),
                    line_width as usize,
                ) as u16;
                col_start = col_start.max(chrome_end);
                col_end = col_start + 1;
            }
            out.push(smelt_buffer::buffer::SelectionRange {
                line: row_to_usize(local),
                col_start,
                col_end: col_end.max(col_start.saturating_add(1)),
            });
        }
        out
    }

    pub fn row_yank_flash_until(&self) -> Option<Instant> {
        self.document_view_state_ref().active.then_some(())?;
        self.document_view_state_ref()
            .yank_flash
            .map(|flash| flash.until)
    }

    pub fn sync_row_cursor_to_local(&mut self, buf: &Buffer, viewport_rows: u16) {
        self.reveal_row_cursor(buf, viewport_rows);
    }

    pub fn resync_row_display_coords(&mut self, buf: &Buffer) -> bool {
        if !self.document_view_state_ref().active {
            return false;
        }
        let state = *self.document_view_state_ref();
        if buf.lines().is_empty() {
            self.reset_cursor();
            return false;
        }
        self.project_row_cursor_to_local(state, buf)
    }

    pub fn reveal_row_cursor(&mut self, buf: &Buffer, viewport_rows: u16) {
        if !self.document_view_state_ref().active {
            return;
        }
        if buf.lines().is_empty() {
            self.reset_cursor();
            return;
        }
        let state = *self.document_view_state_ref();
        let local_cursor_synced = self.resync_row_display_coords(buf);
        if viewport_rows > 0 {
            let viewport_cols = if local_cursor_synced {
                self.viewport.map(|v| v.content_width).unwrap_or(0)
            } else {
                0
            };
            self.keep_cursor_visible(
                buf,
                state.materialized.total_rows,
                viewport_rows,
                viewport_cols,
            );
        }
    }

    pub fn handle_viewer_key(&mut self, key: KeyEvent) -> DocumentKeyResult {
        self.remember_visual();
        let text = self.text_state_mut();
        vim::handle_viewer_key(key, &mut text.vim_mode, &mut text.vim_state)
    }

    /// The register `"` named for the viewer command about to run, which
    /// clears it.
    pub fn take_viewer_register(&mut self) -> Option<char> {
        self.text_state_mut().vim_state.take_register()
    }

    /// Save the Visual selection in progress so `gv` can restore it once the
    /// key being handled leaves Visual mode.
    fn remember_visual(&mut self) {
        let mode = self.vim_mode();
        if !matches!(mode, VimMode::Visual | VimMode::VisualLine) {
            return;
        }
        if self.document_view_state_ref().active {
            let state = self.document_view_state_mut();
            if let Some(anchor) = state.selection_anchor {
                state.last_visual = Some(RowVisual {
                    anchor,
                    cursor: state.cursor,
                    mode,
                    includes_cursor_cell: state.selection_includes_cursor_cell,
                });
            }
        } else {
            let cpos = self.cpos();
            self.text_state_mut().vim_state.remember_visual(mode, cpos);
        }
    }

    pub fn handle_document_view_mouse(
        &mut self,
        buf: &Buffer,
        document: &mut dyn DisplayDocument,
        event: MouseEvent,
        click_count: u8,
        now: Instant,
    ) -> (Status, Option<DocRange>) {
        let Some(viewport) = self.viewport else {
            return (Status::Ignored, None);
        };
        let viewport_rows = viewport.rect.height;
        let result = if self.document_view_state_ref().active {
            let mouse_ctx = MouseCtx {
                soft_breaks: &[],
                hard_breaks: &[],
                viewport,
                click_count,
            };
            self.handle_row_mouse(buf, event, mouse_ctx, now)
        } else {
            let Some(cursor) = self.viewer_doc_cursor(buf) else {
                return (Status::Ignored, None);
            };
            let mut state = *self.document_view_state_ref();
            let mut vim_mode = self.vim_mode();
            let total_rows = document.snapshot().total_rows;
            state.active = true;
            state.materialized = MaterializedRows {
                clamped_scroll: self.scroll_top,
                row_base: 0,
                total_rows,
                materialized_rows: total_rows,
            };
            state.cursor = DocPosition {
                row: cursor.row.min(total_rows.saturating_sub(1)),
                byte_col: cursor.byte_col,
            };
            let (status, range) = DocumentViewExecutor::handle_mouse(
                &mut state,
                document,
                event,
                viewport,
                self.config.gutters.pad_left,
                self.scroll_top,
                self.scroll_left,
                click_count,
                self.vim_enabled(),
                &mut vim_mode,
                now,
            );
            *self.document_view_state_mut() = state;
            if self.vim_mode() != vim_mode {
                self.set_vim_mode(vim_mode);
            }
            (status, range)
        };
        self.sync_row_cursor_to_local(buf, viewport_rows);
        result
    }

    pub fn handle_materialized_viewer_mouse(
        &mut self,
        buf: &Buffer,
        event: MouseEvent,
        viewport: WindowViewport,
        click_count: u8,
        now: Instant,
    ) -> Option<(Status, Option<DocRange>)> {
        if !self.document_view_state_ref().active {
            return None;
        }
        let mouse_ctx = MouseCtx {
            soft_breaks: &[],
            hard_breaks: &[],
            viewport,
            click_count,
        };
        Some(self.handle_row_mouse(buf, event, mouse_ctx, now))
    }

    pub fn handle_row_mouse(
        &mut self,
        buf: &Buffer,
        event: MouseEvent,
        ctx: MouseCtx,
        now: Instant,
    ) -> (Status, Option<DocRange>) {
        if !self.document_view_state_ref().active {
            return (Status::Ignored, None);
        }
        let mut state = *self.document_view_state_ref();
        let materialized = state.materialized;
        let mut document = MaterializedBufferDocument { buf, materialized };
        let mut vim_mode = self.vim_mode();
        let (status, range) = DocumentViewExecutor::handle_mouse(
            &mut state,
            &mut document,
            event,
            ctx.viewport,
            self.config.gutters.pad_left,
            self.scroll_top,
            self.scroll_left,
            ctx.click_count,
            self.vim_enabled(),
            &mut vim_mode,
            now,
        );
        *self.document_view_state_mut() = state;
        if self.vim_mode() != vim_mode {
            self.set_vim_mode(vim_mode);
        }
        (status, range)
    }

    fn row_doc_pos_at_mouse(
        &mut self,
        buf: &Buffer,
        event: MouseEvent,
        viewport: WindowViewport,
    ) -> DocPosition {
        if !self.document_view_state_ref().active {
            return DocPosition::default();
        }
        let state = *self.document_view_state_ref();
        let height = viewport.rect.height.max(1);
        // Use the authoritative scroll_top on self, not the stale viewport copy
        // (viewport is set during render prep; autoscroll may have changed
        // scroll_top since then).
        let scroll_top = self.scroll_top;
        let rel_row = event
            .row
            .saturating_sub(viewport.rect.y)
            .min(height.saturating_sub(1));
        let rel_col = event
            .column
            .saturating_sub(viewport.rect.x)
            .saturating_sub(viewport.gutter_width)
            .saturating_sub(self.config.gutters.pad_left)
            .min(viewport.content_width.saturating_sub(1));
        let row = scroll_top
            .saturating_add(rel_row as RowIndex)
            .min(state.materialized.total_rows.saturating_sub(1));
        let local = state
            .materialized
            .local_row(row)
            .min(self.visual_row_total(buf).saturating_sub(1));
        let cpos = self.cpos_at_visual(
            buf,
            row_to_usize(local),
            rel_col as usize + self.scroll_left as usize,
        );
        let (_, byte_col) = buf.display_byte_pos(cpos);
        DocPosition { row, byte_col }
    }

    /// The command a viewer should run for `command`: jumps leave the cursor
    /// position in the jump list first, and jump-list moves become the goto
    /// they resolve to. `None` when a jump-list move has nowhere to go.
    pub fn resolve_viewer_jump(
        &mut self,
        buf: &Buffer,
        command: DocumentCommand,
    ) -> Option<DocumentCommand> {
        if let DocumentCommand::Jump(jump) = command {
            let from = self.viewer_doc_cursor(buf)?;
            return self
                .jumps
                .resolve(from, jump)
                .map(DocumentCommand::GotoPosition);
        }
        if let DocumentCommand::SetMark(name) = command {
            let at = self.viewer_doc_cursor(buf)?;
            self.jumps.set_mark(name, at);
            return None;
        }
        if command.is_jump() {
            if let Some(from) = self.viewer_doc_cursor(buf) {
                self.record_jump(from);
            }
        }
        Some(command)
    }

    /// Remember `from` as the origin of a jump the host makes itself, such as
    /// a search.
    pub fn record_jump(&mut self, from: DocPosition) {
        self.jumps.record(from);
    }

    pub fn execute_viewer_command(
        &mut self,
        buf: &Buffer,
        command: DocumentCommand,
        viewport_rows: u16,
        now: Instant,
    ) -> Option<DocumentCopy> {
        if self.document_view_state_ref().active {
            return self
                .execute_document_view_command(buf, command, viewport_rows, now)
                .map(DocumentCopy::Rows);
        }
        self.execute_buffer_viewer_command(buf, command, viewport_rows)
            .map(DocumentCopy::Bytes)
    }

    fn execute_buffer_viewer_command(
        &mut self,
        buf: &Buffer,
        command: DocumentCommand,
        viewport_rows: u16,
    ) -> Option<Range<usize>> {
        let mut copy = None;
        match command {
            DocumentCommand::MoveRows(delta) => {
                self.move_cursor_by_lines(buf, delta, viewport_rows);
            }
            DocumentCommand::PageRows(delta) => {
                let rows = (viewport_rows as isize).saturating_mul(delta);
                self.move_cursor_by_lines(buf, rows, viewport_rows);
            }
            DocumentCommand::HalfPageRows(delta) => {
                let rows = (viewport_rows as isize / 2).max(1).saturating_mul(delta);
                self.move_cursor_by_lines(buf, rows, viewport_rows);
            }
            DocumentCommand::ScrollRows(delta) => {
                self.pan_by_lines(buf, delta, viewport_rows);
            }
            DocumentCommand::GotoPosition(pos) => {
                self.set_cpos(buf.byte_at_display_byte_pos(row_to_usize(pos.row), pos.byte_col));
                self.set_curswant(None);
                self.resync(buf, viewport_rows);
            }
            DocumentCommand::Move { motion, count } => match motion {
                Motion::Down | Motion::Up => {
                    let rows = count.unwrap_or(1) as isize;
                    let rows = if motion == Motion::Down { rows } else { -rows };
                    self.move_cursor_by_lines(buf, rows, viewport_rows);
                }
                _ => {
                    // `H`, `M` and `L` keep the column, as `j` and `k` do.
                    if let Some(screen) = ScreenMotion::of(motion, count.unwrap_or(1)) {
                        let target = self.screen_row_cpos(buf, screen, viewport_rows);
                        let line = |cpos| buf.display_byte_pos(cpos).0 as isize;
                        let rows = line(target) - line(self.cpos());
                        self.move_cursor_by_lines(buf, rows, viewport_rows);
                    } else {
                        let text = buf.text();
                        if let Some((mut cpos, _)) =
                            resolve(&text, self.cpos(), motion, count, Use::Move)
                        {
                            if matches!(self.vim_mode(), VimMode::Normal) {
                                crate::motions::clamp_normal(&text, &mut cpos);
                            }
                            self.set_cpos(cpos);
                            self.set_curswant(None);
                            self.resync(buf, viewport_rows);
                        }
                    }
                }
            },
            DocumentCommand::YankTextObject(object) => {
                let source = buf.text();
                if let Ok(selection) =
                    select_object(&source, self.cpos(), None, object.spec, object.count)
                {
                    let (start, end) = selection.range(&source);
                    copy = Some(start..end);
                    self.set_cpos(start);
                    self.set_curswant(None);
                    self.resync(buf, viewport_rows);
                }
            }
            DocumentCommand::YankMotion { motion, count } => {
                let source = buf.text();
                if let Some((range, cursor)) =
                    buffer_operator_range(&source, self.cpos(), motion, count)
                {
                    copy = Some(range);
                    self.set_cpos(cursor);
                    self.set_curswant(None);
                    self.resync(buf, viewport_rows);
                }
            }
            DocumentCommand::StartVisual => {
                self.begin_visual(VimMode::Visual, self.cpos());
            }
            DocumentCommand::StartVisualLine => {
                self.begin_visual(VimMode::VisualLine, self.cpos());
            }
            DocumentCommand::ReselectVisual => {
                let source = buf.text();
                let mut cpos = self.cpos();
                let text = self.text_state_mut();
                if text
                    .vim_state
                    .reselect_visual(&mut text.vim_mode, &mut cpos, &source)
                {
                    self.set_cpos(cpos);
                    self.set_curswant(None);
                    self.resync(buf, viewport_rows);
                }
            }
            DocumentCommand::YankSelection => {
                copy =
                    vim::visual_range(self.vim_state(), &buf.text(), self.cpos(), VimMode::Visual)
                        .filter(|(s, e)| s < e)
                        .map(|(s, e)| s..e);
                self.set_vim_mode(VimMode::Normal);
            }
            DocumentCommand::YankSelectionLinewise => {
                copy = vim::visual_range(
                    self.vim_state(),
                    &buf.text(),
                    self.cpos(),
                    VimMode::VisualLine,
                )
                .filter(|(s, e)| s < e)
                .map(|(s, e)| s..e);
                self.set_vim_mode(VimMode::Normal);
            }
            DocumentCommand::YankLines(count) => {
                copy = self.viewer_line_range(buf, count.max(1));
            }
            DocumentCommand::TextObject(object) => {
                let source = buf.text();
                let area = VisualArea {
                    anchor: self.vim_state().visual_anchor_at(&source),
                    linewise: self.vim_mode() == VimMode::VisualLine,
                };
                if let Ok(selection) =
                    select_object(&source, self.cpos(), Some(area), object.spec, object.count)
                {
                    self.set_vim_mode(if selection.linewise {
                        VimMode::VisualLine
                    } else {
                        VimMode::Visual
                    });
                    self.text_state_mut().vim_state.visual_anchor = selection.start;
                    self.set_cpos(selection.end);
                    self.resync(buf, viewport_rows);
                }
            }
            DocumentCommand::ScrollCursor(at) => {
                let total_rows = self.scroll_row_total(buf);
                self.scroll_cursor_row_to(buf, total_rows, viewport_rows, at);
            }
            DocumentCommand::PanColumns(delta) => {
                let viewport_cols = self.viewport.map(|v| v.content_width).unwrap_or(0);
                self.pan_by_columns(delta, viewport_cols);
            }
            DocumentCommand::OpenAction
            | DocumentCommand::Jump(_)
            | DocumentCommand::SetMark(_) => {}
            DocumentCommand::ClearSelection => {
                self.clear_selection_anchor();
                self.text_state_mut().drag_endpoint = None;
                if matches!(self.vim_mode(), VimMode::Visual | VimMode::VisualLine) {
                    self.set_vim_mode(VimMode::Normal);
                }
            }
        }
        self.update_tail_state(buf, viewport_rows);
        copy
    }

    /// The start of the visible row `H`, `M` or `L` picks.
    pub(super) fn screen_row_cpos(
        &self,
        buf: &Buffer,
        motion: ScreenMotion,
        viewport_rows: u16,
    ) -> usize {
        let total = self.visual_row_total(buf);
        let top = self.scroll_top;
        let visible = total
            .saturating_sub(top)
            .min(viewport_rows as RowIndex)
            .max(1);
        let offset = motion.visible_row(row_to_usize(visible)).unwrap_or(0) as RowIndex;
        let row = top.saturating_add(offset).min(total.saturating_sub(1));
        self.cpos_at_visual(buf, row_to_usize(row), 0)
    }

    fn viewer_line_range(&self, buf: &Buffer, count: RowIndex) -> Option<Range<usize>> {
        let text = buf.text();
        if text.is_empty() {
            return None;
        }
        let start = text::line_start(&text, self.cpos());
        let mut end = start;
        for _ in 0..count {
            let line_end = text::line_end(&text, end);
            end = if line_end < text.len() {
                text::next_grapheme_boundary(&text, line_end)
            } else {
                line_end
            };
        }
        (start < end).then_some(start..end)
    }

    pub fn execute_document_view_command(
        &mut self,
        buf: &Buffer,
        command: DocumentCommand,
        viewport_rows: u16,
        now: Instant,
    ) -> Option<DocRange> {
        if !self.document_view_state_ref().active {
            return None;
        }
        if let DocumentCommand::PanColumns(delta) = command {
            let viewport_cols = self.viewport.map(|v| v.content_width).unwrap_or(0);
            self.pan_by_columns(delta, viewport_cols);
            return None;
        }
        let mut state = *self.document_view_state_ref();
        let materialized = state.materialized;
        let mut document = MaterializedBufferDocument { buf, materialized };
        let mut vim_mode = self.vim_mode();
        let mut scroll_top = self.scroll_top;
        let mut scroll_left = self.scroll_left;
        let scroll = self.scroll_policy();
        let viewport_cols = self.viewport.map(|v| v.content_width).unwrap_or(0);
        let copy = DocumentViewExecutor::execute(
            &mut state,
            &mut document,
            command,
            &mut vim_mode,
            &mut scroll_top,
            &mut scroll_left,
            viewport_rows,
            viewport_cols,
            scroll,
            now,
        );
        *self.document_view_state_mut() = state;
        if self.vim_mode() != vim_mode {
            self.set_vim_mode(vim_mode);
        }
        self.scroll_left = scroll_left;
        match command {
            DocumentCommand::ScrollRows(_) => {
                self.set_scroll(scroll_top, buf);
                self.update_tail_state(buf, viewport_rows);
            }
            DocumentCommand::ScrollCursor(_) => self.pin_scroll(scroll_top),
            DocumentCommand::PanColumns(_) => {}
            _ => {
                self.scroll_top = scroll_top;
                self.pin_current_scroll();
            }
        }
        copy
    }
}

pub struct DocumentViewExecutor;

impl DocumentViewExecutor {
    /// Runs `command`. The marks follow their content while the command
    /// measures rows.
    #[allow(clippy::too_many_arguments)]
    pub fn execute<D: DisplayDocument + ?Sized>(
        state: &mut DocumentViewState,
        document: &mut D,
        command: DocumentCommand,
        vim_mode: &mut VimMode,
        scroll_top: &mut RowIndex,
        scroll_left: &mut u16,
        viewport_rows: u16,
        viewport_cols: u16,
        scroll: ScrollPolicy,
        now: Instant,
    ) -> Option<DocRange> {
        state.set_marks(document.keep_marks(state.marks()));
        let copy = Self::execute_command(
            state,
            document,
            command,
            vim_mode,
            scroll_top,
            scroll_left,
            viewport_rows,
            viewport_cols,
            scroll,
            now,
        );
        state.set_marks(document.keep_marks(state.marks()));
        copy
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_command<D: DisplayDocument + ?Sized>(
        state: &mut DocumentViewState,
        document: &mut D,
        command: DocumentCommand,
        vim_mode: &mut VimMode,
        scroll_top: &mut RowIndex,
        scroll_left: &mut u16,
        viewport_rows: u16,
        viewport_cols: u16,
        scroll: ScrollPolicy,
        now: Instant,
    ) -> Option<DocRange> {
        if !state.active {
            return None;
        }
        let total_rows = document.snapshot().total_rows;
        state.materialized.adopt_document_total(total_rows);
        if total_rows == 0 || viewport_rows == 0 {
            return None;
        }

        let current = DocPosition {
            row: state.cursor.row.min(total_rows.saturating_sub(1)),
            byte_col: state.cursor.byte_col,
        };
        let env = |usage| RowEnv {
            total_rows,
            vim_mode: *vim_mode,
            usage,
            scroll_top: *scroll_top,
            viewport_rows,
        };
        let mut next = current;
        let mut sets_preferred_cell = false;
        let mut copy = None;
        match command {
            DocumentCommand::MoveRows(delta) => {
                let row = add_signed_row(current.row, delta).min(total_rows.saturating_sub(1));
                move_document_cursor_to_row_preserving_cell(document, state, &mut next, row);
            }
            DocumentCommand::PageRows(delta) => {
                let rows = (viewport_rows as isize).saturating_mul(delta);
                let row = add_signed_row(current.row, rows).min(total_rows.saturating_sub(1));
                move_document_cursor_to_row_preserving_cell(document, state, &mut next, row);
            }
            DocumentCommand::HalfPageRows(delta) => {
                let rows = (viewport_rows as isize / 2).max(1).saturating_mul(delta);
                let row = add_signed_row(current.row, rows).min(total_rows.saturating_sub(1));
                move_document_cursor_to_row_preserving_cell(document, state, &mut next, row);
            }
            DocumentCommand::ScrollRows(delta) => {
                let tail_scroll = tail_scroll_top(total_rows, viewport_rows);
                let max_scroll = scroll.max_scroll_top(total_rows, viewport_rows);
                let cur_scroll = if scroll.following_tail && *scroll_top != tail_scroll {
                    tail_scroll
                } else {
                    *scroll_top
                };
                let screen_row =
                    Window::screen_row_or_edge(current.row, cur_scroll, viewport_rows) as RowIndex;
                let new_scroll = add_signed_row(cur_scroll, delta).min(max_scroll);
                *scroll_top = new_scroll;
                let row = new_scroll
                    .saturating_add(screen_row)
                    .min(total_rows.saturating_sub(1));
                move_document_cursor_to_row_preserving_cell(document, state, &mut next, row);
            }
            DocumentCommand::GotoPosition(pos) => {
                next.row = pos.row.min(total_rows.saturating_sub(1));
                next.byte_col = pos.byte_col;
                sets_preferred_cell = true;
            }
            DocumentCommand::Move { motion, count } => match motion {
                Motion::Down | Motion::Up => {
                    let rows = count.unwrap_or(1) as isize;
                    let rows = if motion == Motion::Down { rows } else { -rows };
                    let row = add_signed_row(current.row, rows).min(total_rows.saturating_sub(1));
                    move_document_cursor_to_row_preserving_cell(document, state, &mut next, row);
                }
                _ => {
                    if let Some((pos, _)) =
                        resolve_rows(document, current, motion, count, env(Use::Move))
                    {
                        next = clamp_to_row_text(document, pos, *vim_mode);
                        sets_preferred_cell = true;
                    }
                }
            },
            DocumentCommand::StartVisual => {
                state.selection_anchor = Some(current);
                state.selection_includes_cursor_cell = true;
            }
            DocumentCommand::StartVisualLine => {
                state.selection_anchor = Some(DocPosition {
                    row: current.row,
                    byte_col: 0,
                });
                state.selection_includes_cursor_cell = false;
            }
            DocumentCommand::ReselectVisual => {
                if let Some(last) = state.last_visual {
                    *vim_mode = last.mode;
                    state.selection_anchor = Some(DocPosition {
                        row: last.anchor.row.min(total_rows.saturating_sub(1)),
                        byte_col: last.anchor.byte_col,
                    });
                    state.selection_includes_cursor_cell = last.includes_cursor_cell;
                    next = clamp_to_row_text(
                        document,
                        DocPosition {
                            row: last.cursor.row.min(total_rows.saturating_sub(1)),
                            byte_col: last.cursor.byte_col,
                        },
                        *vim_mode,
                    );
                    sets_preferred_cell = true;
                }
            }
            DocumentCommand::YankSelection => {
                if let Some(anchor) = state.selection_anchor {
                    let range = order_document_range_including_cursor_cell(
                        document,
                        anchor,
                        current,
                        state.selection_includes_cursor_cell,
                    );
                    copy = Some(range);
                    state.yank_flash = copy.map(|range| RowYankFlash {
                        range,
                        until: now + YANK_FLASH_DURATION,
                    });
                    state.selection_anchor = None;
                    next = range.start;
                }
            }
            DocumentCommand::YankSelectionLinewise => {
                if let Some(anchor) = state.selection_anchor {
                    let start = anchor.row.min(current.row);
                    let end = anchor
                        .row
                        .max(current.row)
                        .saturating_add(1)
                        .min(total_rows);
                    let range = DocRange {
                        start: DocPosition {
                            row: start,
                            byte_col: 0,
                        },
                        end: DocPosition {
                            row: end,
                            byte_col: 0,
                        },
                    };
                    copy = Some(range);
                    state.yank_flash = Some(RowYankFlash {
                        range,
                        until: now + YANK_FLASH_DURATION,
                    });
                    state.selection_anchor = None;
                    next = range.start;
                }
            }
            DocumentCommand::YankLines(count) => {
                let end_row = current.row.saturating_add(count.max(1)).min(total_rows);
                copy = Some(DocRange {
                    start: DocPosition {
                        row: current.row,
                        byte_col: 0,
                    },
                    end: DocPosition {
                        row: end_row,
                        byte_col: 0,
                    },
                });
                state.yank_flash = copy.map(|range| RowYankFlash {
                    range,
                    until: now + YANK_FLASH_DURATION,
                });
            }
            DocumentCommand::YankMotion { motion, count } => {
                if let Some((range, cursor)) = operator_range(
                    document,
                    current,
                    total_rows,
                    motion,
                    count,
                    env(Use::Operator),
                ) {
                    copy = Some(range);
                    state.yank_flash = Some(RowYankFlash {
                        range,
                        until: now + YANK_FLASH_DURATION,
                    });
                    state.preferred_cell_col = None;
                    next = cursor;
                }
            }
            DocumentCommand::YankTextObject(object) => {
                if let Some(selection) =
                    document_text_object_range(document, total_rows, current, None, object)
                {
                    let range = if selection.linewise {
                        DocRange {
                            start: DocPosition {
                                row: selection.start.row,
                                byte_col: 0,
                            },
                            end: DocPosition {
                                row: selection.cursor.row.saturating_add(1).min(total_rows),
                                byte_col: 0,
                            },
                        }
                    } else {
                        order_document_range_including_cursor_cell(
                            document,
                            selection.start,
                            selection.cursor,
                            selection.include_cursor_cell,
                        )
                    };
                    copy = Some(range);
                    state.yank_flash = Some(RowYankFlash {
                        range,
                        until: now + YANK_FLASH_DURATION,
                    });
                    state.preferred_cell_col = None;
                    next = selection.start;
                }
            }
            DocumentCommand::TextObject(object) => {
                let visual = state
                    .selection_anchor
                    .map(|anchor| (anchor, *vim_mode == VimMode::VisualLine));
                if let Some(selection) =
                    document_text_object_range(document, total_rows, current, visual, object)
                {
                    state.selection_anchor = Some(selection.start);
                    state.cursor = selection.cursor;
                    next = selection.cursor;
                    state.selection_includes_cursor_cell = selection.include_cursor_cell;
                    if selection.linewise {
                        *vim_mode = VimMode::VisualLine;
                    }
                    state.yank_flash = None;
                    state.preferred_cell_col = None;
                }
            }
            DocumentCommand::ScrollCursor(at) => {
                let above = match at {
                    ScrollTo::Top => 0,
                    ScrollTo::Center => viewport_rows as RowIndex / 2,
                    ScrollTo::Bottom => (viewport_rows as RowIndex).saturating_sub(1),
                };
                *scroll_top = current
                    .row
                    .saturating_sub(above)
                    .min(scroll.max_scroll_top(total_rows, viewport_rows));
            }
            DocumentCommand::PanColumns(delta) => {
                *scroll_left =
                    pan_document_columns(document, *state, *scroll_left, delta, viewport_cols);
            }
            DocumentCommand::OpenAction
            | DocumentCommand::Jump(_)
            | DocumentCommand::SetMark(_) => {}
            DocumentCommand::ClearSelection => {
                state.selection_anchor = None;
                state.drag_endpoint = None;
                state.yank_flash = None;
            }
        }
        if next != current {
            if let Some((start, end)) = atomic_object_bounds(document, total_rows, next) {
                if next != start && next != end {
                    next = if (current.row, current.byte_col) < (start.row, start.byte_col) {
                        start
                    } else if (current.row, current.byte_col) > (end.row, end.byte_col)
                        || (next.row, next.byte_col) > (current.row, current.byte_col)
                    {
                        end
                    } else {
                        start
                    };
                }
            }
        }
        if sets_preferred_cell {
            if let Some(cell) = document_position_cell(document, next) {
                state.preferred_cell_col = Some(cell);
            }
        }
        state.cursor = next;
        if !matches!(
            command,
            DocumentCommand::ScrollRows(_)
                | DocumentCommand::ScrollCursor(_)
                | DocumentCommand::PanColumns(_)
        ) {
            *scroll_top = scroll_to_show(*scroll_top, next.row, viewport_rows);
        }
        copy
    }

    #[allow(clippy::too_many_arguments)]
    pub fn position_at_mouse<D: DisplayDocument + ?Sized>(
        document: &mut D,
        event: MouseEvent,
        viewport: WindowViewport,
        gutter_pad_left: u16,
        scroll_top: RowIndex,
        scroll_left: u16,
    ) -> Option<DocPosition> {
        let total_rows = document.snapshot().total_rows;
        if viewport.rect.height == 0 || total_rows == 0 {
            return None;
        }
        Some(document_position_at_mouse(
            document,
            event,
            viewport,
            gutter_pad_left,
            scroll_top,
            scroll_left,
            total_rows,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    /// Handles `event`. The selection start follows its content while the
    /// event measures rows.
    pub fn handle_mouse<D: DisplayDocument + ?Sized>(
        state: &mut DocumentViewState,
        document: &mut D,
        event: MouseEvent,
        viewport: WindowViewport,
        gutter_pad_left: u16,
        scroll_top: RowIndex,
        scroll_left: u16,
        click_count: u8,
        vim_enabled: bool,
        vim_mode: &mut VimMode,
        now: Instant,
    ) -> (Status, Option<DocRange>) {
        state.set_marks(document.keep_marks(state.marks()));
        let handled = Self::handle_mouse_event(
            state,
            document,
            event,
            viewport,
            gutter_pad_left,
            scroll_top,
            scroll_left,
            click_count,
            vim_enabled,
            vim_mode,
            now,
        );
        state.set_marks(document.keep_marks(state.marks()));
        handled
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_mouse_event<D: DisplayDocument + ?Sized>(
        state: &mut DocumentViewState,
        document: &mut D,
        event: MouseEvent,
        viewport: WindowViewport,
        gutter_pad_left: u16,
        scroll_top: RowIndex,
        scroll_left: u16,
        click_count: u8,
        vim_enabled: bool,
        vim_mode: &mut VimMode,
        now: Instant,
    ) -> (Status, Option<DocRange>) {
        if !state.active {
            return (Status::Ignored, None);
        }
        let total_rows = document.snapshot().total_rows;
        state.materialized.adopt_document_total(total_rows);
        if viewport.rect.height == 0 || total_rows == 0 {
            return (Status::Consumed, None);
        }

        let raw_pos = document_position_at_mouse(
            document,
            event,
            viewport,
            gutter_pad_left,
            scroll_top,
            scroll_left,
            total_rows,
        );
        let pos = if let Some((start, end)) = atomic_object_bounds(document, total_rows, raw_pos) {
            match event.kind {
                MouseEventKind::Drag(MouseButton::Left) => {
                    let anchor = state
                        .selection_anchor
                        .or(state.drag_endpoint)
                        .unwrap_or(state.cursor);
                    if (raw_pos.row, raw_pos.byte_col) >= (anchor.row, anchor.byte_col) {
                        end
                    } else {
                        start
                    }
                }
                _ => {
                    let cell = document_position_cell(document, raw_pos).unwrap_or(0);
                    let first = document_position_cell(document, start).unwrap_or(0);
                    let last = document_position_cell(document, end).unwrap_or(0);
                    if raw_pos.row == start.row && cell <= first {
                        start
                    } else if raw_pos.row == end.row && cell >= last {
                        end
                    } else if raw_pos.row - start.row < end.row - raw_pos.row
                        || (raw_pos.row - start.row == end.row - raw_pos.row
                            && cell < (first + last) / 2)
                    {
                        start
                    } else {
                        end
                    }
                }
            }
        } else {
            raw_pos
        };

        let handled = match event.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                state.cursor = pos;
                state.drag_endpoint = Some(pos);
                state.selection_anchor = None;
                state.yank_flash = None;
                state.selection_includes_cursor_cell = false;
                let unit = match click_count {
                    2 => Some(SelectionUnit::Word),
                    3 => Some(SelectionUnit::Line),
                    _ => None,
                };
                state.unit_selection = unit.and_then(|unit| {
                    let range = unit_range_at(document, total_rows, unit, raw_pos)?;
                    state.selection_anchor = Some(range.start);
                    state.cursor = range.end;
                    Some(UnitSelection { unit, range })
                });
                if vim_enabled && matches!(*vim_mode, VimMode::Visual | VimMode::VisualLine) {
                    *vim_mode = VimMode::Normal;
                }
                (Status::Capture, None)
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some(selection) = state.unit_selection {
                    let (anchor, cursor) =
                        extend_unit_selection(document, total_rows, selection, raw_pos, pos);
                    state.selection_anchor = Some(anchor);
                    state.cursor = cursor;
                    state.selection_includes_cursor_cell = false;
                } else {
                    if state.selection_anchor.is_none() {
                        state.selection_anchor = state.drag_endpoint.or(Some(state.cursor));
                        state.selection_includes_cursor_cell = true;
                    }
                    state.cursor = pos;
                }
                state.drag_endpoint = Some(pos);
                state.yank_flash = None;
                (Status::Consumed, None)
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let copy = state
                    .selection_anchor
                    .map(|anchor| {
                        order_document_range_including_cursor_cell(
                            document,
                            anchor,
                            state.cursor,
                            state.selection_includes_cursor_cell,
                        )
                    })
                    .filter(|range| {
                        (range.start.row, range.start.byte_col)
                            < (range.end.row, range.end.byte_col)
                    });
                if state.selection_anchor.is_none() {
                    state.cursor = pos;
                }
                state.drag_endpoint = None;
                state.selection_anchor = None;
                state.selection_includes_cursor_cell = false;
                state.unit_selection = None;
                state.yank_flash = copy.map(|range| RowYankFlash {
                    range,
                    until: now + YANK_FLASH_DURATION,
                });
                if vim_enabled && matches!(*vim_mode, VimMode::Visual | VimMode::VisualLine) {
                    *vim_mode = VimMode::Normal;
                }
                (Status::Consumed, copy)
            }
            _ => return (Status::Ignored, None),
        };
        // Vertical motion and drag-endpoint restores start from this column.
        if let Some(cell) = document_position_cell(document, state.cursor) {
            state.preferred_cell_col = Some(cell);
        }
        handled
    }
}

fn document_position_at_mouse<D: DisplayDocument + ?Sized>(
    document: &mut D,
    event: MouseEvent,
    viewport: WindowViewport,
    gutter_pad_left: u16,
    scroll_top: RowIndex,
    scroll_left: u16,
    total_rows: RowIndex,
) -> DocPosition {
    let height = viewport.rect.height.max(1);
    let rel_row = event
        .row
        .saturating_sub(viewport.rect.y)
        .min(height.saturating_sub(1));
    let rel_col = event
        .column
        .saturating_sub(viewport.rect.x)
        .saturating_sub(viewport.gutter_width)
        .saturating_sub(gutter_pad_left)
        .min(viewport.content_width.saturating_sub(1));
    let row = scroll_top
        .saturating_add(rel_row as RowIndex)
        .min(total_rows.saturating_sub(1));
    let byte_col =
        document_byte_col_at_cell(document, row, rel_col as usize + scroll_left as usize)
            .unwrap_or(0);
    DocPosition { row, byte_col }
}

fn atomic_object_bounds<D: DisplayDocument + ?Sized>(
    document: &mut D,
    total_rows: RowIndex,
    position: DocPosition,
) -> Option<(DocPosition, DocPosition)> {
    let row = document
        .materialize(position.row..position.row.saturating_add(1))
        .rows
        .into_iter()
        .next()?;
    let range = row
        .atomic_ranges
        .iter()
        .find(|range| range.bytes.contains(&position.byte_col))
        .or_else(|| {
            row.atomic_ranges
                .iter()
                .find(|range| range.bytes.end == position.byte_col)
        })?;
    let first = position.row.checked_sub(u64::from(range.span.row))?;
    let last = first.checked_add(u64::from(range.span.object.image.rows).checked_sub(1)?)?;
    if last >= total_rows {
        return None;
    }
    let start_col = text::byte_to_cell(&row.text, range.bytes.start);
    let end_col = text::byte_to_cell(&row.text, range.bytes.end);
    let first_line = document_row_string(document, first)?;
    let last_line = document_row_string(document, last)?;
    Some((
        DocPosition {
            row: first,
            byte_col: text::cell_to_byte(&first_line, start_col),
        },
        DocPosition {
            row: last,
            byte_col: text::cell_to_byte(&last_line, end_col),
        },
    ))
}

/// The `unit` around `position`: the atomic object or whitespace-delimited
/// word there, or its soft-wrapped line. `None` on whitespace.
fn unit_range_at<D: DisplayDocument + ?Sized>(
    document: &mut D,
    total_rows: RowIndex,
    unit: SelectionUnit,
    position: DocPosition,
) -> Option<DocRange> {
    match unit {
        SelectionUnit::Word => {
            if let Some((start, end)) = atomic_object_bounds(document, total_rows, position) {
                return Some(DocRange { start, end });
            }
            let row = document_row_string(document, position.row)?;
            let col = text::snap_grapheme(&row, position.byte_col.min(row.len()));
            let (start, end) = text::big_word_range_at_transparent(&row, col, &[])?;
            Some(DocRange {
                start: DocPosition {
                    row: position.row,
                    byte_col: start,
                },
                end: DocPosition {
                    row: position.row,
                    byte_col: end,
                },
            })
        }
        SelectionUnit::Line => {
            let (first, last) = document_copy_group_range(document, total_rows, position.row)?;
            Some(DocRange {
                start: DocPosition {
                    row: first,
                    byte_col: 0,
                },
                end: DocPosition {
                    row: last,
                    byte_col: document_row_string(document, last).map_or(0, |row| row.len()),
                },
            })
        }
    }
}

/// The anchor and cursor of `selection` dragged to `raw_pos`: the clicked
/// unit, grown to the whole unit under the pointer once it leaves it.
fn extend_unit_selection<D: DisplayDocument + ?Sized>(
    document: &mut D,
    total_rows: RowIndex,
    selection: UnitSelection,
    raw_pos: DocPosition,
    pos: DocPosition,
) -> (DocPosition, DocPosition) {
    let DocRange { start, end } = selection.range;
    let at = |p: &DocPosition| (p.row, p.byte_col);
    if at(&raw_pos) < at(&start) {
        let cursor = unit_range_at(document, total_rows, selection.unit, raw_pos)
            .map_or(pos, |range| range.start);
        (end, std::cmp::min_by_key(cursor, start, at))
    } else if at(&raw_pos) >= at(&end) {
        let cursor = unit_range_at(document, total_rows, selection.unit, raw_pos)
            .map_or(pos, |range| range.end);
        (start, std::cmp::max_by_key(cursor, end, at))
    } else {
        (start, end)
    }
}

fn document_copy_group_range<D: DisplayDocument + ?Sized>(
    document: &mut D,
    total_rows: RowIndex,
    row: RowIndex,
) -> Option<(RowIndex, RowIndex)> {
    if total_rows == 0 || row >= total_rows {
        return None;
    }
    let mut first = row;
    while first > 0 && document_row_break_before(document, first) == Some(RowBreak::Soft) {
        first -= 1;
    }

    let mut last = row;
    while last.saturating_add(1) < total_rows
        && document_row_break_before(document, last.saturating_add(1)) == Some(RowBreak::Soft)
    {
        last = last.saturating_add(1);
    }

    Some((first, last))
}

fn document_row_break_before<D: DisplayDocument + ?Sized>(
    document: &mut D,
    row: RowIndex,
) -> Option<RowBreak> {
    if row == 0 {
        return None;
    }
    document
        .materialize(row.saturating_sub(1)..row.saturating_add(1))
        .rows
        .into_iter()
        .nth(1)
        .and_then(|row| row.break_before)
}
fn move_document_cursor_to_row_preserving_cell<D: DisplayDocument + ?Sized>(
    document: &mut D,
    state: &mut DocumentViewState,
    cursor: &mut DocPosition,
    row: RowIndex,
) {
    let total_rows = document.snapshot().total_rows;
    if total_rows == 0 {
        return;
    }
    let row = row.min(total_rows.saturating_sub(1));
    let cell = state
        .preferred_cell_col
        .or_else(|| document_position_cell(document, *cursor))
        .unwrap_or(0);
    cursor.row = row;
    cursor.byte_col = document_byte_col_at_cell(document, row, cell).unwrap_or(0);
    state.preferred_cell_col = Some(cell);
}

pub(super) fn document_position_cell<D: DisplayDocument + ?Sized>(
    document: &mut D,
    position: DocPosition,
) -> Option<usize> {
    let row = document
        .materialize(position.row..position.row.saturating_add(1))
        .rows
        .into_iter()
        .next()?;
    let byte_col = text::snap_grapheme(&row.text, position.byte_col.min(row.text.len()));
    Some(text::byte_to_cell(&row.text, byte_col))
}

pub(super) fn document_byte_col_at_cell<D: DisplayDocument + ?Sized>(
    document: &mut D,
    row: RowIndex,
    cell: usize,
) -> Option<usize> {
    let row = document
        .materialize(row..row.saturating_add(1))
        .rows
        .into_iter()
        .next()?;
    Some(text::cell_to_byte(&row.text, cell))
}

/// The rows or text span `motion` covers from `current`, and where the cursor
/// lands afterwards (the start of the span, as in vim).
fn operator_range<D: DisplayDocument + ?Sized>(
    document: &mut D,
    current: DocPosition,
    total_rows: RowIndex,
    motion: Motion,
    count: Option<usize>,
    env: RowEnv,
) -> Option<(DocRange, DocPosition)> {
    let rows = |a: RowIndex, b: RowIndex| DocRange {
        start: DocPosition {
            row: a.min(b),
            byte_col: 0,
        },
        end: DocPosition {
            row: a.max(b).saturating_add(1).min(total_rows),
            byte_col: 0,
        },
    };
    let keep_column = |document: &mut D, row: RowIndex| {
        let line = document_row_string(document, row).unwrap_or_default();
        DocPosition {
            row,
            byte_col: text::snap_grapheme(&line, current.byte_col.min(line.len())),
        }
    };

    let (target, reach) = resolve_rows(document, current, motion, count, env)?;
    if reach == Reach::Linewise {
        return Some((
            rows(current.row, target.row),
            keep_column(document, current.row.min(target.row)),
        ));
    }
    let (start, mut end) = if (target.row, target.byte_col) < (current.row, current.byte_col) {
        (target, current)
    } else {
        (current, target)
    };
    if reach == Reach::Inclusive {
        end = advance_document_position_if_on_char(document, end, true);
    } else if end.byte_col == 0 && end.row > start.row {
        // An exclusive motion that ends in column 0 stops at the end of the
        // previous row, and takes whole rows when it starts at the row's indent.
        let prev = end.row - 1;
        let line = document_row_string(document, start.row)?;
        let indent = line.len() - line.trim_start_matches([' ', '\t']).len();
        if start.byte_col <= indent {
            return Some((rows(start.row, prev), keep_column(document, start.row)));
        }
        end = DocPosition {
            row: prev,
            byte_col: document_row_string(document, prev)?.len(),
        };
    }
    (start != end).then_some((DocRange { start, end }, start))
}

/// The byte span `motion` covers from `cpos` in plain buffer text, and where the
/// cursor lands afterwards.
fn buffer_operator_range(
    source: &str,
    cpos: usize,
    motion: Motion,
    count: Option<usize>,
) -> Option<(Range<usize>, usize)> {
    let (target, reach) = resolve(source, cpos, motion, count, Use::Operator)?;
    match operator_span(source, cpos, target, reach)? {
        Span::Chars(start, end) => Some((start..end, start)),
        Span::Lines(start, end) | Span::AdjustedLines(start, end) => Some((
            start..(end + 1).min(source.len()),
            text::line_start(source, cpos.min(target)),
        )),
    }
}

fn order_document_range_including_cursor_cell<D: DisplayDocument + ?Sized>(
    document: &mut D,
    a: DocPosition,
    b: DocPosition,
    include_cursor_cell: bool,
) -> DocRange {
    if (a.row, a.byte_col) <= (b.row, b.byte_col) {
        DocRange {
            start: a,
            end: advance_document_position_if_on_char(document, b, include_cursor_cell),
        }
    } else {
        DocRange {
            start: b,
            end: advance_document_position_if_on_char(document, a, include_cursor_cell),
        }
    }
}

fn advance_document_position_if_on_char<D: DisplayDocument + ?Sized>(
    document: &mut D,
    mut pos: DocPosition,
    advance: bool,
) -> DocPosition {
    if !advance {
        return pos;
    }
    let total_rows = document.snapshot().total_rows;
    if let Some((_, end)) = atomic_object_bounds(document, total_rows, pos) {
        return end;
    }
    let Some(row) = document
        .materialize(pos.row..pos.row.saturating_add(1))
        .rows
        .into_iter()
        .next()
    else {
        return pos;
    };
    let byte_col = text::snap_grapheme(&row.text, pos.byte_col.min(row.text.len()));
    if byte_col < row.text.len() && row.text.as_bytes()[byte_col] != b'\n' {
        pos.byte_col = text::next_grapheme_boundary(&row.text, byte_col);
    }
    pos
}

/// `object` around `cursor`, over the rows on either side, or grown from a
/// Visual selection at `visual` (its anchor, and whether it is linewise), as the
/// prompt selects it.
fn document_text_object_range<D: DisplayDocument + ?Sized>(
    document: &mut D,
    total_rows: RowIndex,
    cursor: DocPosition,
    visual: Option<(DocPosition, bool)>,
    object: DocumentTextObject,
) -> Option<RowTextObjectSelection> {
    let spec = object.spec;
    if spec.kind == TextObjectKind::CodeBlock {
        return document_code_block_text_object(document, cursor.row, spec.inner);
    }
    // Objects held to a line fail for good; the rest may lie past the rows loaded.
    let failed = match spec.kind {
        TextObjectKind::Quote(_) | TextObjectKind::AnyQuote | TextObjectKind::Line => {
            Edges::default()
        }
        _ => Edges::BOTH,
    };
    let anchor_row = visual.map_or(cursor.row, |(anchor, _)| anchor.row);
    let around = cursor.row.min(anchor_row)..cursor.row.max(anchor_row).saturating_add(1);
    over_rows(document, around, total_rows, ScanBound::Block, |window| {
        let place = || {
            let area = match visual {
                Some((anchor, linewise)) => Some(VisualArea {
                    anchor: window.offset(anchor)?,
                    linewise,
                }),
                None => None,
            };
            Some((window.offset(cursor)?, area))
        };
        let Some((at, area)) = place() else {
            return (None, Edges::default());
        };
        match select_object(&window.text, at, area, spec, object.count) {
            Ok(selection) => {
                let low = selection.start.min(selection.end);
                let high = selection.start.max(selection.end);
                let mut edges = window.edges(low..high);
                // One around the cursor may open above the rows loaded.
                edges.before |= selection.ahead;
                (
                    Some(RowTextObjectSelection {
                        start: window.position(selection.start),
                        cursor: window.position(selection.end),
                        include_cursor_cell: selection.inclusive,
                        linewise: selection.linewise,
                    }),
                    edges,
                )
            }
            Err(_) => (None, failed),
        }
    })
}

/// `ic` and `ac`: the rows of the code block holding `row`, or else of the
/// next one below it. `ic` is the code itself and `ac` its rows, which copy as
/// fenced markdown.
fn document_code_block_text_object<D: DisplayDocument + ?Sized>(
    document: &mut D,
    row: RowIndex,
    inner: bool,
) -> Option<RowTextObjectSelection> {
    let row = find_row(document, row, true, SCAN_LIMIT_ROWS, |row| row.code_block).ok()?;
    let prose = |row: &DisplayRow| !row.code_block;
    let first =
        find_row(document, row, false, RowIndex::MAX, prose).map_or_else(|top| top, |row| row + 1);
    let last =
        find_row(document, row, true, RowIndex::MAX, prose).map_or_else(|end| end, |row| row - 1);
    let end = if inner {
        let tail = document.materialize(last..last + 1).rows;
        DocPosition {
            row: last,
            byte_col: tail.first().map_or(0, |tail| tail.text.len()),
        }
    } else {
        DocPosition {
            row: last,
            byte_col: 0,
        }
    };
    Some(RowTextObjectSelection {
        start: DocPosition {
            row: first,
            byte_col: 0,
        },
        cursor: end,
        include_cursor_cell: false,
        linewise: !inner,
    })
}

fn pan_document_columns<D: DisplayDocument + ?Sized>(
    document: &mut D,
    state: DocumentViewState,
    scroll_left: u16,
    delta: isize,
    viewport_cols: u16,
) -> u16 {
    if viewport_cols == 0 || delta == 0 {
        return scroll_left;
    }
    let rows = document
        .materialize(state.materialized.materialized_range())
        .rows;
    let max_width = rows
        .iter()
        .map(|row| text::byte_to_cell(&row.text, row.text.len()) as u16)
        .max()
        .unwrap_or(0);
    let max_scroll = max_width.saturating_sub(viewport_cols);
    let cur = scroll_left.min(max_scroll);
    (cur as isize + delta).clamp(0, max_scroll as isize) as u16
}

fn order_doc_range_including_cursor_cell(
    buf: &Buffer,
    materialized: MaterializedRows,
    a: DocPosition,
    b: DocPosition,
    include_cursor_cell: bool,
) -> DocRange {
    if (a.row, a.byte_col) <= (b.row, b.byte_col) {
        DocRange {
            start: a,
            end: advance_doc_position_if_on_char(buf, materialized, b, include_cursor_cell),
        }
    } else {
        DocRange {
            start: b,
            end: advance_doc_position_if_on_char(buf, materialized, a, include_cursor_cell),
        }
    }
}

fn advance_doc_position_if_on_char(
    buf: &Buffer,
    materialized: MaterializedRows,
    mut pos: DocPosition,
    advance: bool,
) -> DocPosition {
    if !advance {
        return pos;
    }
    let local = materialized
        .local_row(pos.row)
        .min(buf.lines().len().saturating_sub(1) as RowIndex);
    let Some(line) = buf.get_line(row_to_usize(local)) else {
        return pos;
    };
    if pos.byte_col < line.len() && line.as_bytes()[pos.byte_col] != b'\n' {
        pos.byte_col = text::next_grapheme_boundary(line, pos.byte_col);
    }
    pos
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::motions::WordTo;
    use crate::row::{DisplayAction, RowBreak, StaticRowsDocument};
    use crate::text::CharClass;
    use smelt_buffer::buffer::SpanAction;

    fn word_cmd(to: WordTo, count: usize) -> DocumentCommand {
        DocumentCommand::Move {
            motion: Motion::Word(to, CharClass::Word),
            count: Some(count),
        }
    }

    fn state_for_rows(total_rows: RowIndex) -> DocumentViewState {
        DocumentViewState {
            active: true,
            materialized: MaterializedRows {
                clamped_scroll: 0,
                row_base: 0,
                total_rows,
                materialized_rows: total_rows,
            },
            ..DocumentViewState::default()
        }
    }

    /// Ten rows whose block motions of kind `u` land on `landing`; other kinds
    /// are unbound.
    struct BlockRows {
        rows: StaticRowsDocument,
        landing: Option<DocPosition>,
    }

    impl BlockRows {
        fn new(landing: Option<DocPosition>) -> Self {
            Self {
                rows: StaticRowsDocument::from_text_rows(
                    (0..10).map(|row| format!("row {row}")).collect(),
                ),
                landing,
            }
        }
    }

    impl DisplayDocument for BlockRows {
        fn snapshot(&mut self) -> crate::DisplaySnapshot {
            self.rows.snapshot()
        }

        fn materialize(&mut self, range: Range<RowIndex>) -> DisplayRows {
            self.rows.materialize(range)
        }

        fn copy_range(&mut self, range: TextRange) -> Option<crate::CopyOutput> {
            self.rows.copy_range(range)
        }

        fn block_landing(
            &mut self,
            _from: DocPosition,
            kind: char,
            _forward: bool,
            _count: usize,
        ) -> Option<DocPosition> {
            self.landing.filter(|_| kind == 'u')
        }
    }

    /// The cursor and scroll after the block motion `kind` from row 5 in a
    /// viewport of `viewport_rows`.
    fn block_move(
        landing: Option<DocPosition>,
        kind: char,
        forward: bool,
        viewport_rows: u16,
    ) -> (DocPosition, RowIndex) {
        let mut doc = BlockRows::new(landing);
        let mut state = DocumentViewState {
            active: true,
            materialized: MaterializedRows {
                clamped_scroll: 0,
                row_base: 0,
                total_rows: 10,
                materialized_rows: 10,
            },
            cursor: DocPosition {
                row: 5,
                byte_col: 2,
            },
            ..DocumentViewState::default()
        };
        let mut mode = VimMode::Normal;
        let mut scroll_top = 3;
        let mut scroll_left = 0;
        DocumentViewExecutor::execute(
            &mut state,
            &mut doc,
            DocumentCommand::Move {
                motion: Motion::Block(BlockMotion { kind, forward }),
                count: Some(1),
            },
            &mut mode,
            &mut scroll_top,
            &mut scroll_left,
            viewport_rows,
            80,
            ScrollPolicy::default(),
            Instant::now(),
        );
        (state.cursor, scroll_top)
    }

    #[test]
    fn block_move_lands_on_the_block_text_and_scrolls_it_into_view() {
        let home = DocPosition {
            row: 2,
            byte_col: 1,
        };
        assert_eq!(block_move(Some(home), 'u', false, 4), (home, 2));
        let home = DocPosition {
            row: 8,
            byte_col: 1,
        };
        assert_eq!(block_move(Some(home), 'u', true, 4), (home, 5));
    }

    #[test]
    fn block_move_stays_put_past_the_last_block() {
        let cursor = DocPosition {
            row: 5,
            byte_col: 2,
        };
        assert_eq!(block_move(None, 'u', false, 4), (cursor, 3));
        assert_eq!(block_move(None, 'u', true, 4), (cursor, 3));
    }

    #[test]
    fn block_move_leaves_the_cursor_for_unbound_kinds() {
        let home = DocPosition {
            row: 8,
            byte_col: 1,
        };
        let (cursor, scroll_top) = block_move(Some(home), 'q', true, 4);
        assert_eq!((cursor.row, scroll_top), (5, 3));
    }

    #[test]
    fn block_move_has_nowhere_to_go_in_documents_without_blocks() {
        let mut doc = StaticRowsDocument::from_text_rows(vec!["a".into(), "b".into()]);
        let cursor = DocPosition {
            row: 1,
            byte_col: 1,
        };
        let env = RowEnv {
            total_rows: 2,
            vim_mode: VimMode::Normal,
            usage: Use::Move,
            scroll_top: 0,
            viewport_rows: 10,
        };
        let motion = Motion::Block(BlockMotion {
            kind: 'u',
            forward: false,
        });
        assert_eq!(resolve_rows(&mut doc, cursor, motion, None, env), None);
    }

    fn execute(
        doc: &mut StaticRowsDocument,
        state: &mut DocumentViewState,
        command: DocumentCommand,
        viewport_rows: u16,
    ) -> Option<DocRange> {
        let mut mode = VimMode::Normal;
        let mut scroll_top = 0;
        let mut scroll_left = 0;
        DocumentViewExecutor::execute(
            state,
            doc,
            command,
            &mut mode,
            &mut scroll_top,
            &mut scroll_left,
            viewport_rows,
            80,
            ScrollPolicy::default(),
            Instant::now(),
        )
    }

    fn mouse_event(kind: MouseEventKind, x: u16, y: u16) -> MouseEvent {
        MouseEvent {
            kind,
            row: y,
            column: x,
            modifiers: crossterm::event::KeyModifiers::NONE,
        }
    }

    fn test_viewport(rows: u16) -> WindowViewport {
        WindowViewport::new(
            smelt_term::Rect::new(0, 0, 80, rows),
            80,
            rows as RowIndex,
            0,
            None,
        )
    }

    #[test]
    fn document_executor_handles_mouse_word_and_row_group_selection() {
        let mut doc = StaticRowsDocument::new(vec![
            DisplayRow::new("intro".into(), std::iter::once(0..5).collect()),
            DisplayRow::new("soft one".into(), std::iter::once(0..8).collect())
                .with_break_before(RowBreak::Hard),
            DisplayRow::new("soft two".into(), std::iter::once(0..8).collect())
                .with_break_before(RowBreak::Soft),
            DisplayRow::new("next".into(), std::iter::once(0..4).collect())
                .with_break_before(RowBreak::Hard),
        ]);
        let mut state = state_for_rows(4);
        let mut mode = VimMode::Normal;

        let (status, range) = DocumentViewExecutor::handle_mouse(
            &mut state,
            &mut doc,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 2, 1),
            test_viewport(4),
            0,
            0,
            0,
            2,
            true,
            &mut mode,
            Instant::now(),
        );
        assert_eq!(status, Status::Capture);
        assert_eq!(range, None);
        assert_eq!(
            state.selection_anchor,
            Some(DocPosition {
                row: 1,
                byte_col: 0
            })
        );
        assert_eq!(state.cursor.byte_col, "soft".len());
        let (_, range) = DocumentViewExecutor::handle_mouse(
            &mut state,
            &mut doc,
            mouse_event(MouseEventKind::Up(MouseButton::Left), 2, 1),
            test_viewport(4),
            0,
            0,
            0,
            2,
            true,
            &mut mode,
            Instant::now(),
        );
        assert_eq!(
            range,
            Some(DocRange {
                start: DocPosition {
                    row: 1,
                    byte_col: 0
                },
                end: DocPosition {
                    row: 1,
                    byte_col: "soft".len()
                }
            })
        );

        let (status, _) = DocumentViewExecutor::handle_mouse(
            &mut state,
            &mut doc,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 2, 2),
            test_viewport(4),
            0,
            0,
            0,
            3,
            true,
            &mut mode,
            Instant::now(),
        );
        assert_eq!(status, Status::Capture);
        let (_, range) = DocumentViewExecutor::handle_mouse(
            &mut state,
            &mut doc,
            mouse_event(MouseEventKind::Up(MouseButton::Left), 2, 2),
            test_viewport(4),
            0,
            0,
            0,
            3,
            true,
            &mut mode,
            Instant::now(),
        );
        assert_eq!(
            range,
            Some(DocRange {
                start: DocPosition {
                    row: 1,
                    byte_col: 0
                },
                end: DocPosition {
                    row: 2,
                    byte_col: "soft two".len()
                }
            })
        );
    }

    fn test_atomic_object(rows: u16) -> std::sync::Arc<smelt_buffer::buffer::AtomicObject> {
        smelt_buffer::buffer::AtomicObject::new(std::sync::Arc::new(smelt_term::RasterImage {
            id: 1,
            png_base64: "".into(),
            cols: 2,
            rows,
        }))
    }

    fn atomic_row(
        text: String,
        bytes: Range<usize>,
        object: &std::sync::Arc<smelt_buffer::buffer::AtomicObject>,
        row: u16,
    ) -> DisplayRow {
        let mut display = DisplayRow::new(text, vec![]);
        display.atomic_ranges.push(crate::row::DisplayAtomicRange {
            bytes,
            span: smelt_buffer::buffer::AtomicSpan {
                object: std::sync::Arc::clone(object),
                row,
            },
        });
        display
    }

    #[test]
    fn graphic_rows_are_atomic_for_keyboard_and_mouse_selection() {
        // Atomic behavior must not depend on terminal placeholder glyphs.
        let image = "ab";
        let object = test_atomic_object(2);
        let mut doc = StaticRowsDocument::new(vec![
            DisplayRow::new("before".into(), vec![]),
            atomic_row(format!("  {image}"), 2..4, &object, 0).with_break_before(RowBreak::Hard),
            atomic_row(format!("  {image}"), 2..4, &object, 1).with_break_before(RowBreak::Soft),
            DisplayRow::new("after".into(), vec![]).with_break_before(RowBreak::Hard),
        ]);
        let start = DocPosition {
            row: 1,
            byte_col: 2,
        };
        let end = DocPosition {
            row: 2,
            byte_col: 2 + image.len(),
        };
        assert_eq!(
            atomic_object_bounds(
                &mut doc,
                4,
                DocPosition {
                    row: 2,
                    byte_col: 0,
                },
            ),
            None,
        );
        let mut state = state_for_rows(4);
        state.cursor = DocPosition {
            row: 0,
            byte_col: 0,
        };
        state.preferred_cell_col = Some(2);
        execute(&mut doc, &mut state, DocumentCommand::MoveRows(1), 4);
        assert_eq!(state.cursor, start);
        execute(&mut doc, &mut state, DocumentCommand::MoveRows(1), 4);
        assert_eq!(state.cursor, end);
        execute(&mut doc, &mut state, DocumentCommand::MoveRows(-1), 4);
        assert_eq!(state.cursor, start);
        execute(
            &mut doc,
            &mut state,
            DocumentCommand::moving(Motion::Right),
            4,
        );
        assert_eq!(state.cursor, end);
        execute(&mut doc, &mut state, DocumentCommand::MoveRows(1), 4);
        assert_eq!(state.cursor.row, 3);
        execute(&mut doc, &mut state, DocumentCommand::MoveRows(-1), 4);
        assert_eq!(state.cursor, end);

        let mut mode = VimMode::Normal;
        let mut mouse = |state: &mut DocumentViewState, kind, row, col| {
            DocumentViewExecutor::handle_mouse(
                state,
                &mut doc,
                mouse_event(kind, col, row),
                test_viewport(4),
                0,
                0,
                0,
                1,
                false,
                &mut mode,
                Instant::now(),
            )
            .1
        };
        mouse(&mut state, MouseEventKind::Down(MouseButton::Left), 0, 2);
        mouse(&mut state, MouseEventKind::Drag(MouseButton::Left), 1, 4);
        assert_eq!(state.cursor, end);
        mouse(&mut state, MouseEventKind::Drag(MouseButton::Left), 2, 2);
        mouse(&mut state, MouseEventKind::Drag(MouseButton::Left), 1, 3);
        assert_eq!(state.cursor, end);
        let selection = mouse(&mut state, MouseEventKind::Up(MouseButton::Left), 1, 3).unwrap();
        assert_eq!(state.cursor, end);
        assert_eq!(state.preferred_cell_col, Some(4));
        assert_eq!(
            selection.start,
            DocPosition {
                row: 0,
                byte_col: 2
            }
        );
        assert_eq!(selection.end, end);

        mouse(&mut state, MouseEventKind::Down(MouseButton::Left), 3, 2);
        mouse(&mut state, MouseEventKind::Drag(MouseButton::Left), 2, 2);
        mouse(&mut state, MouseEventKind::Drag(MouseButton::Left), 1, 4);
        assert_eq!(state.cursor, start);
        let selection = mouse(&mut state, MouseEventKind::Up(MouseButton::Left), 1, 4).unwrap();
        assert_eq!(state.cursor, start);
        assert_eq!(state.preferred_cell_col, Some(2));
        assert_eq!(selection.start, start);
        assert_eq!(
            selection.end,
            DocPosition {
                row: 3,
                byte_col: 3
            }
        );

        mouse(&mut state, MouseEventKind::Down(MouseButton::Left), 2, 0);
        assert_eq!(
            state.cursor,
            DocPosition {
                row: 2,
                byte_col: 0,
            },
        );

        let (_, selection) = DocumentViewExecutor::handle_mouse(
            &mut state,
            &mut doc,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 3, 1),
            test_viewport(4),
            0,
            0,
            0,
            2,
            false,
            &mut mode,
            Instant::now(),
        );
        assert!(selection.is_none());
        assert_eq!(state.selection_anchor, Some(start));
        assert_eq!(state.cursor, end);
    }

    #[test]
    fn document_executor_moves_by_rows_words_pages_and_edges() {
        let mut doc = StaticRowsDocument::from_text_rows(vec![
            "alpha beta".into(),
            "gamma".into(),
            "delta".into(),
            "omega".into(),
        ]);
        let mut state = state_for_rows(4);

        execute(&mut doc, &mut state, word_cmd(WordTo::Next, 1), 2);
        assert_eq!(state.cursor.byte_col, "alpha ".len());

        execute(&mut doc, &mut state, DocumentCommand::MoveRows(1), 2);
        assert_eq!(state.cursor.row, 1);
        assert_eq!(state.cursor.byte_col, "gamma".len());

        execute(&mut doc, &mut state, DocumentCommand::PageRows(1), 2);
        assert_eq!(state.cursor.row, 3);

        execute(
            &mut doc,
            &mut state,
            DocumentCommand::moving(Motion::BufferStart),
            2,
        );
        assert_eq!(
            state.cursor,
            DocPosition {
                row: 0,
                byte_col: 5
            }
        );

        execute(
            &mut doc,
            &mut state,
            DocumentCommand::moving(Motion::BufferEnd),
            2,
        );
        assert_eq!(state.cursor.row, 3);
    }

    #[test]
    fn inline_image_boundaries_do_not_include_adjacent_text() {
        let image = "ab";
        let line = format!("before {image} after {image} tail");
        let first = test_atomic_object(1);
        let second = test_atomic_object(1);
        let start_byte = "before ".len();
        let second_start = start_byte + image.len() + " after ".len();
        let mut display = atomic_row(line, start_byte..start_byte + image.len(), &first, 0);
        display.atomic_ranges.push(crate::row::DisplayAtomicRange {
            bytes: second_start..second_start + image.len(),
            span: smelt_buffer::buffer::AtomicSpan {
                object: second,
                row: 0,
            },
        });
        let mut doc = StaticRowsDocument::new(vec![display]);
        let start = DocPosition {
            row: 0,
            byte_col: "before ".len(),
        };
        let end = DocPosition {
            byte_col: start.byte_col + image.len(),
            ..start
        };
        let mut state = state_for_rows(1);
        state.cursor = start;
        execute(
            &mut doc,
            &mut state,
            DocumentCommand::moving(Motion::Right),
            1,
        );
        assert_eq!(state.cursor, end);
        execute(
            &mut doc,
            &mut state,
            DocumentCommand::moving(Motion::Left),
            1,
        );
        assert_eq!(state.cursor, start);
        assert_eq!(
            atomic_object_bounds(
                &mut doc,
                1,
                DocPosition {
                    row: 0,
                    byte_col: end.byte_col + 2
                }
            ),
            None
        );
        DocumentViewExecutor::handle_mouse(
            &mut state,
            &mut doc,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 8, 0),
            test_viewport(1),
            0,
            0,
            0,
            2,
            false,
            &mut VimMode::Normal,
            Instant::now(),
        );
        assert_eq!(state.selection_anchor, Some(start));
        assert_eq!(state.cursor, end);
    }

    #[test]
    fn adjacent_atomic_images_remain_separate_objects() {
        let first = test_atomic_object(1);
        let second = test_atomic_object(1);
        let mut row = atomic_row("abab".into(), 0..2, &first, 0);
        row.atomic_ranges.push(crate::row::DisplayAtomicRange {
            bytes: 2..4,
            span: smelt_buffer::buffer::AtomicSpan {
                object: second,
                row: 0,
            },
        });
        let mut doc = StaticRowsDocument::new(vec![row]);
        assert_eq!(
            atomic_object_bounds(
                &mut doc,
                1,
                DocPosition {
                    row: 0,
                    byte_col: 2
                }
            ),
            Some((
                DocPosition {
                    row: 0,
                    byte_col: 2
                },
                DocPosition {
                    row: 0,
                    byte_col: 4
                }
            ))
        );
        let mut state = state_for_rows(1);
        state.cursor.byte_col = 2;
        execute(
            &mut doc,
            &mut state,
            DocumentCommand::moving(Motion::Right),
            1,
        );
        assert_eq!(state.cursor.byte_col, 4);
        let (_, selection) = DocumentViewExecutor::handle_mouse(
            &mut state,
            &mut doc,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 2, 0),
            test_viewport(1),
            0,
            0,
            0,
            2,
            false,
            &mut VimMode::Normal,
            Instant::now(),
        );
        assert!(selection.is_none());
        assert_eq!(state.selection_anchor.unwrap().byte_col, 2);
        assert_eq!(state.cursor.byte_col, 4);
    }

    #[test]
    fn document_executor_yanks_character_and_linewise_ranges() {
        let mut doc =
            StaticRowsDocument::from_text_rows(vec!["alpha".into(), "beta".into(), "gamma".into()]);
        let mut state = state_for_rows(3);

        execute(&mut doc, &mut state, DocumentCommand::StartVisual, 3);
        execute(
            &mut doc,
            &mut state,
            DocumentCommand::GotoPosition(DocPosition {
                row: 0,
                byte_col: 2,
            }),
            3,
        );
        let range = execute(&mut doc, &mut state, DocumentCommand::YankSelection, 3)
            .expect("characterwise range");
        assert_eq!(
            range.start,
            DocPosition {
                row: 0,
                byte_col: 0
            }
        );
        assert_eq!(
            range.end,
            DocPosition {
                row: 0,
                byte_col: 3
            }
        );

        execute(
            &mut doc,
            &mut state,
            DocumentCommand::GotoPosition(DocPosition {
                row: 0,
                byte_col: 0,
            }),
            3,
        );
        execute(&mut doc, &mut state, DocumentCommand::StartVisualLine, 3);
        execute(&mut doc, &mut state, DocumentCommand::goto_row(2), 3);
        let range = execute(
            &mut doc,
            &mut state,
            DocumentCommand::YankSelectionLinewise,
            3,
        )
        .expect("linewise range");
        assert_eq!(
            range.start,
            DocPosition {
                row: 0,
                byte_col: 0
            }
        );
        assert_eq!(
            range.end,
            DocPosition {
                row: 3,
                byte_col: 0
            }
        );
    }

    fn code_block_document() -> StaticRowsDocument {
        let row = |text: &str, code: bool| {
            DisplayRow::new(text.into(), std::iter::once(0..text.len()).collect())
                .with_code_block(code)
        };
        StaticRowsDocument::new(vec![
            row("before", false),
            row("fn main() {", true),
            row("    wrapped line", true),
            row("}", true),
            row("", false),
            row("other", true),
        ])
    }

    #[test]
    fn yank_code_block_takes_the_code_rows_and_a_code_block_takes_the_rows_whole() {
        let mut state = state_for_rows(6);
        state.cursor = DocPosition {
            row: 2,
            byte_col: 3,
        };
        let inner = execute(
            &mut code_block_document(),
            &mut state,
            DocumentCommand::YankTextObject(DocumentTextObject::new(true, 'c').unwrap()),
            6,
        )
        .expect("inner range");
        assert_eq!(
            (inner.start, inner.end),
            (
                DocPosition {
                    row: 1,
                    byte_col: 0
                },
                DocPosition {
                    row: 3,
                    byte_col: 1
                }
            )
        );

        state.cursor = DocPosition {
            row: 3,
            byte_col: 0,
        };
        let around = execute(
            &mut code_block_document(),
            &mut state,
            DocumentCommand::YankTextObject(DocumentTextObject::new(false, 'c').unwrap()),
            6,
        )
        .expect("around range");
        assert_eq!(
            (around.start, around.end),
            (
                DocPosition {
                    row: 1,
                    byte_col: 0
                },
                DocPosition {
                    row: 4,
                    byte_col: 0
                }
            )
        );
    }

    #[test]
    fn code_block_object_takes_the_next_block_below_the_cursor() {
        let mut state = state_for_rows(6);
        state.cursor = DocPosition {
            row: 4,
            byte_col: 0,
        };
        let range = execute(
            &mut code_block_document(),
            &mut state,
            DocumentCommand::YankTextObject(DocumentTextObject::new(true, 'c').unwrap()),
            6,
        )
        .expect("next block");
        let other = DocPosition {
            row: 5,
            byte_col: 0,
        };
        assert_eq!((range.start, range.end.row), (other, 5));
        assert_eq!(state.cursor, other, "the cursor moves to the block");

        let mut prose = StaticRowsDocument::from_text_rows(vec!["a".into(), "b".into()]);
        let mut state = state_for_rows(2);
        assert_eq!(
            execute(
                &mut prose,
                &mut state,
                DocumentCommand::YankTextObject(DocumentTextObject::new(true, 'c').unwrap()),
                2,
            ),
            None,
            "no block below the cursor"
        );
    }

    #[test]
    fn find_row_walks_both_ways_within_its_limit() {
        let mut rows: Vec<String> = (0..200).map(|_| "prose".into()).collect();
        rows[10] = "hit".into();
        rows[150] = "hit".into();
        let mut doc = StaticRowsDocument::from_text_rows(rows);
        let hit = |row: &DisplayRow| row.text == "hit";
        assert_eq!(find_row(&mut doc, 10, true, RowIndex::MAX, hit), Ok(10));
        assert_eq!(find_row(&mut doc, 11, true, RowIndex::MAX, hit), Ok(150));
        assert_eq!(find_row(&mut doc, 149, false, RowIndex::MAX, hit), Ok(10));
        assert_eq!(find_row(&mut doc, 151, true, RowIndex::MAX, hit), Err(199));
        assert_eq!(find_row(&mut doc, 9, false, RowIndex::MAX, hit), Err(0));
        assert_eq!(find_row(&mut doc, 11, true, 100, hit), Err(110));
        assert_eq!(find_row(&mut doc, 149, false, 100, hit), Err(50));
        assert_eq!(find_row(&mut doc, 200, true, RowIndex::MAX, hit), Err(200));
    }

    #[test]
    fn pair_object_prefers_the_enclosing_pair_beyond_the_loaded_rows() {
        let mut rows = vec!["fn f() {".to_string()];
        rows.extend((1..40).map(|_| "    x".to_string()));
        rows.push("    g { y }".into());
        rows.push("}".into());
        let total = rows.len() as RowIndex;
        let mut doc = StaticRowsDocument::from_text_rows(rows);
        let mut state = state_for_rows(total);
        state.cursor = DocPosition {
            row: 30,
            byte_col: 4,
        };
        let range = execute(
            &mut doc,
            &mut state,
            DocumentCommand::YankTextObject(DocumentTextObject::new(false, '{').unwrap()),
            10,
        )
        .expect("enclosing braces");
        assert_eq!(
            (range.start, range.end),
            (
                DocPosition {
                    row: 0,
                    byte_col: 7
                },
                DocPosition {
                    row: 41,
                    byte_col: 1
                }
            )
        );
    }

    #[test]
    fn document_executor_selects_paragraph_text_objects() {
        let mut doc = StaticRowsDocument::from_text_rows(vec![
            "before".into(),
            String::new(),
            "para a".into(),
            "para b".into(),
            String::new(),
        ]);
        let mut state = state_for_rows(5);
        state.cursor = DocPosition {
            row: 2,
            byte_col: 0,
        };
        let mut mode = VimMode::Visual;
        let mut scroll_top = 0;
        let mut scroll_left = 0;

        DocumentViewExecutor::execute(
            &mut state,
            &mut doc,
            DocumentCommand::TextObject(DocumentTextObject::new(true, 'p').unwrap()),
            &mut mode,
            &mut scroll_top,
            &mut scroll_left,
            5,
            80,
            ScrollPolicy::default(),
            Instant::now(),
        );

        assert_eq!(mode, VimMode::VisualLine);
        assert_eq!(
            state.selection_anchor,
            Some(DocPosition {
                row: 2,
                byte_col: 0
            })
        );
        assert_eq!(
            state.cursor,
            DocPosition {
                row: 3,
                byte_col: 0
            }
        );
    }

    #[test]
    fn static_document_actions_resolve_through_display_document() {
        let action = SpanAction::OpenUrl("https://example.test".into());
        let row = DisplayRow::new("open link".into(), std::iter::once(0..9).collect())
            .with_actions(vec![DisplayAction {
                cell_start: 5,
                cell_end: 9,
                action: action.clone(),
            }]);
        let mut doc = StaticRowsDocument::new(vec![row]);

        assert_eq!(
            doc.action_at(DocPosition {
                row: 0,
                byte_col: 6
            }),
            Some(action)
        );
    }
}
