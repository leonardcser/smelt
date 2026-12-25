//! Pointer gestures on row documents: a press, the drag after it, and the
//! selection they make.
//!
//! A press starts as a click and becomes a drag once the pointer leaves the
//! cells it clicked or the user scrolls the view. A click selects its word or
//! line, and copies it at once. The selection stays on that text while rows
//! change around it, as when a tool streams output, even though other text
//! then moves under the resting pointer.
//!
//! A drag selects up to the pointer. A [`PointerPress`] keeps where it
//! landed and where the pointer is, as a cell of the viewport. Where the
//! selection ends is never stored apart from that:
//! [`DocumentViewState::follow_pointer`] reads it off the document under the
//! pointer. So a drag event, a wheel scroll, an edge autoscroll and rows
//! measured above all move the selection end the same way, to the text under
//! the pointer.

use super::document_view::{
    atomic_object_bounds, document_byte_col_at_cell, document_position_cell, document_row_string,
};
use super::*;
use crate::row::{DisplayDocument, RowBreak};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::Instant;

/// A primary-button press on a row document and the drag after it, until
/// release. While it lasts it owns the selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PointerPress {
    /// Where the press landed. A character drag selects from here.
    pub(crate) position: DocPosition,
    /// The word or line a double or triple click selected. The drag grows
    /// the selection by that unit and never shrinks it.
    pub(crate) unit: Option<UnitSelection>,
    /// The pointer cell, from the first content cell of the viewport.
    pointer: PointerCell,
    gesture: Gesture,
}

/// What a press is so far.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Gesture {
    /// Holds the text it clicked.
    Click(ClickedCells),
    /// Selects up to the pointer.
    Drag,
}

/// The cells a click holds: from `start` up to `end`, in reading order, as
/// the viewport showed them at the press.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ClickedCells {
    pressed: PointerCell,
    start: PointerCell,
    end: PointerCell,
}

impl ClickedCells {
    fn contains(&self, cell: PointerCell) -> bool {
        cell == self.pressed || (self.start <= cell && cell < self.end)
    }
}

/// The unit a multi-click press selects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SelectionUnit {
    /// Double click: the word, see [`crate::text::pointer_word_range_at`], or
    /// the atomic object.
    Word,
    /// Triple click: the soft-wrapped line.
    Line,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct UnitSelection {
    unit: SelectionUnit,
    pub(crate) range: DocRange,
    /// Hash of the text of `range`.
    text: u64,
    /// Hash of the whole rows of `range`.
    rows_text: u64,
}

impl UnitSelection {
    fn new<D: DisplayDocument + ?Sized>(
        document: &mut D,
        unit: SelectionUnit,
        range: DocRange,
    ) -> Self {
        Self {
            unit,
            range,
            text: range_hash(document, range),
            rows_text: rows_hash(document, range),
        }
    }

    /// The unit where its text is now, at most `reach` rows away. `None` when
    /// it is on none of them.
    fn on_its_text<D: DisplayDocument + ?Sized>(
        self,
        document: &mut D,
        total_rows: RowIndex,
        reach: RowIndex,
    ) -> Option<Self> {
        if range_hash(document, self.range) == self.text {
            return Some(self);
        }
        let DocRange { start, end } = self.range;
        let moved_to = |row: RowIndex| DocRange {
            start: DocPosition { row, ..start },
            end: DocPosition {
                row: row + (end.row - start.row),
                ..end
            },
        };
        (1..=reach)
            .flat_map(|distance| {
                [
                    start.row.checked_sub(distance),
                    start.row.checked_add(distance),
                ]
            })
            .flatten()
            .map(moved_to)
            .filter(|range| range.end.row < total_rows)
            .find(|range| rows_hash(document, *range) == self.rows_text)
            .map(|range| Self { range, ..self })
    }
}

fn range_hash<D: DisplayDocument + ?Sized>(document: &mut D, range: DocRange) -> u64 {
    let mut hasher = DefaultHasher::new();
    for row in range.start.row..=range.end.row {
        let text = document_row_string(document, row).unwrap_or_default();
        let from = if row == range.start.row {
            range.start.byte_col
        } else {
            0
        };
        let to = if row == range.end.row {
            range.end.byte_col
        } else {
            text.len()
        };
        text::slice(&text, from..to).hash(&mut hasher);
    }
    hasher.finish()
}

fn rows_hash<D: DisplayDocument + ?Sized>(document: &mut D, range: DocRange) -> u64 {
    let whole_rows = DocRange {
        start: DocPosition {
            byte_col: 0,
            ..range.start
        },
        end: DocPosition {
            byte_col: usize::MAX,
            ..range.end
        },
    };
    range_hash(document, whole_rows)
}

impl SelectionUnit {
    fn for_click_count(click_count: u8) -> Option<Self> {
        match click_count {
            2 => Some(Self::Word),
            3 => Some(Self::Line),
            _ => None,
        }
    }
}

/// A terminal cell measured from the first content cell of a viewport.
/// Cells off the viewport keep their distance from it. They order as text
/// reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct PointerCell {
    row: i32,
    col: i32,
}

/// A viewport and how far it is scrolled: what turns a pointer cell into a
/// document position.
#[derive(Clone, Copy, Debug)]
pub struct PointerView {
    pub viewport: WindowViewport,
    pub gutter_pad_left: u16,
    pub scroll_top: RowIndex,
    pub scroll_left: u16,
}

/// What a pointer cell lands on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PointerHit {
    /// Above the first row of the document.
    BeforeStart,
    /// Cell `cell` of `row`.
    Cell { row: RowIndex, cell: usize },
    /// Below the last row of the document.
    PastEnd,
}

impl PointerView {
    fn cell(&self, event: MouseEvent) -> PointerCell {
        let rect = self.viewport.rect;
        let left = i32::from(rect.x)
            + i32::from(self.viewport.gutter_width)
            + i32::from(self.gutter_pad_left);
        PointerCell {
            row: i32::from(event.row) - i32::from(rect.y),
            col: i32::from(event.column) - left,
        }
    }

    /// The cell that shows `position`.
    fn cell_of<D: DisplayDocument + ?Sized>(
        &self,
        document: &mut D,
        position: DocPosition,
    ) -> PointerCell {
        let col = document_position_cell(document, position).unwrap_or(0);
        PointerCell {
            row: signed_cells(position.row) - signed_cells(self.scroll_top),
            col: signed_cells(col as u64) - i32::from(self.scroll_left),
        }
    }

    /// The document row and cell under `cell`. Off the viewport, the nearest
    /// row and cell on it, except past either end of the document.
    fn hit(&self, total_rows: RowIndex, cell: PointerCell) -> PointerHit {
        let height = i32::from(self.viewport.rect.height.max(1));
        if total_rows == 0 || (cell.row < 0 && self.scroll_top == 0) {
            return PointerHit::BeforeStart;
        }
        let row = self
            .scroll_top
            .saturating_add(cell.row.clamp(0, height - 1) as RowIndex);
        let last = total_rows - 1;
        if row > last || (cell.row >= height && row == last) {
            return PointerHit::PastEnd;
        }
        let width = i32::from(self.viewport.content_width.max(1));
        PointerHit::Cell {
            row,
            cell: cell.col.clamp(0, width - 1) as usize + usize::from(self.scroll_left),
        }
    }

    /// The document position under `event`.
    pub(crate) fn position_at<D: DisplayDocument + ?Sized>(
        &self,
        document: &mut D,
        total_rows: RowIndex,
        event: MouseEvent,
    ) -> DocPosition {
        self.hit(total_rows, self.cell(event))
            .position(document, total_rows)
    }
}

impl PointerHit {
    /// The position of the hit, before atomic objects snap it.
    fn position<D: DisplayDocument + ?Sized>(
        self,
        document: &mut D,
        total_rows: RowIndex,
    ) -> DocPosition {
        match self {
            Self::BeforeStart => DocPosition::default(),
            Self::Cell { row, cell } => DocPosition {
                row,
                byte_col: document_byte_col_at_cell(document, row, cell).unwrap_or(0),
            },
            Self::PastEnd => {
                let row = total_rows.saturating_sub(1);
                DocPosition {
                    row,
                    byte_col: document_row_string(document, row).map_or(0, |text| text.len()),
                }
            }
        }
    }
}

impl DocumentViewState {
    pub fn pointer_press_active(&self) -> bool {
        self.pointer_press.is_some()
    }

    /// Whether the press in progress has become a drag.
    pub(crate) fn pointer_dragging(&self) -> bool {
        self.pointer_press
            .is_some_and(|press| press.gesture == Gesture::Drag)
    }

    /// The user scrolls the view under the press in progress, which makes it
    /// a drag.
    pub(crate) fn scroll_under_pointer(&mut self) {
        if let Some(press) = self.pointer_press.as_mut() {
            press.gesture = Gesture::Drag;
        }
    }

    /// Ends the press in progress without copying, and drops the selection it
    /// made.
    pub fn cancel_pointer_press(&mut self) {
        if self.pointer_press.take().is_some() {
            self.selection_anchor = None;
            self.selection_includes_cursor_cell = false;
        }
    }

    /// Starts a press at `event`. A double or triple click selects the word
    /// or line there and returns its range, to copy it before its rows can
    /// change.
    pub(crate) fn press_pointer<D: DisplayDocument + ?Sized>(
        &mut self,
        document: &mut D,
        view: PointerView,
        event: MouseEvent,
        click_count: u8,
    ) -> Option<DocRange> {
        let total_rows = document.snapshot().total_rows;
        let pointer = view.cell(event);
        let hit = view.hit(total_rows, pointer);
        let raw = hit.position(document, total_rows);
        let press = snap_press_to_atomic(document, total_rows, raw);
        self.cursor = press;
        self.selection_anchor = None;
        self.selection_includes_cursor_cell = false;
        self.yank_flash = None;
        let unit = SelectionUnit::for_click_count(click_count)
            .filter(|_| matches!(hit, PointerHit::Cell { .. }))
            .and_then(|unit| {
                let range = unit_range_at(document, total_rows, unit, raw)?;
                self.selection_anchor = Some(range.start);
                self.cursor = range.end;
                Some(UnitSelection::new(document, unit, range))
            });
        let range = unit.map(|unit| unit.range);
        let (start, end) = range.map_or((pointer, pointer), |range| {
            (
                view.cell_of(document, range.start),
                view.cell_of(document, range.end),
            )
        });
        self.pointer_press = Some(PointerPress {
            position: press,
            unit,
            pointer,
            gesture: Gesture::Click(ClickedCells {
                pressed: pointer,
                start,
                end,
            }),
        });
        range
    }

    /// Moves the pointer to `event`, which makes the press a drag once it
    /// leaves the clicked cells.
    pub(crate) fn drag_pointer<D: DisplayDocument + ?Sized>(
        &mut self,
        document: &mut D,
        view: PointerView,
        event: MouseEvent,
    ) {
        let Some(press) = self.pointer_press.as_mut() else {
            return;
        };
        press.pointer = view.cell(event);
        if matches!(press.gesture, Gesture::Click(cells) if !cells.contains(press.pointer)) {
            press.gesture = Gesture::Drag;
        }
        self.follow_pointer(document, view);
    }

    /// Ends the press at `event` and flashes what it selected until
    /// `flash_until`. Returns the range a drag selected, to copy it: a click
    /// copied its own when it was pressed.
    pub(crate) fn release_pointer<D: DisplayDocument + ?Sized>(
        &mut self,
        document: &mut D,
        view: PointerView,
        event: MouseEvent,
        flash_until: Instant,
    ) -> Option<DocRange> {
        if self.selection_anchor.is_some() {
            self.drag_pointer(document, view, event);
        }
        let dragged = self.pointer_dragging();
        let range = self.selected_range(document, false).filter(|range| {
            (range.start.row, range.start.byte_col) < (range.end.row, range.end.byte_col)
        });
        self.pointer_press = None;
        self.selection_anchor = None;
        self.selection_includes_cursor_cell = false;
        self.yank_flash = range.map(|range| RowYankFlash {
            range,
            until: flash_until,
        });
        range.filter(|_| dragged)
    }

    /// Fits the selection of the press in progress to what the viewport shows
    /// now. Runs after every drag event and every change to the rows or the
    /// scroll.
    pub(crate) fn follow_pointer<D: DisplayDocument + ?Sized>(
        &mut self,
        document: &mut D,
        view: PointerView,
    ) {
        let Some(press) = self.pointer_press else {
            return;
        };
        let total_rows = document.snapshot().total_rows;
        if total_rows == 0 {
            return;
        }
        match press.gesture {
            Gesture::Click(_) => self.hold_click(document, total_rows, view, press),
            Gesture::Drag => self.extend_drag(document, total_rows, view, press),
        }
    }

    /// Keeps the unit a click selected on its text, and drops it once that
    /// text is gone. A click without one only places the cursor.
    fn hold_click<D: DisplayDocument + ?Sized>(
        &mut self,
        document: &mut D,
        total_rows: RowIndex,
        view: PointerView,
        press: PointerPress,
    ) {
        let reach = RowIndex::from(view.viewport.rect.height);
        let unit = press
            .unit
            .and_then(|unit| unit.on_its_text(document, total_rows, reach));
        self.pointer_press = Some(PointerPress { unit, ..press });
        self.selection_anchor = unit.map(|unit| unit.range.start);
        self.cursor = match unit {
            Some(unit) => unit.range.end,
            None => view
                .hit(total_rows, press.pointer)
                .position(document, total_rows),
        };
    }

    /// Moves the selection end of a drag to the text under the pointer.
    fn extend_drag<D: DisplayDocument + ?Sized>(
        &mut self,
        document: &mut D,
        total_rows: RowIndex,
        view: PointerView,
        press: PointerPress,
    ) {
        let raw = view
            .hit(total_rows, press.pointer)
            .position(document, total_rows);
        if let Some(unit) = press.unit {
            let (anchor, cursor) = extend_unit_selection(document, total_rows, unit, raw);
            self.selection_anchor = Some(anchor);
            self.cursor = cursor;
            self.selection_includes_cursor_cell = false;
        } else {
            let cursor = snap_drag_to_atomic(document, total_rows, raw, press.position);
            self.cursor = cursor;
            self.selection_anchor = (cursor != press.position).then_some(press.position);
            self.selection_includes_cursor_cell = true;
        }
        self.yank_flash = None;
    }
}

fn signed_cells(cells: u64) -> i32 {
    i32::try_from(cells).unwrap_or(i32::MAX)
}

/// Where a press on `raw` lands: on an atomic object, the edge nearer to it.
fn snap_press_to_atomic<D: DisplayDocument + ?Sized>(
    document: &mut D,
    total_rows: RowIndex,
    raw: DocPosition,
) -> DocPosition {
    let Some((start, end)) = atomic_object_bounds(document, total_rows, raw) else {
        return raw;
    };
    let cell = document_position_cell(document, raw).unwrap_or(0);
    let first = document_position_cell(document, start).unwrap_or(0);
    let last = document_position_cell(document, end).unwrap_or(0);
    if raw.row == start.row && cell <= first {
        start
    } else if raw.row == end.row && cell >= last {
        end
    } else if raw.row - start.row < end.row - raw.row
        || (raw.row - start.row == end.row - raw.row && cell < (first + last) / 2)
    {
        start
    } else {
        end
    }
}

/// Where a drag from `press` to `raw` ends: past an atomic object it reaches,
/// so the selection takes all of it.
fn snap_drag_to_atomic<D: DisplayDocument + ?Sized>(
    document: &mut D,
    total_rows: RowIndex,
    raw: DocPosition,
    press: DocPosition,
) -> DocPosition {
    let Some((start, end)) = atomic_object_bounds(document, total_rows, raw) else {
        return raw;
    };
    if (raw.row, raw.byte_col) >= (press.row, press.byte_col) {
        end
    } else {
        start
    }
}

/// The `unit` around `position`: the atomic object or word there, or its
/// soft-wrapped line. `None` on whitespace.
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
            let (start, end) = text::pointer_word_range_at(&row, col, &[])?;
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
            let (first, last) = soft_wrapped_line_rows(document, total_rows, position.row)?;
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

/// The anchor and cursor of `selection` dragged to `raw`: the clicked unit,
/// grown to the whole unit under the pointer once it leaves it.
fn extend_unit_selection<D: DisplayDocument + ?Sized>(
    document: &mut D,
    total_rows: RowIndex,
    selection: UnitSelection,
    raw: DocPosition,
) -> (DocPosition, DocPosition) {
    let DocRange { start, end } = selection.range;
    let at = |p: &DocPosition| (p.row, p.byte_col);
    if at(&raw) < at(&start) {
        let cursor = unit_range_at(document, total_rows, selection.unit, raw)
            .map_or(raw, |range| range.start);
        (end, std::cmp::min_by_key(cursor, start, at))
    } else if at(&raw) >= at(&end) {
        let cursor =
            unit_range_at(document, total_rows, selection.unit, raw).map_or(raw, |range| range.end);
        (start, std::cmp::max_by_key(cursor, end, at))
    } else {
        (start, end)
    }
}

/// The first and last row of the soft-wrapped line holding `row`.
fn soft_wrapped_line_rows<D: DisplayDocument + ?Sized>(
    document: &mut D,
    total_rows: RowIndex,
    row: RowIndex,
) -> Option<(RowIndex, RowIndex)> {
    if row >= total_rows {
        return None;
    }
    let mut first = row;
    while first > 0 && row_break_before(document, first) == Some(RowBreak::Soft) {
        first -= 1;
    }
    let mut last = row;
    while last + 1 < total_rows && row_break_before(document, last + 1) == Some(RowBreak::Soft) {
        last += 1;
    }
    Some((first, last))
}

fn row_break_before<D: DisplayDocument + ?Sized>(
    document: &mut D,
    row: RowIndex,
) -> Option<RowBreak> {
    if row == 0 {
        return None;
    }
    document
        .materialize(row - 1..row + 1)
        .rows
        .into_iter()
        .nth(1)
        .and_then(|row| row.break_before)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::row::StaticRowsDocument;
    use crossterm::event::{KeyModifiers, MouseButton, MouseEventKind};

    fn document(rows: &[&str]) -> StaticRowsDocument {
        StaticRowsDocument::from_text_rows(rows.iter().map(|row| (*row).to_string()).collect())
    }

    fn view(height: u16, scroll_top: RowIndex) -> PointerView {
        PointerView {
            viewport: WindowViewport::new(Rect::new(0, 0, 20, height), 20, 0, scroll_top, None),
            gutter_pad_left: 0,
            scroll_top,
            scroll_left: 0,
        }
    }

    fn event(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            row,
            column,
            modifiers: KeyModifiers::NONE,
        }
    }

    fn position(row: RowIndex, byte_col: usize) -> DocPosition {
        DocPosition { row, byte_col }
    }

    /// Presses at `from` with `clicks`, drags to `to` and releases there.
    fn select(
        document: &mut StaticRowsDocument,
        view: PointerView,
        clicks: u8,
        from: (u16, u16),
        to: (u16, u16),
    ) -> Option<DocRange> {
        let mut state = DocumentViewState::default();
        let down = event(MouseEventKind::Down(MouseButton::Left), from.0, from.1);
        state.press_pointer(document, view, down, clicks);
        let drag = event(MouseEventKind::Drag(MouseButton::Left), to.0, to.1);
        state.drag_pointer(document, view, drag);
        let up = event(MouseEventKind::Up(MouseButton::Left), to.0, to.1);
        state.release_pointer(document, view, up, Instant::now());
        state.yank_flash.map(|flash| flash.range)
    }

    #[test]
    fn drag_below_the_last_row_selects_all_of_it() {
        let mut doc = document(&["one two", "three", "four."]);
        let range = select(&mut doc, view(6, 0), 1, (0, 0), (2, 5));
        assert_eq!(
            range,
            Some(DocRange {
                start: position(0, 0),
                end: position(2, "four.".len()),
            })
        );
    }

    #[test]
    fn press_below_the_last_row_lands_after_it() {
        let mut doc = document(&["one two", "three", "four."]);
        let mut state = DocumentViewState::default();
        let down = event(MouseEventKind::Down(MouseButton::Left), 0, 5);
        state.press_pointer(&mut doc, view(6, 0), down, 1);
        assert_eq!(state.cursor, position(2, "four.".len()));
    }

    #[test]
    fn double_click_below_the_last_row_selects_nothing() {
        let mut doc = document(&["one two", "three", "four."]);
        assert_eq!(select(&mut doc, view(6, 0), 2, (1, 5), (1, 5)), None);
    }

    #[test]
    fn click_that_stays_in_its_cell_selects_nothing() {
        let mut doc = document(&["one two", "three", "four."]);
        assert_eq!(select(&mut doc, view(6, 0), 1, (1, 0), (1, 0)), None);
    }

    #[test]
    fn line_drag_keeps_whole_lines_as_the_view_scrolls() {
        let rows: Vec<String> = (0..10).map(|row| format!("row {row} alpha")).collect();
        let mut doc = StaticRowsDocument::from_text_rows(rows);
        let mut state = DocumentViewState::default();
        let down = event(MouseEventKind::Down(MouseButton::Left), 2, 0);
        state.press_pointer(&mut doc, view(3, 0), down, 3);
        let below = event(MouseEventKind::Drag(MouseButton::Left), 2, 3);
        state.drag_pointer(&mut doc, view(3, 0), below);

        state.follow_pointer(&mut doc, view(3, 2));

        assert_eq!(state.selection_anchor, Some(position(0, 0)));
        assert_eq!(state.cursor, position(4, "row 4 alpha".len()));
    }

    #[test]
    fn cancel_drops_the_selection_of_the_drag() {
        let mut doc = document(&["one two", "three", "four."]);
        let mut state = DocumentViewState::default();
        let down = event(MouseEventKind::Down(MouseButton::Left), 0, 0);
        state.press_pointer(&mut doc, view(6, 0), down, 1);
        let drag = event(MouseEventKind::Drag(MouseButton::Left), 3, 1);
        state.drag_pointer(&mut doc, view(6, 0), drag);
        assert!(state.selection_anchor.is_some());

        state.cancel_pointer_press();

        assert_eq!(state.selection_anchor, None);
        assert!(!state.pointer_press_active());
    }
}
