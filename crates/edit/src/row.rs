use std::ops::Range;

use crate::{text, BufId, Buffer, WinId};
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
/// pointer press landed, and the word or line a multi-click selected.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DocMarks {
    pub cursor: DocPosition,
    pub selection_anchor: Option<DocPosition>,
    pub press: Option<DocPosition>,
    pub unit_range: Option<DocRange>,
    /// Anchor and cursor of the last visual selection, in selection order.
    pub last_visual: Option<(DocPosition, DocPosition)>,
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextRange {
    Bytes(Range<usize>),
    Rows(DocRange),
}

impl TextRange {
    pub fn rows(&self) -> Option<DocRange> {
        match self {
            Self::Rows(range) => Some(*range),
            Self::Bytes(_) => None,
        }
    }

    pub fn start_position(&self) -> Option<DocPosition> {
        self.rows().map(|range| range.start)
    }
}

impl From<DocRange> for TextRange {
    fn from(range: DocRange) -> Self {
        Self::Rows(range)
    }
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
    fn copy_range(&mut self, range: TextRange, markdown: BlockMarkdown) -> Option<CopyOutput>;

    /// Where `marks` are now. A document that measures rows as it loads
    /// them moves its content to other rows; it keeps each mark on the
    /// content it was set on. A mark the view changed since the document
    /// last returned it is set anew where it is.
    fn keep_marks(&mut self, marks: DocMarks) -> DocMarks {
        marks
    }

    fn search_matches(
        &mut self,
        query: &str,
        _origin: DocPosition,
        _forward: bool,
        chunk_rows: RowIndex,
    ) -> Vec<DocRange> {
        let total_rows = self.snapshot().total_rows;
        scan_document_rows(self, query, 0, total_rows, chunk_rows)
    }

    fn search_next_match(
        &mut self,
        query: &str,
        origin: DocPosition,
        forward: bool,
        chunk_rows: RowIndex,
    ) -> Option<DocRange> {
        let total_rows = self.snapshot().total_rows;
        search_document_next(self, query, origin, forward, total_rows, chunk_rows)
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

pub(crate) fn scan_document_rows<D: DisplayDocument + ?Sized>(
    document: &mut D,
    query: &str,
    start: RowIndex,
    total_rows: RowIndex,
    chunk_rows: RowIndex,
) -> Vec<DocRange> {
    if query.is_empty() || start >= total_rows {
        return Vec::new();
    }
    let mut matches = Vec::new();
    let chunk_rows = chunk_rows.max(1);
    let mut row = start;
    while row < total_rows {
        let count = chunk_rows.min(total_rows - row);
        collect_range_matches(
            document,
            query,
            row..row.saturating_add(count),
            &mut matches,
        );
        row = row.saturating_add(count);
    }
    matches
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

fn collect_range_matches<D: DisplayDocument + ?Sized>(
    document: &mut D,
    query: &str,
    range: Range<RowIndex>,
    matches: &mut Vec<DocRange>,
) {
    for run in candidate_runs(document, query, range) {
        let display = document.materialize(run.clone());
        collect_display_matches(&display.rows, run.start, query, matches);
    }
}

pub(crate) fn search_document_next<D: DisplayDocument + ?Sized>(
    document: &mut D,
    query: &str,
    origin: DocPosition,
    forward: bool,
    total_rows: RowIndex,
    chunk_rows: RowIndex,
) -> Option<DocRange> {
    if query.is_empty() || total_rows == 0 {
        return None;
    }
    let start = origin.row.min(total_rows.saturating_sub(1));
    if forward {
        search_forward_range(document, query, start..total_rows, Some(origin), chunk_rows).or_else(
            || {
                search_forward_range(
                    document,
                    query,
                    0..start.saturating_add(1),
                    None,
                    chunk_rows,
                )
            },
        )
    } else {
        search_backward_range(
            document,
            query,
            0..start.saturating_add(1),
            Some(origin),
            chunk_rows,
        )
        .or_else(|| search_backward_range(document, query, start..total_rows, None, chunk_rows))
    }
}

fn search_forward_range<D: DisplayDocument + ?Sized>(
    document: &mut D,
    query: &str,
    range: std::ops::Range<RowIndex>,
    min_pos: Option<DocPosition>,
    chunk_rows: RowIndex,
) -> Option<DocRange> {
    if range.start >= range.end {
        return None;
    }
    let chunk_rows = chunk_rows.max(1);
    let mut row = range.start;
    while row < range.end {
        let count = chunk_rows.min(range.end - row);
        for run in candidate_runs(document, query, row..row.saturating_add(count)) {
            let display = document.materialize(run.clone());
            if let Some(found) = first_forward_match(&display.rows, run.start, query, min_pos) {
                return Some(found);
            }
        }
        row = row.saturating_add(count);
    }
    None
}

fn search_backward_range<D: DisplayDocument + ?Sized>(
    document: &mut D,
    query: &str,
    range: std::ops::Range<RowIndex>,
    max_pos: Option<DocPosition>,
    chunk_rows: RowIndex,
) -> Option<DocRange> {
    if range.start >= range.end {
        return None;
    }
    let chunk_rows = chunk_rows.max(1);
    let mut end = range.end;
    while end > range.start {
        let start = end.saturating_sub(chunk_rows).max(range.start);
        for run in candidate_runs(document, query, start..end)
            .into_iter()
            .rev()
        {
            let display = document.materialize(run.clone());
            if let Some(found) = first_backward_match(&display.rows, run.start, query, max_pos) {
                return Some(found);
            }
        }
        end = start;
    }
    None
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
                    || (range.start.row == pos.row && range.start.byte_col > pos.byte_col)
            }) {
                continue;
            }
            return Some(range);
        }
    }
    None
}

pub(crate) fn scan_document_row_window<D: DisplayDocument + ?Sized>(
    document: &mut D,
    query: &str,
    origin: DocPosition,
    total_rows: RowIndex,
    chunk_rows: RowIndex,
) -> Vec<DocRange> {
    if total_rows == 0 {
        return Vec::new();
    }
    let chunk_rows = chunk_rows.max(1);
    let mut matches = Vec::new();
    let start = origin.row.min(total_rows.saturating_sub(1));
    let count = chunk_rows.min(total_rows - start);
    collect_range_matches(
        document,
        query,
        start..start.saturating_add(count),
        &mut matches,
    );
    if matches.is_empty() && start > 0 {
        collect_range_matches(document, query, 0..chunk_rows.min(start), &mut matches);
    }
    matches
}

fn collect_display_matches(
    rows: &[DisplayRow],
    start: RowIndex,
    query: &str,
    matches: &mut Vec<DocRange>,
) {
    for (offset, row) in rows.iter().enumerate() {
        let row_index = start.saturating_add(offset as RowIndex);
        matches.extend(display_row_matches(row, row_index, query));
    }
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

pub struct StaticRowsDocument {
    rows: Vec<DisplayRow>,
    generation: u64,
}

impl StaticRowsDocument {
    pub fn new(rows: Vec<DisplayRow>) -> Self {
        Self {
            rows,
            generation: 0,
        }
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

    pub fn set_rows(&mut self, rows: Vec<DisplayRow>) {
        self.rows = rows;
        self.generation = self.generation.wrapping_add(1);
    }
}

impl DisplayDocument for StaticRowsDocument {
    fn snapshot(&mut self) -> DisplaySnapshot {
        DisplaySnapshot {
            generation: self.generation,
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

    fn copy_range(&mut self, range: TextRange, _markdown: BlockMarkdown) -> Option<CopyOutput> {
        let range = range.rows()?;
        let start_row = range.start.row.min(range.end.row);
        let end_row = range.start.row.max(range.end.row);
        let mut out = String::new();
        for row_idx in start_row..=end_row {
            let row = self.rows.get(row_to_usize(row_idx))?;
            if !out.is_empty() {
                out.push('\n');
            }
            if start_row == end_row {
                let start = range.start.byte_col.min(range.end.byte_col);
                let end = range.start.byte_col.max(range.end.byte_col);
                out.push_str(smelt_buffer::text::slice_snapped_graphemes(
                    &row.text,
                    start..end,
                ));
            } else if row_idx == range.start.row {
                out.push_str(smelt_buffer::text::slice_snapped_graphemes(
                    &row.text,
                    range.start.byte_col..row.text.len(),
                ));
            } else if row_idx == range.end.row {
                out.push_str(smelt_buffer::text::slice_snapped_graphemes(
                    &row.text,
                    0..range.end.byte_col,
                ));
            } else {
                out.push_str(&row.text);
            }
        }
        Some(CopyOutput::same(out))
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

    fn copy_range(&mut self, range: TextRange, _markdown: BlockMarkdown) -> Option<CopyOutput> {
        let range = range.rows()?;
        if (range.start.row, range.start.byte_col) >= (range.end.row, range.end.byte_col) {
            return None;
        }
        let total = self.source.snapshot().total_rows;
        let mut text_out = String::new();
        let mut first = true;
        let end_row = range
            .end
            .row
            .saturating_add(u64::from(range.end.byte_col > 0))
            .min(total);
        let mut base = range.start.row;
        while base < end_row {
            let end = base.saturating_add(256).min(end_row);
            let rows = self.materialize(base..end).rows;
            if rows.len() as u64 != end - base {
                return None;
            }
            for (offset, row) in rows.into_iter().enumerate() {
                let index = base + offset as u64;
                let start = if index == range.start.row {
                    range.start.byte_col
                } else {
                    0
                };
                let end = if index == range.end.row {
                    range.end.byte_col
                } else {
                    row.text.len()
                };
                if !first {
                    text_out.push('\n');
                }
                first = false;
                for selectable in row.selectable_ranges {
                    text_out.push_str(slice(
                        &row.text,
                        start.max(selectable.start)..end.min(selectable.end),
                    ));
                }
            }
            base = end;
        }
        Some(CopyOutput::same(text_out))
    }
}

pub struct BufferDocument<'a> {
    buf: &'a Buffer,
}

impl<'a> BufferDocument<'a> {
    pub fn new(buf: &'a Buffer) -> Self {
        Self { buf }
    }
}

impl DisplayDocument for BufferDocument<'_> {
    fn snapshot(&mut self) -> DisplaySnapshot {
        DisplaySnapshot {
            generation: self.buf.changedtick(),
            total_rows: self.buf.line_count() as RowIndex,
        }
    }

    fn materialize(&mut self, range: Range<RowIndex>) -> DisplayRows {
        let start = row_to_usize(range.start).min(self.buf.line_count());
        let end = row_to_usize(range.end).min(self.buf.line_count());
        let rows = self
            .buf
            .get_lines(start, end)
            .iter()
            .enumerate()
            .map(|(offset, line)| {
                DisplayRow::new(line.clone(), std::iter::once(0..line.len()).collect())
                    .with_atomic_spans(&self.buf.highlights_at(start + offset))
            })
            .collect();
        DisplayRows { rows }
    }

    fn copy_range(&mut self, range: TextRange, _markdown: BlockMarkdown) -> Option<CopyOutput> {
        match range {
            TextRange::Bytes(range) => Some(self.buf.copy_range(range)),
            TextRange::Rows(range) => copy_buffer_doc_range(self.buf, range),
        }
    }
}

pub(crate) fn copy_buffer_doc_range(buf: &Buffer, range: DocRange) -> Option<CopyOutput> {
    let lines = buf.lines();
    if lines.is_empty()
        || (range.start.row, range.start.byte_col) >= (range.end.row, range.end.byte_col)
    {
        return None;
    }
    let mut out = String::new();
    for row_idx in range.start.row..=range.last_selected_row() {
        let row = lines.get(row_to_usize(row_idx))?;
        if !out.is_empty() {
            out.push('\n');
        }
        if range.start.row == range.end.row {
            let start = range.start.byte_col.min(range.end.byte_col);
            let end = range.start.byte_col.max(range.end.byte_col);
            out.push_str(smelt_buffer::text::slice_snapped_graphemes(row, start..end));
        } else if row_idx == range.start.row {
            out.push_str(smelt_buffer::text::slice_snapped_graphemes(
                row,
                range.start.byte_col..row.len(),
            ));
        } else if row_idx == range.end.row {
            out.push_str(smelt_buffer::text::slice_snapped_graphemes(
                row,
                0..range.end.byte_col,
            ));
        } else {
            out.push_str(row);
        }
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
    pub fn materialized_range(self) -> Range<RowIndex> {
        self.row_base
            ..self
                .row_base
                .saturating_add(self.materialized_rows)
                .min(self.total_rows)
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
    pub gutter_width: u16,
    pub content_width: u16,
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
    pub gutter_width: u16,
    pub content_width: u16,
}

pub fn row_to_usize(row: RowIndex) -> usize {
    row.min(usize::MAX as RowIndex) as usize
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
    fn static_rows_document_materializes_and_copies_ranges() {
        let mut doc = StaticRowsDocument::from_text_rows(vec!["alpha".into(), "beta".into()]);
        assert_eq!(doc.snapshot().total_rows, 2);
        assert_eq!(doc.materialize(1..2).text_rows(), vec!["beta"]);

        let copied = doc
            .copy_range(
                TextRange::Rows(DocRange {
                    start: DocPosition {
                        row: 0,
                        byte_col: 1,
                    },
                    end: DocPosition {
                        row: 1,
                        byte_col: 2,
                    },
                }),
                BlockMarkdown::default(),
            )
            .expect("copy range");
        assert_eq!(copied.kill_ring.text(), "lpha\nbe");
    }

    #[test]
    fn buffer_document_copies_row_ranges() {
        let mut buf = Buffer::new(BufId(1), crate::BufCreateOpts::default());
        buf.set_all_lines(vec!["alpha".into(), "beta".into(), "gamma".into()]);
        let mut doc = BufferDocument::new(&buf);

        let copied = doc
            .copy_range(
                TextRange::Rows(DocRange {
                    start: DocPosition {
                        row: 0,
                        byte_col: 1,
                    },
                    end: DocPosition {
                        row: 2,
                        byte_col: 2,
                    },
                }),
                BlockMarkdown::default(),
            )
            .expect("copy range");
        assert_eq!(copied.kill_ring.text(), "lpha\nbeta\nga");
    }

    #[test]
    fn row_document_copy_snaps_stale_offsets_to_graphemes() {
        let grapheme = "e\u{301}";
        let mut doc = StaticRowsDocument::from_text_rows(vec![format!("{grapheme}x")]);
        let copied = doc
            .copy_range(
                TextRange::Rows(DocRange {
                    start: DocPosition {
                        row: 0,
                        byte_col: 1,
                    },
                    end: DocPosition {
                        row: 0,
                        byte_col: grapheme.len(),
                    },
                }),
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
                _range: TextRange,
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
            DocPosition {
                row: 0,
                byte_col: 0,
            },
            true,
            4,
        );

        assert_eq!(
            found,
            Some(DocRange {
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
                _range: TextRange,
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
            assert_eq!(
                filtered.search_next_match("needle", origin, forward, 8),
                unfiltered.search_next_match("needle", origin, forward, 8),
            );
        }
        assert_eq!(
            filtered.search_matches("needle", origin, true, 8),
            unfiltered.search_matches("needle", origin, true, 8),
        );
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
            DocPosition {
                row: 0,
                byte_col: 0,
            },
            false,
            2,
        );

        assert_eq!(
            found,
            Some(DocRange {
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

        let found = doc.search_next_match(
            "βγ",
            DocPosition {
                row: 0,
                byte_col: 0,
            },
            true,
            8,
        );

        assert_eq!(
            found,
            Some(DocRange {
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
