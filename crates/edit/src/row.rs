use std::ops::Range;

use crate::{text, BufId, Buffer, WinId, WindowColumns};
use smelt_buffer::buffer::{CopyOutput, SpanAction};
use smelt_buffer::copy::BlockMarkdown;
use smelt_buffer::text::slice;
use smelt_term::Rect;

pub type RowIndex = u64;

pub fn add_signed_row(row: RowIndex, delta: isize) -> RowIndex {
    let magnitude = RowIndex::try_from(delta.unsigned_abs()).unwrap_or(RowIndex::MAX);
    if delta >= 0 {
        row.saturating_add(magnitude)
    } else {
        row.saturating_sub(magnitude)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DocumentHandle(pub u64);

impl DocumentHandle {
    pub fn raw(self) -> u64 {
        self.0
    }
}

/// Ordered by row, then column, as positions read in the document.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct DocPosition {
    pub row: RowIndex,
    pub byte_col: usize,
}

/// The positions a view sets on content and a document keeps there while
/// rows move under it: the cursor, where a selection started, where a
/// pointer press landed, the word or line a multi-click selected, and the
/// row the viewport starts at.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DocMarks {
    pub cursor: DocPosition,
    pub selection_anchor: Option<DocPosition>,
    pub press: Option<DocPosition>,
    pub unit_range: Option<DocRange>,
    /// Anchor and cursor of the last visual selection, in selection order.
    pub last_visual: Option<(DocPosition, DocPosition)>,
    /// The first row on screen, while an input runs.
    pub view_top: Option<RowIndex>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DocRange {
    pub start: DocPosition,
    pub end: DocPosition,
}

impl DocRange {
    /// Last included row of a half-open selection, even at end of document.
    pub fn last_selected_row(self) -> RowIndex {
        if self.end.byte_col == 0 && self.end.row > self.start.row {
            self.end.row - 1
        } else {
            self.end.row
        }
    }

    /// Clamp the end to the last selected row: column zero on the next row
    /// becomes the end of the previous row.
    pub fn copy_end(self) -> DocPosition {
        let row = self.last_selected_row();
        if row == self.end.row {
            self.end
        } else {
            DocPosition {
                row,
                byte_col: usize::MAX,
            }
        }
    }
}

/// Rows a command copies, and when markdown blocks in them copy as markdown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RowsCopy {
    pub range: DocRange,
    pub markdown: BlockMarkdown,
}

impl RowsCopy {
    /// `range` copied as a selection is.
    pub fn selection(range: DocRange) -> Self {
        Self {
            range,
            markdown: BlockMarkdown::default(),
        }
    }
}

/// Rows an input copied, and their text. The text is `None` when the document
/// could not read all of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopiedRows {
    pub rows: RowsCopy,
    pub text: Option<CopyOutput>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowBreak {
    Soft,
    Hard,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplayAction {
    pub cell_start: usize,
    pub cell_end: usize,
    pub action: SpanAction,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplayAtomicRange {
    pub bytes: Range<usize>,
    pub span: smelt_buffer::buffer::AtomicSpan,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DisplayRow {
    pub text: String,
    /// Separator between the previous row and this row in joined display text.
    /// `None` means this is the first row in the returned slice.
    pub break_before: Option<RowBreak>,
    /// Byte ranges in `text` that are selectable/searchable display text.
    pub selectable_ranges: Vec<Range<usize>>,
    /// Cell ranges in `text` that trigger actions such as opening links/files.
    pub actions: Vec<DisplayAction>,
    pub atomic_ranges: Vec<DisplayAtomicRange>,
    /// The row belongs to a fenced code block.
    pub code_block: bool,
    /// The row is the first of a document block, such as a transcript
    /// message. Text objects and `%` stay inside one block.
    pub block_start: bool,
}

impl DisplayRow {
    pub fn new(text: String, selectable_ranges: Vec<Range<usize>>) -> Self {
        Self {
            text,
            break_before: None,
            selectable_ranges,
            actions: Vec::new(),
            atomic_ranges: Vec::new(),
            code_block: false,
            block_start: false,
        }
    }

    pub fn with_code_block(mut self, code_block: bool) -> Self {
        self.code_block = code_block;
        self
    }

    pub fn with_block_start(mut self, block_start: bool) -> Self {
        self.block_start = block_start;
        self
    }

    pub fn with_atomic_spans(mut self, spans: &[smelt_buffer::buffer::Span]) -> Self {
        self.atomic_ranges = spans
            .iter()
            .filter_map(|span| {
                let atomic = span.meta.atomic.as_ref()?;
                let start = text::cell_to_byte(&self.text, usize::from(span.col_start));
                let end = text::cell_to_byte(&self.text, usize::from(span.col_end));
                (start < end).then(|| DisplayAtomicRange {
                    bytes: start..end,
                    span: atomic.clone(),
                })
            })
            .collect();
        self
    }

    pub fn with_actions(mut self, actions: Vec<DisplayAction>) -> Self {
        self.actions = actions;
        self
    }

    pub fn with_break_before(mut self, break_before: RowBreak) -> Self {
        self.break_before = Some(break_before);
        self
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DisplaySnapshot {
    pub generation: u64,
    pub total_rows: RowIndex,
}

pub trait DisplayDocument {
    fn snapshot(&mut self) -> DisplaySnapshot;
    fn materialize(&mut self, range: Range<RowIndex>) -> DisplayRows;
    fn copy_range(&mut self, range: DocRange, markdown: BlockMarkdown) -> Option<CopyOutput>;

    /// Where `marks` are now. A document that measures rows as it loads
    /// them moves its content to other rows; it keeps each mark on the
    /// content it was set on. A mark the view changed since the document
    /// last returned it is set anew where it is.
    fn keep_marks(&mut self, marks: DocMarks) -> DocMarks {
        marks
    }

    /// The next match from where `search` is, around the ends of the document.
    fn search_next_match(
        &mut self,
        query: &str,
        search: DocumentSearch,
        chunk_rows: RowIndex,
    ) -> SearchStep {
        search_document_next(self, query, search, chunk_rows)
    }

    /// The first of `rows`, or the last unless `forward`, whose text comes
    /// later. It reads as blank until then.
    fn unread_row(&mut self, _rows: Range<RowIndex>, _forward: bool) -> Option<RowIndex> {
        None
    }

    /// Visits each row of `rows` with text that contains every match of its
    /// rendered row, or `None` when only rendering tells, so search can skip
    /// rows that cannot match. Returns `false` when the document has no
    /// cheaper text than `materialize`.
    fn search_text(
        &mut self,
        _rows: Range<RowIndex>,
        _visit: &mut dyn FnMut(RowIndex, Option<&str>),
    ) -> bool {
        false
    }

    /// Where the text of the block `count` blocks of `kind` before or after
    /// `from` starts, counting the block text starts strictly past `from` in
    /// that direction. `None` when no such block lies that way. `kind` is the
    /// key the document binds to a kind of block, such as `u`.
    fn block_landing(
        &mut self,
        _from: DocPosition,
        _kind: char,
        _forward: bool,
        _count: usize,
    ) -> Option<DocPosition> {
        None
    }

    fn action_at(&mut self, pos: DocPosition) -> Option<SpanAction> {
        let row = self
            .materialize(pos.row..pos.row.saturating_add(1))
            .rows
            .into_iter()
            .next()?;
        let byte_col = text::snap_grapheme(&row.text, pos.byte_col.min(row.text.len()));
        let cell = text::byte_to_cell(&row.text, byte_col);
        row.actions
            .into_iter()
            .rev()
            .find(|action| cell >= action.cell_start && cell < action.cell_end)
            .map(|action| action.action)
    }

    /// The selectable text under `pos` that a link or path can span: cut at
    /// whitespace, quotes and chrome, and followed across soft wraps. `None`
    /// when `pos` is on one of those.
    fn link_text_at(&mut self, pos: DocPosition) -> Option<String> {
        let row = row_with_break(self, pos.row)?;
        let byte_col = text::snap(&row.text, pos.byte_col.min(row.text.len()));
        let ranges = &row.selectable_ranges;
        let index = ranges
            .iter()
            .position(|range| range.start <= byte_col && byte_col < range.end)?;
        let selectable = slice(&row.text, ranges[index].clone());
        let at = text::snap(selectable, byte_col - ranges[index].start);
        if selectable[at..].starts_with(ends_link_text) {
            return None;
        }
        let start = link_text_start(&selectable[..at]);
        let end = at + link_text_end(&selectable[at..]);
        let mut link = selectable[start..end].to_owned();
        let open_start = start == 0 && index == 0;
        let open_end = end == selectable.len() && index + 1 == ranges.len();

        let mut open = open_start;
        let (mut current, mut row_index) = (row, pos.row);
        for _ in 0..MAX_LINK_TEXT_ROWS {
            if !open || current.break_before != Some(RowBreak::Soft) {
                break;
            }
            row_index -= 1;
            let Some(previous) = row_with_break(self, row_index) else {
                break;
            };
            current = previous;
            let Some((piece, whole)) = link_text_edge(&current, RowEdge::End) else {
                break;
            };
            link.insert_str(0, piece);
            open = whole;
        }

        let mut open = open_end;
        let mut row_index = pos.row;
        for _ in 0..MAX_LINK_TEXT_ROWS {
            if !open {
                break;
            }
            row_index += 1;
            let Some(next) = row_with_break(self, row_index) else {
                break;
            };
            if next.break_before != Some(RowBreak::Soft) {
                break;
            }
            let Some((piece, whole)) = link_text_edge(&next, RowEdge::Start) else {
                break;
            };
            link.push_str(piece);
            open = whole;
        }
        Some(link)
    }
}

/// How many wrapped rows link text follows on each side of its row.
const MAX_LINK_TEXT_ROWS: usize = 64;

/// Row `index` with its `break_before`, which a slice gives only to the rows
/// after its first.
fn row_with_break<D: DisplayDocument + ?Sized>(
    document: &mut D,
    index: RowIndex,
) -> Option<DisplayRow> {
    let start = index.saturating_sub(1);
    let mut rows = document.materialize(start..index.saturating_add(1)).rows;
    (rows.len() as RowIndex == index + 1 - start)
        .then(|| rows.pop())
        .flatten()
}

fn ends_link_text(c: char) -> bool {
    c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '<' | '>' | '|')
}

fn link_text_start(text: &str) -> usize {
    text.char_indices()
        .rev()
        .find(|(_, c)| ends_link_text(*c))
        .map_or(0, |(i, c)| i + c.len_utf8())
}

fn link_text_end(text: &str) -> usize {
    text.find(ends_link_text).unwrap_or(text.len())
}

#[derive(Clone, Copy)]
enum RowEdge {
    Start,
    End,
}

/// The link text that touches `edge` of `row`, and whether it fills the row,
/// so that the text may go on past the row's other edge.
fn link_text_edge(row: &DisplayRow, edge: RowEdge) -> Option<(&str, bool)> {
    let ranges = &row.selectable_ranges;
    let range = match edge {
        RowEdge::Start => ranges.first(),
        RowEdge::End => ranges.last(),
    }?;
    let selectable = slice(&row.text, range.clone());
    let piece = match edge {
        RowEdge::Start => &selectable[..link_text_end(selectable)],
        RowEdge::End => &selectable[link_text_start(selectable)..],
    };
    Some((piece, ranges.len() == 1 && piece.len() == selectable.len()))
}

/// Runs of rows in `range` that may hold a match of `query`: all of `range`
/// unless the document can rule rows out without rendering them.
fn candidate_runs<D: DisplayDocument + ?Sized>(
    document: &mut D,
    query: &str,
    range: Range<RowIndex>,
) -> Vec<Range<RowIndex>> {
    let pattern = SearchPattern::parse(query);
    let mut runs: Vec<Range<RowIndex>> = Vec::new();
    let filtered = document.search_text(range.clone(), &mut |row, text| {
        if text.is_none_or(|text| {
            if pattern.word_start || pattern.word_end {
                pattern.find_in(text).next().is_some()
            } else {
                text.contains(pattern.needle)
            }
        }) {
            match runs.last_mut() {
                Some(last) if last.end == row => last.end = row.saturating_add(1),
                _ => runs.push(row..row.saturating_add(1)),
            }
        }
    });
    if filtered {
        runs
    } else {
        vec![range]
    }
}

/// How far a search in a document got.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DocumentSearch {
    origin: DocPosition,
    forward: bool,
    /// It went on at the other end of the document.
    wrapped: bool,
    /// The row to go on with.
    next: Option<RowIndex>,
}

impl DocumentSearch {
    /// For a match that starts at `origin` or after it, or before it when not
    /// `forward`.
    pub fn new(origin: DocPosition, forward: bool) -> Self {
        Self {
            origin,
            forward,
            wrapped: false,
            next: None,
        }
    }

    /// The rows left before it wraps, or before it ends once it did.
    fn rows_left(self, total_rows: RowIndex) -> Range<RowIndex> {
        let origin = self.origin.row.min(total_rows.saturating_sub(1));
        let rows = if self.forward == self.wrapped {
            0..origin + 1
        } else {
            origin..total_rows
        };
        match self.next {
            Some(next) if self.forward => next.max(rows.start)..rows.end,
            Some(next) => rows.start..rows.end.min(next + 1),
            None => rows,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SearchStep {
    Found(DocRange),
    Missing,
    /// The search goes on once the text of `rows` is here.
    Unread {
        rows: Range<RowIndex>,
        search: DocumentSearch,
    },
}

/// The most rows a search asks the text of at once.
const SEARCH_AHEAD_ROWS: RowIndex = 4096;

fn search_document_next<D: DisplayDocument + ?Sized>(
    document: &mut D,
    query: &str,
    mut search: DocumentSearch,
    chunk_rows: RowIndex,
) -> SearchStep {
    let total_rows = document.snapshot().total_rows;
    if query.is_empty() || total_rows == 0 {
        return SearchStep::Missing;
    }
    loop {
        let rows = search.rows_left(total_rows);
        let limit = (!search.wrapped).then_some(search.origin);
        let found = if search.forward {
            search_forward_range(document, query, rows.clone(), limit, chunk_rows)
        } else {
            search_backward_range(document, query, rows.clone(), limit, chunk_rows)
        };
        match found {
            Ok(Some(found)) => return SearchStep::Found(found),
            Ok(None) if search.wrapped => return SearchStep::Missing,
            Ok(None) => {
                search.wrapped = true;
                search.next = None;
            }
            Err(unread) => {
                search.next = Some(unread);
                let rows = if search.forward {
                    unread..rows.end.min(unread.saturating_add(SEARCH_AHEAD_ROWS))
                } else {
                    let end = unread + 1;
                    rows.start.max(end.saturating_sub(SEARCH_AHEAD_ROWS))..end
                };
                return SearchStep::Unread { rows, search };
            }
        }
    }
}

/// The first match in `range`, or `Err` with a row before it whose text comes
/// later.
fn search_forward_range<D: DisplayDocument + ?Sized>(
    document: &mut D,
    query: &str,
    range: std::ops::Range<RowIndex>,
    min_pos: Option<DocPosition>,
    chunk_rows: RowIndex,
) -> Result<Option<DocRange>, RowIndex> {
    let chunk_rows = chunk_rows.max(1);
    let mut row = range.start;
    while row < range.end {
        let end = row.saturating_add(chunk_rows).min(range.end);
        let unread = document.unread_row(row..end, true);
        for run in candidate_runs(document, query, row..unread.unwrap_or(end)) {
            let display = document.materialize(run.clone());
            if let Some(found) = first_forward_match(&display.rows, run.start, query, min_pos) {
                return Ok(Some(found));
            }
        }
        if let Some(unread) = unread {
            return Err(unread);
        }
        row = end;
    }
    Ok(None)
}

/// The last match in `range`, or `Err` with a row after it whose text comes
/// later.
fn search_backward_range<D: DisplayDocument + ?Sized>(
    document: &mut D,
    query: &str,
    range: std::ops::Range<RowIndex>,
    max_pos: Option<DocPosition>,
    chunk_rows: RowIndex,
) -> Result<Option<DocRange>, RowIndex> {
    let chunk_rows = chunk_rows.max(1);
    let mut end = range.end;
    while end > range.start {
        let start = end.saturating_sub(chunk_rows).max(range.start);
        let unread = document.unread_row(start..end, false);
        let read = unread.map_or(start, |row| row + 1);
        for run in candidate_runs(document, query, read..end).into_iter().rev() {
            let display = document.materialize(run.clone());
            if let Some(found) = first_backward_match(&display.rows, run.start, query, max_pos) {
                return Ok(Some(found));
            }
        }
        if let Some(unread) = unread {
            return Err(unread);
        }
        end = start;
    }
    Ok(None)
}

/// A search query. Vim's `\<word\>` form, which `*` and `#` search for, only
/// matches `word` when no word character touches the marked end; either marker
/// may be used alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SearchPattern<'a> {
    pub needle: &'a str,
    word_start: bool,
    word_end: bool,
}

impl<'a> SearchPattern<'a> {
    pub fn parse(query: &'a str) -> Self {
        let (query, word_start) = match query.strip_prefix("\\<") {
            Some(rest) => (rest, true),
            None => (query, false),
        };
        let (needle, word_end) = match query.strip_suffix("\\>") {
            Some(rest) => (rest, true),
            None => (query, false),
        };
        Self {
            needle,
            word_start,
            word_end,
        }
    }

    /// The query that finds `word` as a whole word.
    pub fn whole_word(word: &str) -> String {
        format!("\\<{word}\\>")
    }

    /// Byte offsets in `text` where the pattern matches. An empty needle never matches.
    pub fn find_in(self, text: &'a str) -> impl Iterator<Item = usize> + 'a {
        let needle = self.needle;
        text.match_indices(needle)
            .map(|(start, _)| start)
            .filter(move |&start| {
                !needle.is_empty()
                    && (!self.word_start || !is_word_char(text[..start].chars().next_back()))
                    && (!self.word_end
                        || !is_word_char(text[start + needle.len()..].chars().next()))
            })
    }
}

fn is_word_char(c: Option<char>) -> bool {
    c.is_some_and(|c| c.is_alphanumeric() || c == '_')
}

fn first_forward_match(
    rows: &[DisplayRow],
    start: RowIndex,
    query: &str,
    min_pos: Option<DocPosition>,
) -> Option<DocRange> {
    let pattern = SearchPattern::parse(query);
    for (offset, row) in rows.iter().enumerate() {
        let row_index = start.saturating_add(offset as RowIndex);
        for byte_col in pattern.find_in(&row.text) {
            let Some(range) =
                complete_row_match(row, row_index, byte_col, byte_col + pattern.needle.len())
            else {
                continue;
            };
            if min_pos.is_some_and(|pos| {
                range.start.row < pos.row
                    || (range.start.row == pos.row && range.start.byte_col < pos.byte_col)
            }) {
                continue;
            }
            return Some(range);
        }
    }
    None
}

fn first_backward_match(
    rows: &[DisplayRow],
    start: RowIndex,
    query: &str,
    max_pos: Option<DocPosition>,
) -> Option<DocRange> {
    let pattern = SearchPattern::parse(query);
    for (offset, row) in rows.iter().enumerate().rev() {
        let row_index = start.saturating_add(offset as RowIndex);
        let matches = pattern.find_in(&row.text).collect::<Vec<_>>();
        for byte_col in matches.into_iter().rev() {
            let Some(range) =
                complete_row_match(row, row_index, byte_col, byte_col + pattern.needle.len())
            else {
                continue;
            };
            if max_pos.is_some_and(|pos| {
                range.start.row > pos.row
                    || (range.start.row == pos.row && range.start.byte_col >= pos.byte_col)
            }) {
                continue;
            }
            return Some(range);
        }
    }
    None
}

pub fn row_match_is_selectable(row: &DisplayRow, byte_col: usize, end_col: usize) -> bool {
    row.selectable_ranges
        .iter()
        .any(|range| range.start <= byte_col && end_col <= range.end)
}

fn complete_row_match(
    row: &DisplayRow,
    row_index: RowIndex,
    byte_col: usize,
    end_col: usize,
) -> Option<DocRange> {
    let range = text::covering_grapheme_range(&row.text, byte_col..end_col);
    row_match_is_selectable(row, range.start, range.end)
        .then(|| doc_range_for_match(row_index, range.start, range.end))
}

pub fn display_row_matches<'a>(
    row: &'a DisplayRow,
    row_index: RowIndex,
    query: &'a str,
) -> impl Iterator<Item = DocRange> + 'a {
    let mut previous = None;
    let pattern = SearchPattern::parse(query);
    pattern.find_in(&row.text).filter_map(move |byte_col| {
        let range = complete_row_match(row, row_index, byte_col, byte_col + pattern.needle.len())?;
        if previous == Some(range) {
            return None;
        }
        previous = Some(range);
        Some(range)
    })
}

pub fn doc_range_for_match(row: RowIndex, byte_col: usize, end_col: usize) -> DocRange {
    DocRange {
        start: DocPosition { row, byte_col },
        end: DocPosition {
            row,
            byte_col: end_col,
        },
    }
}

pub struct RowSourceDocument<'a> {
    pub source: &'a dyn smelt_buffer::document::RowSource,
    pub width: u16,
    pub theme: &'a smelt_buffer::theme::Theme,
}

impl DisplayDocument for RowSourceDocument<'_> {
    fn snapshot(&mut self) -> DisplaySnapshot {
        let snapshot = self.source.snapshot();
        DisplaySnapshot {
            generation: snapshot.generation,
            total_rows: snapshot.total_rows,
        }
    }

    fn materialize(&mut self, range: Range<RowIndex>) -> DisplayRows {
        let rows = self
            .source
            .viewport_rows(
                &smelt_buffer::document::DocumentViewport {
                    rows: range,
                    width: self.width,
                    cursor: None,
                },
                self.theme,
            )
            .into_iter()
            .map(|row| {
                let selectable = crate::selectable_byte_ranges_for_line(&row.text, &row.spans);
                DisplayRow::new(row.text, selectable)
                    .with_atomic_spans(&row.spans)
                    .with_break_before(RowBreak::Hard)
            })
            .collect();
        DisplayRows { rows }
    }

    fn search_text(
        &mut self,
        rows: Range<RowIndex>,
        visit: &mut dyn FnMut(RowIndex, Option<&str>),
    ) -> bool {
        self.source.search_text(rows, visit)
    }

    fn unread_row(&mut self, rows: Range<RowIndex>, forward: bool) -> Option<RowIndex> {
        self.source.unread_row(rows, forward)
    }

    fn copy_range(&mut self, range: DocRange, _markdown: BlockMarkdown) -> Option<CopyOutput> {
        const CHUNK_ROWS: RowIndex = 256;
        let total_rows = self.source.snapshot().total_rows;
        let end = DocPosition {
            row: total_rows,
            byte_col: 0,
        };
        let range = DocRange {
            end: range.end.min(end),
            ..range
        };
        let mut chunk = Vec::new().into_iter();
        copy_doc_range(range, |out, row, bytes| {
            if chunk.len() == 0 {
                let end = row.saturating_add(CHUNK_ROWS).min(total_rows);
                chunk = self.materialize(row..end).rows.into_iter();
            }
            let row = chunk.next()?;
            for selectable in row.selectable_ranges {
                out.push_str(slice(
                    &row.text,
                    bytes.start.max(selectable.start)..bytes.end.min(selectable.end),
                ));
            }
            Some(())
        })
    }
}

/// A document read only where its text is here. Once a read reaches other rows,
/// none gives any, and what was read tells nothing until those rows came.
pub struct ReadDocument<'a> {
    document: &'a mut dyn DisplayDocument,
    unread: Option<Range<RowIndex>>,
}

impl<'a> ReadDocument<'a> {
    pub fn new(document: &'a mut dyn DisplayDocument) -> Self {
        Self {
            document,
            unread: None,
        }
    }

    /// The rows that a read needs the text of.
    pub fn unread(self) -> Option<Range<RowIndex>> {
        self.unread
    }

    fn reads(&mut self, rows: Range<RowIndex>) -> bool {
        if self.unread.is_none() && self.document.unread_row(rows.clone(), true).is_some() {
            self.unread = Some(rows);
        }
        self.unread.is_none()
    }
}

impl DisplayDocument for ReadDocument<'_> {
    fn snapshot(&mut self) -> DisplaySnapshot {
        self.document.snapshot()
    }

    fn materialize(&mut self, range: Range<RowIndex>) -> DisplayRows {
        if self.reads(range.clone()) {
            self.document.materialize(range)
        } else {
            DisplayRows::empty()
        }
    }

    fn copy_range(&mut self, range: DocRange, markdown: BlockMarkdown) -> Option<CopyOutput> {
        self.reads(range.start.row..range.last_selected_row().saturating_add(1))
            .then(|| self.document.copy_range(range, markdown))?
    }
}

/// The rows of a document a buffer holds: every line of the buffer, or, with
/// `rows`, a slice of a longer document.
pub(crate) struct BufferDocument<'a> {
    buf: &'a Buffer,
    rows: MaterializedRows,
}

impl<'a> BufferDocument<'a> {
    pub fn new(buf: &'a Buffer, rows: Option<MaterializedRows>) -> Self {
        Self {
            buf,
            rows: rows.unwrap_or_else(|| MaterializedRows::whole(buf.line_count() as RowIndex)),
        }
    }

    /// The buffer line behind document row `row`, and its index.
    fn line(&self, row: RowIndex) -> Option<(usize, &'a str)> {
        if !self.rows.contains_abs_row(row) {
            return None;
        }
        let local = row_to_usize(self.rows.local_row(row));
        Some((local, self.buf.get_line(local)?))
    }

    /// Row `row`; one outside the loaded slice reads as an empty one.
    fn display_row(&self, row: RowIndex) -> DisplayRow {
        let Some((local, line)) = self.line(row) else {
            return DisplayRow::new(String::new(), Vec::new()).with_break_before(RowBreak::Hard);
        };
        let spans = self.buf.highlights_at(local);
        let break_before = if self.buf.decoration_at(local).soft_wrapped {
            RowBreak::Soft
        } else {
            RowBreak::Hard
        };
        DisplayRow::new(
            line.to_string(),
            crate::selectable_byte_ranges_for_line(line, &spans),
        )
        .with_atomic_spans(&spans)
        .with_actions(crate::display_actions_for_spans(&spans))
        .with_break_before(break_before)
    }
}

impl DisplayDocument for BufferDocument<'_> {
    fn snapshot(&mut self) -> DisplaySnapshot {
        DisplaySnapshot {
            generation: self.buf.changedtick(),
            total_rows: self.rows.total_rows,
        }
    }

    fn materialize(&mut self, range: Range<RowIndex>) -> DisplayRows {
        let mut rows: Vec<_> = (range.start..range.end.min(self.rows.total_rows))
            .map(|row| self.display_row(row))
            .collect();
        if let Some(first) = rows.first_mut() {
            first.break_before = None;
        }
        DisplayRows { rows }
    }

    fn copy_range(&mut self, range: DocRange, _markdown: BlockMarkdown) -> Option<CopyOutput> {
        copy_doc_range(range, |out, row, bytes| {
            let (_, line) = self.line(row)?;
            out.push_str(text::slice_snapped_graphemes(line, bytes));
            Some(())
        })
    }

    fn search_text(
        &mut self,
        rows: Range<RowIndex>,
        visit: &mut dyn FnMut(RowIndex, Option<&str>),
    ) -> bool {
        // A buffer row renders as its line, so the line holds every match.
        for row in rows {
            if let Some((_, line)) = self.line(row) {
                visit(row, Some(line));
            }
        }
        true
    }
}

/// A document while a buffer shows some of its rows: those read as shown, so
/// input lands on what is on screen, and the others from the document.
pub(crate) struct ShownDocument<'a> {
    shown: BufferDocument<'a>,
    document: &'a mut dyn DisplayDocument,
}

impl<'a> ShownDocument<'a> {
    pub fn new(shown: BufferDocument<'a>, document: &'a mut dyn DisplayDocument) -> Self {
        Self { shown, document }
    }
}

impl DisplayDocument for ShownDocument<'_> {
    fn snapshot(&mut self) -> DisplaySnapshot {
        self.shown.snapshot()
    }

    fn materialize(&mut self, range: Range<RowIndex>) -> DisplayRows {
        if range.clone().all(|row| self.shown.line(row).is_some()) {
            self.shown.materialize(range)
        } else {
            self.document.materialize(range)
        }
    }

    fn copy_range(&mut self, range: DocRange, markdown: BlockMarkdown) -> Option<CopyOutput> {
        self.document.copy_range(range, markdown)
    }

    fn keep_marks(&mut self, marks: DocMarks) -> DocMarks {
        let kept = self.document.keep_marks(marks);
        if let (Some(from), Some(to)) = (marks.view_top, kept.view_top) {
            self.shown.rows.shift(from, to);
        }
        let total_rows = self.document.snapshot().total_rows;
        self.shown.rows.adopt_document_total(total_rows);
        kept
    }
}

/// The text of the rows of `range`, a line each. `push` appends the bytes of a
/// row that `range` covers, which may end past the row's text; `None` when it
/// cannot read the row.
fn copy_doc_range(
    range: DocRange,
    mut push: impl FnMut(&mut String, RowIndex, Range<usize>) -> Option<()>,
) -> Option<CopyOutput> {
    if range.start >= range.end {
        return None;
    }
    let mut out = String::new();
    for row in range.start.row..=range.last_selected_row() {
        let mut bytes = 0..usize::MAX;
        if row == range.start.row {
            bytes.start = range.start.byte_col;
        } else {
            out.push('\n');
        }
        if row == range.end.row {
            bytes.end = range.end.byte_col;
        }
        push(&mut out, row, bytes)?;
    }
    Some(CopyOutput::same(out))
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DisplayRows {
    pub rows: Vec<DisplayRow>,
}

impl DisplayRows {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn into_text_rows(self) -> Vec<String> {
        self.rows.into_iter().map(|row| row.text).collect()
    }

    pub fn text_rows(&self) -> Vec<String> {
        self.rows.iter().map(|row| row.text.clone()).collect()
    }

    pub fn selectable_text(&self) -> String {
        self.rows
            .iter()
            .flat_map(|row| {
                row.selectable_ranges.iter().filter_map(|range| {
                    let text =
                        smelt_buffer::text::slice_snapped_graphemes(&row.text, range.clone());
                    (!text.is_empty()).then(|| text.to_string())
                })
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn soft_breaks(&self) -> Vec<usize> {
        self.breaks(RowBreak::Soft)
    }

    pub fn hard_breaks(&self) -> Vec<usize> {
        self.breaks(RowBreak::Hard)
    }

    fn breaks(&self, kind: RowBreak) -> Vec<usize> {
        let mut breaks = Vec::new();
        let mut pos = 0usize;
        for (i, row) in self.rows.iter().enumerate() {
            if i > 0 {
                if row.break_before == Some(kind) {
                    breaks.push(pos);
                }
                pos = pos.saturating_add(1);
            }
            pos = pos.saturating_add(row.text.len());
        }
        breaks
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MaterializedRows {
    pub clamped_scroll: RowIndex,
    pub row_base: RowIndex,
    pub total_rows: RowIndex,
    pub materialized_rows: RowIndex,
}

impl MaterializedRows {
    /// Every row of a document of `total_rows` rows.
    pub fn whole(total_rows: RowIndex) -> Self {
        Self {
            total_rows,
            materialized_rows: total_rows,
            ..Self::default()
        }
    }

    pub fn materialized_range(self) -> Range<RowIndex> {
        self.row_base
            ..self
                .row_base
                .saturating_add(self.materialized_rows)
                .min(self.total_rows)
    }

    /// Moves the slice along with a row of it that moved.
    pub fn shift(&mut self, from: RowIndex, to: RowIndex) {
        let shift = |row: RowIndex| row.saturating_add(to).saturating_sub(from);
        self.clamped_scroll = shift(self.clamped_scroll);
        self.row_base = shift(self.row_base);
        self.total_rows = shift(self.total_rows);
    }

    /// Adopts a document's current row count without shrinking below the rows
    /// the window already backs; a re-measured document can report fewer rows
    /// than an earlier projection materialized.
    pub fn adopt_document_total(&mut self, total_rows: RowIndex) {
        self.total_rows = total_rows.max(self.row_base.saturating_add(self.materialized_rows));
    }

    pub fn contains_abs_row(self, row: RowIndex) -> bool {
        self.materialized_range().contains(&row)
    }

    pub fn viewport_range(self, scroll_top: RowIndex, viewport_rows: u16) -> Range<RowIndex> {
        scroll_top
            ..scroll_top
                .saturating_add(RowIndex::from(viewport_rows))
                .min(self.total_rows)
    }

    pub fn covers_viewport(self, scroll_top: RowIndex, viewport_rows: u16) -> bool {
        if scroll_top > self.total_rows {
            return false;
        }
        let viewport = self.viewport_range(scroll_top, viewport_rows);
        let materialized = self.materialized_range();
        materialized.start <= viewport.start && viewport.end <= materialized.end
    }

    pub fn nearest_backed_scroll_top(
        self,
        scroll_top: RowIndex,
        viewport_rows: u16,
    ) -> Option<RowIndex> {
        let viewport_rows = RowIndex::from(viewport_rows);
        let materialized = self.materialized_range();
        let min_backed_scroll = materialized.start;
        let max_backed_scroll = if materialized.end >= self.total_rows {
            self.total_rows
        } else {
            materialized.end.checked_sub(viewport_rows)?
        };
        if min_backed_scroll > max_backed_scroll {
            return None;
        }
        Some(scroll_top.clamp(min_backed_scroll, max_backed_scroll))
    }

    pub fn local_row(self, abs: RowIndex) -> RowIndex {
        abs.saturating_sub(self.row_base)
    }

    pub fn absolute_row(self, local: RowIndex) -> RowIndex {
        self.row_base.saturating_add(local)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MaterializeRequest {
    pub win: WinId,
    pub buf: BufId,
    pub document_handle: Option<DocumentHandle>,
    pub rect: Rect,
    pub columns: WindowColumns,
    pub scroll_top: RowIndex,
    pub follow_tail: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreparedWindowRequest {
    pub win: WinId,
    pub buf: BufId,
    pub document_handle: Option<DocumentHandle>,
    /// Resolved layout area used to validate reuse against the current split.
    pub rect: Rect,
    /// Committed interactive viewport, which may retain a smaller exact row window.
    pub viewport_rect: Rect,
    pub columns: WindowColumns,
}

pub fn row_to_usize(row: RowIndex) -> usize {
    row.min(usize::MAX as RowIndex) as usize
}

/// Fixed rows, for tests.
#[cfg(test)]
pub(crate) struct StaticRowsDocument {
    rows: Vec<DisplayRow>,
}

#[cfg(test)]
impl StaticRowsDocument {
    pub fn new(rows: Vec<DisplayRow>) -> Self {
        Self { rows }
    }

    pub fn from_text_rows(rows: Vec<String>) -> Self {
        Self::new(
            rows.into_iter()
                .map(|text| {
                    let range = 0..text.len();
                    DisplayRow::new(text, vec![range])
                })
                .collect(),
        )
    }
}

#[cfg(test)]
impl DisplayDocument for StaticRowsDocument {
    fn snapshot(&mut self) -> DisplaySnapshot {
        DisplaySnapshot {
            generation: 0,
            total_rows: self.rows.len() as RowIndex,
        }
    }

    fn materialize(&mut self, range: Range<RowIndex>) -> DisplayRows {
        let start = row_to_usize(range.start).min(self.rows.len());
        let end = row_to_usize(range.end).min(self.rows.len());
        DisplayRows {
            rows: self.rows[start..end].to_vec(),
        }
    }

    fn copy_range(&mut self, range: DocRange, _markdown: BlockMarkdown) -> Option<CopyOutput> {
        copy_doc_range(range, |out, row, bytes| {
            let row = self.rows.get(row_to_usize(row))?;
            out.push_str(text::slice_snapped_graphemes(&row.text, bytes));
            Some(())
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn search_pattern_whole_word_skips_matches_touching_word_characters() {
        let pattern_text = SearchPattern::whole_word("foo");
        let pattern = SearchPattern::parse(&pattern_text);
        assert_eq!(pattern.needle, "foo");
        let hits = pattern
            .find_in("foo foobar barfoo _foo foo.")
            .collect::<Vec<_>>();
        assert_eq!(hits, vec![0, 23]);
    }

    #[test]
    fn search_pattern_markers_work_alone_and_plain_queries_stay_literal() {
        let hits = |query: &str, text: &str| {
            SearchPattern::parse(query)
                .find_in(text)
                .collect::<Vec<_>>()
        };
        assert_eq!(hits("\\<foo", "foo xfoo foobar"), vec![0, 9]);
        assert_eq!(hits("foo\\>", "foo xfoo foobar"), vec![0, 5]);
        assert_eq!(hits("foo", "foo xfoo foobar"), vec![0, 5, 9]);
        assert!(hits("\\<\\>", "foo").is_empty());
    }

    use super::*;

    fn text_row(text: &str, selectable: Range<usize>) -> DisplayRow {
        DisplayRow::new(text.into(), std::iter::once(selectable).collect())
    }

    fn link_text(rows: &[DisplayRow], row: RowIndex, byte_col: usize) -> Option<String> {
        StaticRowsDocument::new(rows.to_vec()).link_text_at(DocPosition { row, byte_col })
    }

    #[test]
    fn link_text_stops_at_whitespace_quotes_and_chrome() {
        let rows = [text_row("edit_file \"src/a.rs\"  1.2s", 0..20)];

        assert_eq!(link_text(&rows, 0, 13).as_deref(), Some("src/a.rs"));
        assert_eq!(link_text(&rows, 0, 9), None);
        assert_eq!(link_text(&rows, 0, 10), None);
        assert_eq!(link_text(&rows, 0, 24), None);
    }

    #[test]
    fn link_text_follows_soft_wraps_past_row_chrome() {
        let rows = [
            text_row("cat crates/ed", 0..13),
            text_row("  it/src/ro", 2..11).with_break_before(RowBreak::Soft),
            text_row("  w.rs | wc", 2..11).with_break_before(RowBreak::Soft),
            text_row("next", 0..4).with_break_before(RowBreak::Hard),
        ];
        let path = Some("crates/edit/src/row.rs");

        assert_eq!(link_text(&rows, 0, 6).as_deref(), path);
        assert_eq!(link_text(&rows, 1, 5).as_deref(), path);
        assert_eq!(link_text(&rows, 2, 3).as_deref(), path);
        assert_eq!(link_text(&rows, 2, 9).as_deref(), Some("wc"));
        assert_eq!(link_text(&rows, 3, 1).as_deref(), Some("next"));
    }

    #[test]
    fn adopting_a_smaller_document_total_keeps_the_materialized_window_backed() {
        let mut rows = MaterializedRows {
            clamped_scroll: 2000,
            row_base: 1988,
            total_rows: 2039,
            materialized_rows: 51,
        };
        rows.adopt_document_total(1912);
        assert_eq!(rows.total_rows, 2039);
        assert!(rows.covers_viewport(2000, 34));
        rows.adopt_document_total(3000);
        assert_eq!(rows.total_rows, 3000);
    }

    #[test]
    fn signed_row_arithmetic_saturates_at_both_bounds() {
        assert_eq!(add_signed_row(5, 3), 8);
        assert_eq!(add_signed_row(5, -3), 2);
        assert_eq!(add_signed_row(2, -3), 0);
        assert_eq!(add_signed_row(RowIndex::MAX - 1, 3), RowIndex::MAX);
        assert_eq!(add_signed_row(5, isize::MIN), 0);
    }

    #[test]
    fn buffer_document_copies_row_ranges() {
        let mut buf = Buffer::new(BufId(1), crate::BufCreateOpts::default());
        buf.set_all_lines(vec!["alpha".into(), "beta".into(), "gamma".into()]);
        let mut doc = BufferDocument::new(&buf, None);

        let copied = doc
            .copy_range(
                DocRange {
                    start: DocPosition {
                        row: 0,
                        byte_col: 1,
                    },
                    end: DocPosition {
                        row: 2,
                        byte_col: 2,
                    },
                },
                BlockMarkdown::default(),
            )
            .expect("copy range");
        assert_eq!(copied.kill_ring.text(), "lpha\nbeta\nga");
    }

    #[test]
    fn copied_rows_keep_leading_blank_rows() {
        let mut buf = Buffer::new(BufId(1), crate::BufCreateOpts::default());
        buf.set_all_lines(vec!["".into(), "".into(), "beta".into()]);

        let copied = BufferDocument::new(&buf, None)
            .copy_range(
                DocRange {
                    start: DocPosition::default(),
                    end: DocPosition {
                        row: 2,
                        byte_col: 4,
                    },
                },
                BlockMarkdown::default(),
            )
            .expect("copy range");
        assert_eq!(copied.kill_ring.text(), "\n\nbeta");
    }

    #[test]
    fn rows_outside_the_loaded_slice_read_as_empty_and_do_not_copy() {
        let mut buf = Buffer::new(BufId(1), crate::BufCreateOpts::default());
        buf.set_all_lines(vec!["ten".into(), "eleven".into()]);
        let mut doc = BufferDocument::new(
            &buf,
            Some(MaterializedRows {
                clamped_scroll: 10,
                row_base: 10,
                total_rows: 20,
                materialized_rows: 2,
            }),
        );
        assert_eq!(
            doc.materialize(9..13).text_rows(),
            ["", "ten", "eleven", ""]
        );

        let copy = |doc: &mut BufferDocument, first, end| {
            let at = |row| DocPosition { row, byte_col: 0 };
            let range = DocRange {
                start: at(first),
                end: at(end),
            };
            doc.copy_range(range, BlockMarkdown::default())
                .map(|copy| copy.clipboard)
        };
        assert_eq!(copy(&mut doc, 10, 12).as_deref(), Some("ten\neleven"));
        assert_eq!(copy(&mut doc, 9, 11), None);
        assert_eq!(copy(&mut doc, 11, 13), None);
    }

    #[test]
    fn row_document_copy_snaps_stale_offsets_to_graphemes() {
        let grapheme = "e\u{301}";
        let mut buf = Buffer::new(BufId(1), crate::BufCreateOpts::default());
        buf.set_all_lines(vec![format!("{grapheme}x")]);
        let mut doc = BufferDocument::new(&buf, None);
        let copied = doc
            .copy_range(
                DocRange {
                    start: DocPosition {
                        row: 0,
                        byte_col: 1,
                    },
                    end: DocPosition {
                        row: 0,
                        byte_col: grapheme.len(),
                    },
                },
                BlockMarkdown::default(),
            )
            .expect("copy range");

        assert_eq!(copied.kill_ring.text(), grapheme);
    }

    #[test]
    fn search_next_match_scans_document_chunks_until_first_match() {
        struct CountingDoc {
            rows: Vec<DisplayRow>,
            materialized: Vec<Range<RowIndex>>,
        }

        impl DisplayDocument for CountingDoc {
            fn snapshot(&mut self) -> DisplaySnapshot {
                DisplaySnapshot {
                    generation: 0,
                    total_rows: self.rows.len() as RowIndex,
                }
            }

            fn materialize(&mut self, range: Range<RowIndex>) -> DisplayRows {
                self.materialized.push(range.clone());
                let start = row_to_usize(range.start).min(self.rows.len());
                let end = row_to_usize(range.end).min(self.rows.len());
                DisplayRows {
                    rows: self.rows[start..end].to_vec(),
                }
            }

            fn copy_range(
                &mut self,
                _range: DocRange,
                _markdown: BlockMarkdown,
            ) -> Option<CopyOutput> {
                None
            }
        }

        let mut rows = (0..20)
            .map(|i| DisplayRow::new(format!("row {i}"), std::iter::once(0..5).collect()))
            .collect::<Vec<_>>();
        rows[3] = DisplayRow::new("hidden needle".into(), Vec::new());
        rows[12] = DisplayRow::new("visible needle".into(), std::iter::once(0..14).collect());
        let mut doc = CountingDoc {
            rows,
            materialized: Vec::new(),
        };

        let found = doc.search_next_match(
            "needle",
            DocumentSearch::new(DocPosition::default(), true),
            4,
        );

        assert_eq!(
            found,
            SearchStep::Found(DocRange {
                start: DocPosition {
                    row: 12,
                    byte_col: 8
                },
                end: DocPosition {
                    row: 12,
                    byte_col: 14
                },
            })
        );
        assert_eq!(doc.materialized, vec![0..4, 4..8, 8..12, 12..16]);
    }

    #[test]
    fn search_text_skips_rendering_rows_that_cannot_match_without_changing_results() {
        struct FilteredDoc {
            rows: Vec<DisplayRow>,
            /// Rows whose cheap text is unknown, so they must render.
            opaque: Vec<RowIndex>,
            materialized: Vec<Range<RowIndex>>,
        }

        impl DisplayDocument for FilteredDoc {
            fn snapshot(&mut self) -> DisplaySnapshot {
                DisplaySnapshot {
                    generation: 0,
                    total_rows: self.rows.len() as RowIndex,
                }
            }

            fn materialize(&mut self, range: Range<RowIndex>) -> DisplayRows {
                self.materialized.push(range.clone());
                DisplayRows {
                    rows: self.rows[row_to_usize(range.start)..row_to_usize(range.end)].to_vec(),
                }
            }

            fn copy_range(
                &mut self,
                _range: DocRange,
                _markdown: BlockMarkdown,
            ) -> Option<CopyOutput> {
                None
            }

            fn search_text(
                &mut self,
                rows: Range<RowIndex>,
                visit: &mut dyn FnMut(RowIndex, Option<&str>),
            ) -> bool {
                for row in rows {
                    let text = self.rows[row_to_usize(row)].text.as_str();
                    visit(row, (!self.opaque.contains(&row)).then_some(text));
                }
                true
            }
        }

        let selectable =
            |text: &str| DisplayRow::new(text.to_owned(), std::iter::once(0..text.len()).collect());
        let mut rows: Vec<_> = (0..20).map(|i| selectable(&format!("row {i}"))).collect();
        rows[5] = selectable("a needle");
        rows[6] = selectable("needle again");
        rows[9] = DisplayRow::new("hidden needle".into(), Vec::new());
        rows[14] = selectable("last needle");
        let mut unfiltered = StaticRowsDocument::new(rows.clone());
        let origin = DocPosition {
            row: 7,
            byte_col: 0,
        };

        let mut filtered = FilteredDoc {
            rows: rows.clone(),
            opaque: vec![2, 6],
            materialized: Vec::new(),
        };
        for forward in [true, false] {
            let search = DocumentSearch::new(origin, forward);
            assert_eq!(
                filtered.search_next_match("needle", search, 8),
                unfiltered.search_next_match("needle", search, 8),
            );
        }
        // Only rows holding the needle, plus the opaque row, ever render.
        assert!(filtered
            .materialized
            .iter()
            .flat_map(Clone::clone)
            .all(|row| [2, 5, 6, 9, 14].contains(&row)));
        assert!(
            filtered.materialized.contains(&(5..7)),
            "{:?}",
            filtered.materialized
        );
    }

    #[test]
    fn search_next_match_wraps_backward_from_origin() {
        let mut doc = StaticRowsDocument::from_text_rows(vec![
            "first needle".into(),
            "middle".into(),
            "last needle".into(),
        ]);

        let found = doc.search_next_match(
            "needle",
            DocumentSearch::new(DocPosition::default(), false),
            2,
        );

        assert_eq!(
            found,
            SearchStep::Found(DocRange {
                start: DocPosition {
                    row: 2,
                    byte_col: 5
                },
                end: DocPosition {
                    row: 2,
                    byte_col: 11
                },
            })
        );
    }

    #[test]
    fn search_next_match_skips_chrome_and_reports_utf8_byte_ranges() {
        let hidden = "chrome βγ".to_string();
        let visible = "select βγ here".to_string();
        let start = visible.find("βγ").expect("query start");
        let end = start + "βγ".len();
        let mut doc = StaticRowsDocument::new(vec![
            DisplayRow::new(hidden, std::iter::once(0.."chrome ".len()).collect()),
            DisplayRow::new(visible, std::iter::once(start..end).collect()),
        ]);

        let found =
            doc.search_next_match("βγ", DocumentSearch::new(DocPosition::default(), true), 8);

        assert_eq!(
            found,
            SearchStep::Found(DocRange {
                start: DocPosition {
                    row: 1,
                    byte_col: start
                },
                end: DocPosition {
                    row: 1,
                    byte_col: end
                },
            })
        );
    }

    #[test]
    fn search_stops_at_rows_whose_text_comes_later_and_goes_on_once_it_is_here() {
        struct LateDoc {
            rows: StaticRowsDocument,
            late: Vec<RowIndex>,
        }

        impl DisplayDocument for LateDoc {
            fn snapshot(&mut self) -> DisplaySnapshot {
                self.rows.snapshot()
            }

            fn materialize(&mut self, range: Range<RowIndex>) -> DisplayRows {
                assert!(!range.clone().any(|row| self.late.contains(&row)));
                self.rows.materialize(range)
            }

            fn copy_range(
                &mut self,
                range: DocRange,
                markdown: BlockMarkdown,
            ) -> Option<CopyOutput> {
                self.rows.copy_range(range, markdown)
            }

            fn unread_row(&mut self, mut rows: Range<RowIndex>, forward: bool) -> Option<RowIndex> {
                let late = |row: &RowIndex| self.late.contains(row);
                if forward {
                    rows.find(late)
                } else {
                    rows.rfind(late)
                }
            }
        }

        let text = |row| match row {
            1 | 5 | 9 => format!("needle {row}"),
            _ => format!("row {row}"),
        };
        for (forward, late, order) in [
            (true, vec![7, 9, 0], [5, 9, 1]),
            (false, vec![0, 7, 3], [1, 9, 5]),
        ] {
            let mut doc = LateDoc {
                rows: StaticRowsDocument::from_text_rows((0..12).map(text).collect()),
                late,
            };
            let mut origin = DocPosition {
                row: 4,
                byte_col: 0,
            };
            for expected in order {
                let mut search = DocumentSearch::new(origin, forward);
                let found = loop {
                    match doc.search_next_match("needle", search, 4) {
                        SearchStep::Found(found) => break found,
                        SearchStep::Unread { rows, search: next } => {
                            assert!(doc.late.iter().any(|row| rows.contains(row)));
                            doc.late.retain(|row| !rows.contains(row));
                            search = next;
                        }
                        SearchStep::Missing => panic!("row {expected} matches"),
                    }
                };
                assert_eq!(found.start.row, expected);
                origin = if forward { found.end } else { found.start };
            }
        }
    }

    #[test]
    fn display_search_matches_expand_to_complete_graphemes() {
        let text = "e\u{301} 🇨🇦 9\u{fe0f}".to_string();
        let row = DisplayRow::new(text.clone(), std::iter::once(0..text.len()).collect());
        for (query, grapheme) in [
            ("e", "e\u{301}"),
            ("\u{301}", "e\u{301}"),
            ("🇨", "🇨🇦"),
            ("9", "9\u{fe0f}"),
        ] {
            let start = text.find(grapheme).unwrap();
            assert_eq!(
                display_row_matches(&row, 4, query).collect::<Vec<_>>(),
                vec![DocRange {
                    start: DocPosition {
                        row: 4,
                        byte_col: start,
                    },
                    end: DocPosition {
                        row: 4,
                        byte_col: start + grapheme.len(),
                    },
                }],
                "query={query:?}"
            );
        }
    }

    #[test]
    fn display_rows_track_selectable_text_and_visual_breaks() {
        let unicode = "α keep".to_string();
        let soft = "wrapped".to_string();
        let hard = "chrome visible".to_string();
        let visible_start = "chrome ".len();
        let rows = DisplayRows {
            rows: vec![
                DisplayRow::new(unicode.clone(), std::iter::once(0.."α".len()).collect()),
                DisplayRow::new(soft.clone(), std::iter::once(0..soft.len()).collect())
                    .with_break_before(RowBreak::Soft),
                DisplayRow::new(
                    hard.clone(),
                    std::iter::once(visible_start..hard.len()).collect(),
                )
                .with_break_before(RowBreak::Hard),
            ],
        };

        assert_eq!(rows.selectable_text(), "α\nwrapped\nvisible");
        assert_eq!(rows.soft_breaks(), vec![unicode.len()]);
        assert_eq!(rows.hard_breaks(), vec![unicode.len() + 1 + soft.len()]);
    }

    #[test]
    fn display_document_action_at_snaps_stale_utf8_offsets() {
        let action = SpanAction::OpenUrl("https://example.test/unicode".into());
        let mut doc = StaticRowsDocument::new(vec![DisplayRow::new(
            "α link".into(),
            std::iter::once(0.."α link".len()).collect(),
        )
        .with_actions(vec![DisplayAction {
            cell_start: 0,
            cell_end: 1,
            action: action.clone(),
        }])]);

        assert_eq!(
            doc.action_at(DocPosition {
                row: 0,
                byte_col: 1,
            }),
            Some(action)
        );
    }

    #[test]
    fn materialized_rows_translate_between_absolute_and_local_rows() {
        let rows = MaterializedRows {
            clamped_scroll: 105,
            row_base: 100,
            total_rows: 1_000,
            materialized_rows: 25,
        };

        assert_eq!(rows.materialized_range(), 100..125);
        assert!(rows.contains_abs_row(100));
        assert!(rows.contains_abs_row(124));
        assert!(!rows.contains_abs_row(125));
        assert_eq!(rows.local_row(117), 17);
        assert_eq!(rows.local_row(1), 0);
        assert_eq!(rows.absolute_row(7), 107);
    }

    #[test]
    fn materialized_rows_validate_and_clamp_backed_viewports() {
        let rows = MaterializedRows {
            clamped_scroll: 110,
            row_base: 100,
            total_rows: 1_000,
            materialized_rows: 40,
        };

        assert!(rows.covers_viewport(100, 20));
        assert!(rows.covers_viewport(120, 20));
        assert!(!rows.covers_viewport(121, 20));
        assert_eq!(rows.nearest_backed_scroll_top(90, 20), Some(100));
        assert_eq!(rows.nearest_backed_scroll_top(130, 20), Some(120));

        let short = MaterializedRows {
            clamped_scroll: 100,
            row_base: 100,
            total_rows: 1_000,
            materialized_rows: 10,
        };
        assert_eq!(short.nearest_backed_scroll_top(100, 20), None);
    }

    #[test]
    fn materialized_rows_range_is_clamped_to_total_rows() {
        let rows = MaterializedRows {
            clamped_scroll: 0,
            row_base: 8,
            total_rows: 10,
            materialized_rows: 10,
        };

        assert_eq!(rows.materialized_range(), 8..10);
        assert!(rows.contains_abs_row(9));
        assert!(!rows.contains_abs_row(10));
    }

    #[test]
    fn display_document_action_at_uses_row_actions() {
        let action = SpanAction::OpenUrl("https://example.test".into());
        let mut doc = StaticRowsDocument::new(vec![DisplayRow::new(
            "open link".into(),
            std::iter::once(0..9).collect(),
        )
        .with_actions(vec![DisplayAction {
            cell_start: 5,
            cell_end: 9,
            action: action.clone(),
        }])]);

        assert_eq!(
            doc.action_at(DocPosition {
                row: 0,
                byte_col: 6
            }),
            Some(action)
        );
        assert_eq!(
            doc.action_at(DocPosition {
                row: 0,
                byte_col: 4
            }),
            None
        );
    }
}
