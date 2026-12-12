//! Transcript block history, streaming state, projection, and cursor glyph cache.

#[cfg(test)]
use crate::app::transcript_scroll_trace::TranscriptInteractionTraceEvent;
#[cfg(any(test, feature = "harness"))]
use crate::app::transcript_scroll_trace::TranscriptScrollTraceFrame;
use crate::app::transcript_scroll_trace::{
    TranscriptProjectionTargetTrace, TranscriptRecordTraceRange, TranscriptRevealCursor,
    TranscriptScrollIntent, TranscriptScrollTrace, TranscriptScrollTraceFrameStart,
    TranscriptScrollTraceRenderInput, TranscriptTraceAnchor, TranscriptVisibleContentAnchor,
};
use crate::app::TuiApp;
use crate::smelt_edit::{
    add_signed_row, Buffer, DisplayDocument, DisplayRow, DisplayRows, DisplaySnapshot, DocPosition,
    DocRange, DocumentCommand, RowIndex, TextRange, Theme, VerticalScroll,
};
use smelt_transcript::content::file_icons::FileIconOptions;
use smelt_transcript::content::highlight::InlineOptions;
use smelt_view::transcript_buf::{BlockTextOffset, TranscriptRowAnchor};

use smelt_core::lua::runtime::LuaRuntime;
use smelt_transcript::content::transcript::Transcript;
use smelt_transcript::transcript_model::{
    Block, BlockHistory, BlockId, Status, ToolOutputRef, ToolStatus, TranscriptBlockRecordWithId,
};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};

const DISPLAY_ONLY_TRANSCRIPT_OVERSCAN_VIEWPORTS: u16 = 3;
const DISPLAY_ONLY_TRANSCRIPT_MIN_TARGET_ROWS: u16 = 80;
/// Screens of rows a record window holds around what it is built for.
const TRANSCRIPT_RECORD_WINDOW_SCREENS: RowIndex = 64;
/// Records a growing window reads per store query.
const TRANSCRIPT_RECORD_WINDOW_READ_STEP: usize = 128;
const TRANSCRIPT_LOCAL_PAGE_GUARD_VIEWPORTS: RowIndex = 8;

mod memory;
pub(crate) use memory::TranscriptMemoryBudget;
#[cfg(test)]
pub(crate) use memory::TranscriptMemorySnapshot;

pub(crate) use super::transcript_record_loader::LoadedRecordWindow;
use super::transcript_record_loader::{
    TranscriptWindowLoadResult, TranscriptWindowQueue, TranscriptWindowRequest,
};

pub(crate) type TranscriptStoreAddress = smelt_session::SessionStoreAddress;

pub(crate) struct LoadedTranscript {
    pub(crate) transcript: Transcript,
    pub(crate) record_window: Option<LoadedRecordWindow>,
    pub(crate) store_address: Option<TranscriptStoreAddress>,
    retained_store: Option<SqliteTranscriptStore>,
}

impl LoadedTranscript {
    pub(crate) fn full(transcript: Transcript) -> Self {
        Self {
            transcript,
            record_window: None,
            store_address: None,
            retained_store: None,
        }
    }

    pub(crate) fn tail_from_sqlite(
        store_address: TranscriptStoreAddress,
        width: u16,
        viewport_rows: u16,
    ) -> Option<Self> {
        let store = {
            let _perf = smelt_perf::perf::begin("transcript:resume_tail:open_store");
            SqliteTranscriptStore::open_read_only(&store_address).ok()?
        };
        let target_rows = record_tail_target_rows(viewport_rows);
        let slice = {
            let _perf = smelt_perf::perf::begin("transcript:resume_tail:read_tail_slice");
            store
                .read_tail_record_slice_for_rows(width, target_rows)
                .ok()?
        };
        smelt_perf::perf::record_value("transcript:sqlite:record_total", slice.total_count as u64);
        smelt_perf::perf::record_value("transcript:sqlite:record_loaded", slice.len() as u64);
        let _perf = smelt_perf::perf::begin("transcript:resume_tail:build_loaded");
        let record_window = LoadedRecordWindow::from_slice(slice)?;
        Some(Self {
            transcript: Transcript::new(),
            record_window: Some(record_window),
            store_address: Some(store_address),
            retained_store: Some(store),
        })
    }

    pub(crate) fn from_record_slice(
        slice: smelt_store::TranscriptRecordSlice,
        store_address: TranscriptStoreAddress,
    ) -> Option<Self> {
        let record_window = LoadedRecordWindow::from_slice(slice)?;
        Some(Self {
            transcript: Transcript::new(),
            record_window: Some(record_window),
            store_address: Some(store_address),
            retained_store: None,
        })
    }

    pub(crate) fn empty_from_store(store_address: TranscriptStoreAddress) -> Self {
        Self {
            transcript: Transcript::new(),
            record_window: None,
            store_address: Some(store_address),
            retained_store: None,
        }
    }
}

mod storage;
use storage::{SqliteTranscriptStore, TranscriptStoreCache};

pub(crate) fn record_tail_target_rows(viewport_rows: u16) -> u16 {
    viewport_rows
        .max(1)
        .saturating_mul(DISPLAY_ONLY_TRANSCRIPT_OVERSCAN_VIEWPORTS.saturating_add(1))
        .max(DISPLAY_ONLY_TRANSCRIPT_MIN_TARGET_ROWS)
}

fn record_record_window_metrics(window: &LoadedRecordWindow) {
    smelt_perf::perf::record_value("transcript:record_window:start", window.start.get() as u64);
    smelt_perf::perf::record_value("transcript:record_window:end", window.end().get() as u64);
    smelt_perf::perf::record_value("transcript:record_window:total", window.total_count as u64);
    smelt_perf::perf::record_value(
        "transcript:record_window:loaded",
        window.records.len() as u64,
    );
}

mod extent;
use extent::{ExtentEstimates, ExtentLayoutKey, TranscriptExtent};

pub(crate) struct ReasoningSummarySnapshot {
    pub(crate) id: BlockId,
    pub(crate) title: Option<String>,
    pub(crate) summary_titles: Vec<String>,
    pub(crate) content: String,
}

pub(super) fn reasoning_summary_block(
    previous: Option<&ReasoningSummarySnapshot>,
    title: Option<String>,
    body: &str,
) -> Block {
    let title = title
        .map(|title| smelt_buffer::text::trim_whitespace(&title).to_string())
        .filter(|title| !title.is_empty());
    let body = smelt_buffer::text::trim_whitespace(body);
    let mut content = previous
        .map(|previous| previous.content.clone())
        .unwrap_or_default();
    let mut summary_titles = previous
        .map(|previous| previous.summary_titles.clone())
        .unwrap_or_default();
    if let Some(title) = &title {
        if summary_titles.last() != Some(title) {
            summary_titles.push(title.clone());
        }
    }
    if !body.is_empty() {
        if !content.is_empty() {
            content.push('\n');
        }
        content.push_str(body);
    }
    Block::Thinking {
        title: title.or_else(|| previous.and_then(|previous| previous.title.clone())),
        summary_titles,
        content: content.into(),
        kind: protocol::ReasoningKind::Summary,
    }
}

static NEXT_TRANSCRIPT_LOAD_CONTEXT_ID: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1);

fn next_transcript_load_context_id() -> u64 {
    NEXT_TRANSCRIPT_LOAD_CONTEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

pub struct TranscriptDocument {
    load_context_id: u64,
    /// Bumped whenever the history is replaced.
    record_epoch: u64,
    content: TranscriptContentState,
    records: TranscriptRecordState,
    store_cache: TranscriptStoreCache,
    extent: TranscriptExtent,
    /// The extent's rows for the active window, last computed.
    window_rows: Option<WindowRows>,
    /// Presentation generation whose view state changes the extent has
    /// forgotten the rows of.
    presentation_seen: u64,
    viewport: TranscriptViewportRuntime,
    memory_budget: TranscriptMemoryBudget,
    /// Whether `memory_budget` was set explicitly instead of following the viewport.
    memory_budget_fixed: bool,
}

struct TranscriptContentState {
    transcript: Transcript,
    projection: smelt_view::transcript_buf::TranscriptProjection,
    compaction_preview_id: Option<BlockId>,
}

/// Where the transcript records live and the window load in flight. The
/// records themselves are the history's: its window and the blocks outside
/// it that may still change.
#[derive(Default)]
struct TranscriptRecordState {
    store_address: Option<TranscriptStoreAddress>,
    loads: TranscriptWindowQueue,
    /// The view's marks, by content.
    marks: ViewMarks,
    /// The range of the last window load, when it failed. It is not asked
    /// for again until a retry; other ranges still load.
    failed_load: Option<Range<smelt_store::TranscriptRecordOffset>>,
    /// The last tail window found within its bounds, with the width,
    /// viewport rows and kept record it was checked for, so frames that keep
    /// it do not measure it again. Rows that grow in place are checked again
    /// once the range moves.
    tail_within_bounds: Option<(Range<usize>, u16, u16, Option<usize>)>,
    window_loads: u64,
    window_load_duration_us: u64,
}

/// The view's marks: the cursor, the selection start, the press of a drag,
/// and the two ends of the word or line the drag selected.
#[derive(Clone, Copy)]
pub(super) struct Marks<T>([Option<T>; 5]);

/// The view's marks, each with its content.
pub(super) type ViewMarks = Marks<PositionMark>;

impl<T> Default for Marks<T> {
    fn default() -> Self {
        Self([None, None, None, None, None])
    }
}

impl<T> Marks<T> {
    fn selection_anchor(&self) -> Option<&T> {
        self.0[1].as_ref()
    }

    fn clear_cursor(&mut self) {
        self.0[0] = None;
    }

    fn map<U>(self, mut f: impl FnMut(T) -> U) -> Marks<U> {
        Marks(self.0.map(|mark| mark.map(&mut f)))
    }
}

impl Marks<crate::smelt_edit::DocPosition> {
    fn of(marks: crate::smelt_edit::DocMarks) -> Self {
        Self([
            Some(marks.cursor),
            marks.selection_anchor,
            marks.press,
            marks.unit_range.map(|range| range.start),
            marks.unit_range.map(|range| range.end),
        ])
    }

    /// The marks, with `cursor` where they hold none.
    fn into_doc(self, cursor: crate::smelt_edit::DocPosition) -> crate::smelt_edit::DocMarks {
        let [own_cursor, selection_anchor, press, unit_start, unit_end] = self.0;
        crate::smelt_edit::DocMarks {
            cursor: own_cursor.unwrap_or(cursor),
            selection_anchor,
            press,
            unit_range: unit_start
                .zip(unit_end)
                .map(|(start, end)| crate::smelt_edit::DocRange { start, end }),
        }
    }
}

/// The record a window is chosen to hold, and whether the active window may
/// stay.
#[derive(Clone, Copy, Debug)]
enum WindowTarget {
    /// A window grown from `record`, `above` quarters of its rows before it.
    Grown { record: usize, above: RowIndex },
    /// The active window while it holds `record`, else one centered on it.
    Holding(usize),
    /// The active window while it keeps an eighth of a window's rows on each
    /// side of `record`, else [`Self::Grown`].
    Showing { record: usize, above: RowIndex },
}

impl WindowTarget {
    /// A window grown from `record`, half of its rows on each side.
    const fn centered(record: usize) -> Self {
        Self::Grown { record, above: 2 }
    }

    /// The active window while it keeps room around `record`, else one that
    /// starts at it. Near the end it extends backwards instead, so the
    /// viewport below the record stays filled.
    const fn starting_at(record: usize) -> Self {
        Self::Showing { record, above: 0 }
    }
}

/// The extent's rows for the records of a window, as running sums.
struct WindowRows {
    /// Width, window start and end, and extent revision they are for.
    key: (u16, usize, usize, u64),
    /// Rows before each record of the window, and of the whole window last.
    prefix: Vec<RowIndex>,
    /// Whether the projection holds these rows as its row hints.
    hinted: bool,
}

impl WindowRows {
    /// Rows of `range`, records of the window.
    fn rows(&self, range: Range<usize>) -> RowIndex {
        let start = self.key.1;
        self.prefix[range.end - start] - self.prefix[range.start - start]
    }
}

/// Rows and text bytes of a contiguous run of records, read a chunk at a
/// time as a window grows over them.
struct RecordCosts {
    start: usize,
    rows: VecDeque<RowIndex>,
    bytes: VecDeque<usize>,
}

impl RecordCosts {
    fn end(&self) -> usize {
        self.start + self.rows.len()
    }

    fn covers(&self, record: usize) -> bool {
        (self.start..self.end()).contains(&record)
    }

    fn at(&self, record: usize) -> (RowIndex, usize) {
        let index = record - self.start;
        (self.rows[index], self.bytes[index])
    }

    fn rows(&self, range: Range<usize>) -> impl Iterator<Item = RowIndex> + '_ {
        range.map(|record| self.at(record).0)
    }

    fn bytes(&self, range: Range<usize>) -> impl Iterator<Item = usize> + '_ {
        range.map(|record| self.at(record).1)
    }

    /// Adds `other`, the run just before or just after this one.
    fn join(&mut self, other: Self) {
        if other.end() == self.start {
            for (rows, bytes) in other.rows.into_iter().zip(other.bytes).rev() {
                self.rows.push_front(rows);
                self.bytes.push_front(bytes);
            }
            self.start = other.start;
        } else {
            debug_assert_eq!(other.start, self.end());
            self.rows.extend(other.rows);
            self.bytes.extend(other.bytes);
        }
    }
}

#[derive(Default)]
struct TranscriptViewportRuntime {
    state: TranscriptViewportState,
    /// Width and rows of the viewport the last projection planned for.
    size: Option<(u16, u16)>,
    trace: Option<TranscriptScrollTrace>,
    #[cfg(test)]
    projection_count: usize,
}

fn minimum_materialized_total_rows(
    row_base: RowIndex,
    clamped_scroll: RowIndex,
    viewport_rows: u16,
) -> RowIndex {
    let viewport_rows = RowIndex::from(viewport_rows.max(1));
    let visible_end = if clamped_scroll == 0 {
        0
    } else {
        clamped_scroll.saturating_add(viewport_rows)
    };
    row_base.max(visible_end)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TranscriptAnchorBias {
    Top,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TranscriptContentAnchor {
    record_index: usize,
    block_id: BlockId,
    /// Durable offset within `block_id`; grouped rows use the representative block's start.
    block_row_offset: RowIndex,
    /// Rows above the text of `block_id`, in its leading gap; 0 in the text.
    rows_above_text: RowIndex,
    /// Text position of `block_row_offset`, taken at the first reflow so later
    /// reflows place the same text instead of the same row index.
    text_position: Option<smelt_view::transcript_buf::BlockRowPosition>,
    bias: TranscriptAnchorBias,
    /// Exact projected position while its render node remains present.
    row_anchor: TranscriptRowAnchor,
    fallback_row: RowIndex,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TranscriptNodeAnchor {
    record_index: usize,
    block_id: BlockId,
    node_index: usize,
    row_anchor: TranscriptRowAnchor,
}

impl TranscriptNodeAnchor {
    fn node_row(self) -> NodeRowAnchor {
        NodeRowAnchor {
            block_id: self.block_id,
            node_index: self.node_index,
            row_anchor: self.row_anchor,
        }
    }
}

/// A row of a projected node and the block that represents the node, which
/// find the row again while the node stays projected. Unlike
/// [`TranscriptNodeAnchor`] it has no record, which a block that is never
/// saved, such as the compaction preview, lacks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NodeRowAnchor {
    block_id: BlockId,
    node_index: usize,
    row_anchor: TranscriptRowAnchor,
}

/// Where a block motion starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TranscriptNavigationOrigin {
    /// The display position of the cursor.
    Position(DocPosition),
    /// The text start of a block, where a pending reveal puts the cursor.
    BlockText(TranscriptSemanticAnchor),
}

// Durable origin for semantic transcript navigation. Search/reveal intents set this
// to the target block; normal viewport projection falls back to the top visible
// content anchor; far-seek gaps clear it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TranscriptSemanticAnchor {
    pub(crate) record_index: usize,
    pub(crate) block_id: BlockId,
    pub(crate) row_offset: RowIndex,
}

impl From<TranscriptContentAnchor> for TranscriptSemanticAnchor {
    fn from(anchor: TranscriptContentAnchor) -> Self {
        Self {
            record_index: anchor.record_index,
            block_id: anchor.block_id,
            row_offset: anchor.block_row_offset,
        }
    }
}

impl From<TranscriptNodeAnchor> for TranscriptSemanticAnchor {
    fn from(anchor: TranscriptNodeAnchor) -> Self {
        Self {
            record_index: anchor.record_index,
            block_id: anchor.block_id,
            row_offset: anchor.row_anchor.row_offset,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TranscriptScrollAnchor {
    Tail,
    Content(TranscriptContentAnchor),
    EstimatedRow(RowIndex),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TranscriptViewportMode {
    Tail,
    Anchored,
    FarSeek,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TranscriptLocalScroll {
    pub(crate) base_scroll: RowIndex,
    pub(crate) next_scroll: RowIndex,
    pub(crate) rows: isize,
    pub(crate) cursor_row: RowIndex,
    pub(crate) cursor_screen_row: u16,
}

fn signed_row_delta(before: RowIndex, after: RowIndex) -> isize {
    if after >= before {
        after.saturating_sub(before).min(isize::MAX as RowIndex) as isize
    } else {
        -(before.saturating_sub(after).min(isize::MAX as RowIndex) as isize)
    }
}

fn transcript_screen_row_or_edge(row: RowIndex, scroll_top: RowIndex, viewport_rows: u16) -> u16 {
    let rel = row.checked_sub(scroll_top);
    rel.and_then(|rel| (rel < RowIndex::from(viewport_rows)).then_some(rel as u16))
        .unwrap_or_else(|| {
            if row < scroll_top {
                0
            } else {
                viewport_rows.saturating_sub(1)
            }
        })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TranscriptProjectionRestore {
    pub(crate) cursor_screen_row: Option<u16>,
    pub(crate) cursor_document_position: Option<DocPosition>,
}

impl TranscriptProjectionRestore {
    pub(crate) fn merge(&mut self, other: Self) {
        if other.cursor_screen_row.is_some() {
            self.cursor_screen_row = other.cursor_screen_row;
        }
        if other.cursor_document_position.is_some() {
            self.cursor_document_position = other.cursor_document_position;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TranscriptProjectionHint {
    SearchProjectedRow {
        width: u16,
        anchor: TranscriptSearchAnchor,
        start_byte_col: usize,
        row: RowIndex,
        prefer_projected_row: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingTranscriptProjection {
    intent: TranscriptScrollIntent,
    restore: TranscriptProjectionRestore,
    local_scroll_top: Option<RowIndex>,
    hint: Option<TranscriptProjectionHint>,
    active_record_range_before: Option<TranscriptRecordTraceRange>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TranscriptExactViewport {
    tape: smelt_view::transcript_buf::ExactRowTapeHandle,
    width: u16,
    row_offset: RowIndex,
    global_total_rows: RowIndex,
    active_record_range: Option<(usize, usize)>,
    /// The extent the rows around the window were counted with. A new one
    /// moves them, and may move the window.
    extent_generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TranscriptResolvedViewportAnchor {
    top: TranscriptScrollAnchor,
    offset_rows: isize,
    scroll_top: RowIndex,
}

/// Node anchors of the rows the last frame presented, by their row in that
/// frame. Window scroll and cursor rows keep that frame's numbering until the
/// next one, even after the layout behind it is invalidated or re-estimated.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct TranscriptPresentedRows {
    first_row: RowIndex,
    /// Row of the first loaded row, which the projection numbers from zero.
    row_offset: RowIndex,
    anchors: Vec<Option<TranscriptRowAnchor>>,
}

impl TranscriptPresentedRows {
    fn anchor_at(&self, row: RowIndex) -> Option<TranscriptRowAnchor> {
        let index = usize::try_from(row.checked_sub(self.first_row)?).ok()?;
        self.anchors.get(index).copied().flatten()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TranscriptViewportState {
    resolved_anchor: Option<TranscriptResolvedViewportAnchor>,
    /// First content row at or after the viewport top.
    navigation_anchor: Option<TranscriptSemanticAnchor>,
    mode: TranscriptViewportMode,
    pending_projection: Option<PendingTranscriptProjection>,
    exact_viewport: Option<TranscriptExactViewport>,
    presented_rows: TranscriptPresentedRows,
    needs_tail_repin: bool,
}

impl Default for TranscriptViewportState {
    fn default() -> Self {
        Self {
            resolved_anchor: None,
            navigation_anchor: None,
            mode: TranscriptViewportMode::Tail,
            pending_projection: None,
            exact_viewport: None,
            presented_rows: TranscriptPresentedRows::default(),
            needs_tail_repin: false,
        }
    }
}

struct TranscriptViewportIntent {
    intent: TranscriptScrollIntent,
    hint: Option<TranscriptProjectionHint>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct TranscriptViewportProjectionInput {
    pub(crate) fallback_scroll_top: RowIndex,
    pub(crate) follow_tail: bool,
    pub(crate) width_changed: bool,
    pub(crate) previous_width: Option<u16>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TranscriptSearchAnchor {
    Content(TranscriptNodeAnchor),
    EstimatedRow(RowIndex),
}

impl TranscriptSearchAnchor {
    pub(crate) fn block_id(self) -> Option<BlockId> {
        match self {
            Self::Content(anchor) => Some(anchor.block_id),
            Self::EstimatedRow(_) => None,
        }
    }

    pub(crate) fn position_key(self, byte_col: usize) -> TranscriptSearchPositionKey {
        match self {
            Self::Content(anchor) => TranscriptSearchPositionKey {
                kind: 0,
                major: anchor.record_index as u64,
                node_index: anchor.node_index as u64,
                row_offset: anchor.row_anchor.row_offset,
                byte_col,
            },
            Self::EstimatedRow(row) => TranscriptSearchPositionKey {
                kind: 1,
                major: row,
                node_index: 0,
                row_offset: 0,
                byte_col,
            },
        }
    }

    fn same_position(self, other: Self) -> bool {
        match (self, other) {
            (Self::Content(left), Self::Content(right)) => left == right,
            (Self::EstimatedRow(left), Self::EstimatedRow(right)) => left == right,
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct TranscriptSearchPositionKey {
    kind: u8,
    major: u64,
    node_index: u64,
    row_offset: RowIndex,
    byte_col: usize,
}

impl TranscriptSearchPositionKey {
    pub(crate) fn min() -> Self {
        Self {
            kind: u8::MIN,
            major: u64::MIN,
            node_index: u64::MIN,
            row_offset: RowIndex::MIN,
            byte_col: usize::MIN,
        }
    }

    pub(crate) fn max() -> Self {
        Self {
            kind: u8::MAX,
            major: u64::MAX,
            node_index: u64::MAX,
            row_offset: RowIndex::MAX,
            byte_col: usize::MAX,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TranscriptSearchBound {
    key: TranscriptSearchPositionKey,
    inclusive: bool,
}

impl TranscriptSearchBound {
    pub(crate) fn inclusive(key: TranscriptSearchPositionKey) -> Self {
        Self {
            key,
            inclusive: true,
        }
    }

    pub(crate) fn before(key: TranscriptSearchPositionKey) -> Self {
        Self {
            key,
            inclusive: false,
        }
    }

    pub(crate) fn contains_forward(self, key: TranscriptSearchPositionKey) -> bool {
        if self.inclusive {
            key >= self.key
        } else {
            key > self.key
        }
    }

    pub(crate) fn contains_backward(self, key: TranscriptSearchPositionKey) -> bool {
        if self.inclusive {
            key <= self.key
        } else {
            key < self.key
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TranscriptSearchMatch {
    pub(crate) range: DocRange,
    pub(crate) anchor: TranscriptSearchAnchor,
    match_ordinal: usize,
}

impl TranscriptSearchMatch {
    pub(crate) fn new(
        range: DocRange,
        anchor: TranscriptSearchAnchor,
        match_ordinal: usize,
    ) -> Self {
        Self {
            range,
            anchor,
            match_ordinal,
        }
    }

    pub(crate) fn start_byte_col(&self) -> usize {
        self.range.start.byte_col
    }

    pub(crate) fn end_byte_col(&self) -> usize {
        self.range.end.byte_col
    }

    pub(crate) fn start_key(&self) -> TranscriptSearchPositionKey {
        self.anchor.position_key(self.start_byte_col())
    }

    pub(crate) fn end_key(&self) -> TranscriptSearchPositionKey {
        self.anchor.position_key(self.end_byte_col())
    }

    pub(crate) fn sort_key(&self) -> (TranscriptSearchPositionKey, usize) {
        (self.start_key(), self.end_byte_col())
    }

    pub(crate) fn same_position(&self, other: &Self) -> bool {
        self.anchor.same_position(other.anchor)
            && self.start_byte_col() == other.start_byte_col()
            && self.end_byte_col() == other.end_byte_col()
    }
}

pub(crate) struct AppliedTranscriptViewport {
    pub(crate) materialized_rows: crate::smelt_edit::MaterializedRows,
    #[cfg(test)]
    pub(crate) top_anchor: Option<TranscriptTraceAnchor>,
    pub(crate) scroll_state: VerticalScroll,
    pub(crate) cursor_range: Option<DocRange>,
}

impl AppliedTranscriptViewport {
    pub(crate) fn has_exact_backing(&self, viewport_rows: u16) -> bool {
        self.materialized_rows
            .covers_viewport(self.materialized_rows.clamped_scroll, viewport_rows.max(1))
    }
}

#[derive(Clone, Copy, Debug)]
struct TranscriptIntentBehavior {
    viewport_mode: TranscriptViewportMode,
    repin_at_semantic_tail: bool,
}

#[derive(Clone, Copy, Debug)]
enum TranscriptCursorTarget {
    Search {
        anchor: TranscriptSearchAnchor,
        start_byte_col: usize,
        end_byte_col: usize,
    },
    ResolvedPosition {
        row: RowIndex,
        byte_col: usize,
    },
    /// A position in a block, resolved against the final projection rows.
    BlockPosition {
        row_anchor: TranscriptRowAnchor,
        planned_row: RowIndex,
        byte_col: usize,
    },
}

enum TranscriptMaterializationPlan {
    ExactRowTape(smelt_view::transcript_buf::ExactRowTapeProjection),
    Loaded(smelt_view::transcript_buf::ProjectionPlan),
}

fn inert_sparse_gap_rows(count: RowIndex) -> Vec<DisplayRow> {
    (0..count)
        .map(|_| {
            // Rows of records not loaded yet: each one ends any scan that
            // stays inside a block.
            DisplayRow::new(String::new(), Vec::new())
                .with_break_before(crate::smelt_edit::RowBreak::Hard)
                .with_block_start(true)
        })
        .collect()
}

pub(crate) struct TranscriptProjectionPlan {
    materialization: TranscriptMaterializationPlan,
    row_offset: RowIndex,
    total_rows: RowIndex,
    planned_loaded_rows: RowIndex,
    requested_scroll: Option<RowIndex>,
    repin_at_semantic_tail: bool,
    cursor_target: Option<TranscriptCursorTarget>,
    scroll_anchor: TranscriptScrollAnchor,
    width: u16,
    viewport_rows: u16,
    trace_frame: Option<TranscriptScrollTraceFrameStart>,
    trace_started_at: Option<Instant>,
}

/// Why a projection waits for a record window load.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TranscriptProjectionPending {
    CommandTarget,
    LocalDelta,
    PreserveViewport,
    TailRecordWindow,
    FarSeek,
}

#[derive(Clone, Copy, Debug)]
struct TranscriptSemanticFarSeek {
    scroll_top: RowIndex,
    row_anchor: TranscriptRowAnchor,
}

enum TranscriptFarSeekResolution {
    Resolved(TranscriptSemanticFarSeek),
    /// The target record window is still loading; committing now would
    /// project the previously loaded window instead of the requested row.
    Loading,
    Unresolved,
}

#[derive(Clone, Copy, Debug)]
struct TranscriptProjectionOptions {
    repin_at_semantic_tail: bool,
}

struct TranscriptScrollTraceFinishContext {
    width: u16,
    row_offset: RowIndex,
    viewport_rows: u16,
    trace_frame: Option<TranscriptScrollTraceFrameStart>,
    trace_started_at: Option<Instant>,
}

impl TranscriptDocument {
    pub(crate) fn new() -> Self {
        Self::from_transcript(Transcript::new())
    }

    pub(crate) fn next_refresh_at(&self) -> Option<std::time::Instant> {
        self.content.projection.next_refresh_at()
    }

    pub(crate) fn from_transcript(transcript: Transcript) -> Self {
        Self::from_loaded_transcript(LoadedTranscript::full(transcript))
    }

    pub(crate) fn from_loaded_transcript(loaded: LoadedTranscript) -> Self {
        Self::from_loaded_transcript_with_store(loaded, true)
    }

    pub(crate) fn from_deferred_loaded_transcript(loaded: LoadedTranscript) -> Self {
        Self::from_loaded_transcript_with_store(loaded, false)
    }

    fn from_loaded_transcript_with_store(mut loaded: LoadedTranscript, open_store: bool) -> Self {
        if let Some(window) = loaded.record_window.take() {
            record_record_window_metrics(&window);
            loaded.transcript.history = BlockHistory::from_record_window(
                window.total_count,
                window.start.get(),
                window.records,
                window.above,
            );
        }
        let mut store_cache = TranscriptStoreCache::default();
        if let (Some(address), Some(store)) =
            (loaded.store_address.clone(), loaded.retained_store.take())
        {
            store_cache.store = Some((address, store));
        } else if open_store {
            store_cache.store_for_session(loaded.store_address.as_ref());
        }
        let mut document = Self {
            load_context_id: next_transcript_load_context_id(),
            record_epoch: 0,
            content: TranscriptContentState {
                transcript: loaded.transcript,
                projection: smelt_view::transcript_buf::TranscriptProjection::new(),
                compaction_preview_id: None,
            },
            records: TranscriptRecordState {
                store_address: loaded.store_address,
                ..TranscriptRecordState::default()
            },
            store_cache,
            extent: TranscriptExtent::default(),
            window_rows: None,
            presentation_seen: 0,
            viewport: TranscriptViewportRuntime::default(),
            memory_budget: TranscriptMemoryBudget::default(),
            memory_budget_fixed: false,
        };
        document
            .content
            .projection
            .set_memory_budget(document.memory_budget.rendered_rows);
        document
    }

    pub(crate) fn replace_transcript(&mut self, transcript: Transcript) {
        let store_address = self.records.store_address.clone();
        self.replace_loaded_transcript(LoadedTranscript::full(transcript));
        if let Some(store_address) = store_address {
            self.set_store_address(Some(store_address));
            self.open_store();
        }
    }

    pub(crate) fn replace_loaded_transcript(&mut self, loaded: LoadedTranscript) {
        let inline_options = self.content.projection.inline_options().clone();
        let scroll_trace = self.viewport.trace.take();
        let memory_budget = self.memory_budget;
        let memory_budget_fixed = self.memory_budget_fixed;
        let record_epoch = self.record_epoch.wrapping_add(1);
        *self = Self::from_loaded_transcript(loaded);
        self.record_epoch = record_epoch;
        self.viewport.trace = scroll_trace;
        self.set_inline_options(inline_options);
        self.apply_memory_budget(memory_budget);
        self.memory_budget_fixed = memory_budget_fixed;
    }

    /// Installs `loaded`, the records before a rewind point, in place of a
    /// transcript whose store holds more records. The next save drops them.
    pub(crate) fn install_rewind_prefix(&mut self, loaded: LoadedTranscript) {
        let stored = self.history().captured_record_count();
        self.replace_loaded_transcript(loaded);
        self.history_mut().truncate_stored_records(stored);
    }

    /// Changes whenever the history is replaced. Record captures of an older
    /// history do not apply to the current one.
    pub(crate) fn record_epoch(&self) -> u64 {
        self.record_epoch
    }

    /// Every record capture of the current history through `generation` is
    /// durable: blocks outside the window that no longer change leave memory,
    /// a session's first durable save makes its store readable, and the
    /// extent forgets what it estimated from the records written before.
    pub(crate) fn acknowledge_records(&mut self, epoch: u64, generation: u64) {
        if epoch != self.record_epoch {
            return;
        }
        self.open_store();
        if let Some(first_written) = self
            .content
            .transcript
            .history
            .acknowledge_records(generation)
        {
            self.extent.invalidate_from(first_written);
        }
        self.evict_offstage_blocks();
    }

    /// The record captures of the current history that are not durable were
    /// dropped. The next capture writes them again.
    pub(crate) fn fail_records(&mut self, epoch: u64) {
        if epoch == self.record_epoch {
            self.content.transcript.history.fail_records();
        }
    }

    /// Drops the durable, finished blocks outside the window, keeping the
    /// records a window load in flight reads.
    fn evict_offstage_blocks(&mut self) {
        let keep = self
            .records
            .loads
            .pending()
            .map_or(0..0, |load| load.range.start.get()..load.range.end.get());
        self.content.transcript.history.evict_outside_window(keep);
    }

    /// Pins the cache budgets, so viewport changes no longer resize them.
    #[cfg(test)]
    pub(crate) fn set_memory_budget(&mut self, budget: TranscriptMemoryBudget) {
        self.memory_budget_fixed = true;
        self.apply_memory_budget(budget);
    }

    fn fit_memory_budget_to_viewport(&mut self, width: u16, rows: u16) {
        self.viewport.size = Some((width, rows));
        let budget = TranscriptMemoryBudget::for_viewport(width, rows);
        if !self.memory_budget_fixed && budget != self.memory_budget {
            self.apply_memory_budget(budget);
        }
    }

    fn apply_memory_budget(&mut self, budget: TranscriptMemoryBudget) {
        self.memory_budget = budget;
        self.content
            .projection
            .set_memory_budget(budget.rendered_rows);
    }

    fn invalidate_window_loads(&mut self) {
        self.load_context_id = next_transcript_load_context_id();
        self.records.loads = TranscriptWindowQueue::default();
        self.records.failed_load = None;
        self.records.tail_within_bounds = None;
    }

    pub(crate) fn set_store_address(&mut self, store_address: Option<TranscriptStoreAddress>) {
        if self.records.store_address != store_address {
            self.invalidate_window_loads();
            self.records.store_address = store_address;
            self.store_cache = TranscriptStoreCache::default();
        }
    }

    /// Opens the session's store once it holds records. A session that has not
    /// saved yet has no store to read. Rows the extent estimated without it
    /// give way to the store's.
    fn open_store(&mut self) {
        let Some(address) = self.records.store_address.as_ref() else {
            return;
        };
        let was_open = self.store_cache.cached_store_for_session(address).is_some();
        let is_open = self.store_cache.store_for_session(Some(address)).is_some();
        if is_open && !was_open {
            self.extent.forget_estimates();
            self.records.tail_within_bounds = None;
        }
    }

    pub(crate) fn store_address(&self) -> Option<&TranscriptStoreAddress> {
        self.records.store_address.as_ref()
    }

    /// Whether the window may hold only some records: a store holds them, or
    /// the window was loaded without the records around it.
    fn store_backed(&self) -> bool {
        let history = &self.content.transcript.history;
        self.records.store_address.is_some()
            || history.window_start() > 0
            || history.window_end() < history.record_count()
    }

    /// Records of the transcript, when a store holds them.
    fn total_count(&self) -> Option<usize> {
        self.store_backed()
            .then(|| self.content.transcript.history.record_count())
    }

    /// The records the window shows, when a store holds them.
    fn active_range(&self) -> Option<Range<smelt_store::TranscriptRecordOffset>> {
        let history = &self.content.transcript.history;
        self.store_backed().then(|| {
            smelt_store::TranscriptRecordOffset::new(history.window_start())
                ..smelt_store::TranscriptRecordOffset::new(history.window_end())
        })
    }

    /// Whether the window reaches the last record.
    fn projection_covers_persisted_tail(&self) -> bool {
        self.content.transcript.history.window_at_end()
    }

    pub(super) fn load_context_id(&self) -> u64 {
        self.load_context_id
    }

    #[cfg(test)]
    pub(crate) fn invalidate_layout_for_test(&mut self) {
        self.content.projection.invalidate_source_sequence();
    }

    pub(super) fn window_load_is_pending(&self) -> bool {
        self.records.loads.is_pending()
    }

    pub(super) fn take_pending_window_request(&mut self) -> Option<TranscriptWindowRequest> {
        let total_count = self.content.transcript.history.record_count();
        self.records.loads.take_request(
            self.load_context_id,
            self.records.store_address.as_ref(),
            total_count,
        )
    }

    pub(super) fn take_pending_window_request_for_preview(
        &mut self,
    ) -> Option<TranscriptWindowRequest> {
        self.records.loads.redispatch();
        self.take_pending_window_request()
    }

    #[cfg(test)]
    pub(crate) fn service_pending_window_load_for_test(&mut self) -> bool {
        let Some(request) = self.take_pending_window_request() else {
            return false;
        };
        let result = super::transcript_record_loader::execute_window_request_for_test(request);
        self.install_window_load(result);
        true
    }

    /// Installs a landed window load. Returns whether the window changed.
    pub(super) fn install_window_load(&mut self, result: TranscriptWindowLoadResult) -> bool {
        // A new store or a reset queue moves the load context.
        if result.context_id != self.load_context_id || !self.records.loads.awaits(&result) {
            return false;
        }
        let _perf = smelt_perf::perf::begin("transcript:record_window:install");
        self.records.loads.complete(&result);
        self.records.window_loads = self.records.window_loads.saturating_add(1);
        self.records.window_load_duration_us = self
            .records
            .window_load_duration_us
            .saturating_add(result.duration_us);
        let Some(window) = result.window else {
            self.records.failed_load = Some(result.load.range);
            smelt_perf::perf::record_value("transcript:record_window:load_failures", 1);
            return false;
        };
        // Records that moved since the load was asked for are not where the
        // load read them.
        if self.content.transcript.history.stored_layout() != Some(result.load.layout) {
            return false;
        }
        record_record_window_metrics(&window);
        // The store may lack records still resident, such as a block that is
        // not saved yet: the requested range takes them from memory.
        let range = result.load.range;
        self.install_window(
            range.start.get()..range.end.get(),
            window.records,
            window.above,
        );
        true
    }

    /// Makes the records of `range` the window, from the resident blocks and
    /// `records`, read for the records from `range.start` on.
    fn install_window(
        &mut self,
        range: Range<usize>,
        records: Vec<TranscriptBlockRecordWithId>,
        above: Option<TranscriptBlockRecordWithId>,
    ) {
        if let Some(width) = self.window_rows.as_ref().map(|rows| rows.key.0) {
            self.sync_row_hints(width);
        }
        let history = &mut self.content.transcript.history;
        history.install_window(range, records, above);
        self.evict_offstage_blocks();
        self.content.projection.invalidate_source_sequence();
    }

    pub(crate) fn retry_failed_window_loads(&mut self) {
        self.records.failed_load = None;
    }

    pub(crate) fn promote_last_reasoning_summary(&mut self) -> Option<ReasoningSummarySnapshot> {
        let id = self.history().last_transcript_block_id()?;
        match self.history().block(id) {
            Some(Block::Thinking {
                title,
                summary_titles,
                content,
                kind: protocol::ReasoningKind::Summary,
            }) => Some(ReasoningSummarySnapshot {
                id,
                title: title.clone(),
                summary_titles: summary_titles.clone(),
                content: content.snapshot(),
            }),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn memory_snapshot(&self) -> TranscriptMemorySnapshot {
        let history = &self.content.transcript.history;
        let render = self.content.projection.memory_snapshot();
        TranscriptMemorySnapshot {
            resident_blocks: history.window().len() + history.offstage_block_count(),
            offstage_blocks: history.offstage_block_count(),
            window_records: history.window_end() - history.window_start(),
            resident_bytes: history.resident_retained_bytes(),
            record_window_budget_bytes: self.memory_budget.record_window,
            rendered_budget_bytes: self.memory_budget.rendered_rows,
            layout_bytes: render.layout_bytes,
            height_index_bytes: render.height_index_bytes,
            height_index_cache_bytes: render.height_index_cache_bytes,
            visible_rows_bytes: render.visible_rows_bytes,
            full_rows_bytes: render.full_rows_bytes,
            pinned_rendered_bytes: render
                .pinned_layout_bytes
                .saturating_add(render.height_index_bytes)
                .saturating_add(render.visible_rows_bytes),
            rendered_oversize_debt_bytes: render.oversize_debt_bytes,
            window_loads: self.records.window_loads,
            window_load_duration_us: self.records.window_load_duration_us,
        }
    }

    #[cfg(test)]
    pub(crate) fn load_record_window(
        &mut self,
        range: smelt_store::TranscriptRecordRange,
    ) -> Option<LoadedRecordWindow> {
        let total_count = self.total_count()?;
        let slice = self.store_cache.read_record_slice(
            self.records.store_address.as_ref(),
            range,
            total_count,
        )?;
        LoadedRecordWindow::from_slice(slice)
    }

    /// Every loaded row, measured exactly first.
    #[cfg(test)]
    pub(crate) fn copy_everything_for_test(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        theme: &Theme,
    ) -> String {
        let history = &mut self.content.transcript.history;
        self.content
            .projection
            .measure_all_nodes(lua, history, width);
        let rows = self
            .content
            .projection
            .estimated_total_rows(lua, history, width);
        let range = crate::smelt_edit::DocRange {
            start: crate::smelt_edit::DocPosition {
                row: 0,
                byte_col: 0,
            },
            end: crate::smelt_edit::DocPosition {
                row: rows.saturating_sub(1),
                byte_col: usize::MAX,
            },
        };
        self.content
            .projection
            .copy_range(
                lua,
                history,
                width,
                theme,
                range,
                crate::smelt_edit::BlockMarkdown::default(),
            )
            .clipboard
    }

    #[cfg(test)]
    pub(crate) fn merge_record_window(&mut self, window: LoadedRecordWindow) -> bool {
        if self.active_range() == Some(window.range()) {
            return false;
        }
        self.install_window(
            window.start.get()..window.end().get(),
            window.records,
            window.above,
        );
        true
    }

    pub(crate) fn scroll_trace_enabled(&self) -> bool {
        self.viewport.trace.is_some()
    }

    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn set_scroll_trace_enabled(&mut self, enabled: bool) {
        match (enabled, self.viewport.trace.is_some()) {
            (true, false) => self.viewport.trace = Some(TranscriptScrollTrace::default()),
            (false, true) => self.viewport.trace = None,
            _ => {}
        }
    }

    #[cfg(test)]
    pub(crate) fn set_scroll_trace_timings_enabled(&mut self, enabled: bool) {
        self.viewport.trace = Some(TranscriptScrollTrace::with_timings(enabled));
    }

    pub(crate) fn record_scroll_trace_event(
        &mut self,
        kind: impl Into<String>,
        data: serde_json::Value,
    ) {
        if let Some(trace) = self.viewport.trace.as_mut() {
            trace.record_interaction(kind, data);
        }
    }

    #[cfg(test)]
    pub(crate) fn take_scroll_trace_interaction_events(
        &mut self,
    ) -> Vec<TranscriptInteractionTraceEvent> {
        self.viewport
            .trace
            .as_mut()
            .map(TranscriptScrollTrace::take_interaction_events)
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(crate) fn scroll_trace_interaction_events(&self) -> &[TranscriptInteractionTraceEvent] {
        self.viewport
            .trace
            .as_ref()
            .map(TranscriptScrollTrace::interaction_events)
            .unwrap_or(&[])
    }

    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn take_scroll_trace_frames(&mut self) -> Vec<TranscriptScrollTraceFrame> {
        self.viewport
            .trace
            .as_mut()
            .map(TranscriptScrollTrace::take_frames)
            .unwrap_or_default()
    }

    pub(crate) fn last_traced_resolved_scroll_top(&self) -> Option<RowIndex> {
        self.viewport
            .trace
            .as_ref()
            .and_then(TranscriptScrollTrace::last_resolved_scroll_top)
    }

    pub(crate) fn scroll_trace_has_pending_input(&self) -> bool {
        self.viewport
            .trace
            .as_ref()
            .is_some_and(TranscriptScrollTrace::has_pending_input)
    }

    pub(crate) fn set_next_scroll_trace_input(&mut self, input: TranscriptScrollTraceRenderInput) {
        if let Some(trace) = self.viewport.trace.as_mut() {
            trace.set_pending_input(input);
        }
    }

    pub(crate) fn set_pending_scroll_intent(&mut self, intent: TranscriptScrollIntent) {
        self.set_pending_projection_with_hint(
            intent,
            TranscriptProjectionRestore::default(),
            None,
            None,
        );
    }

    fn clear_pending_projection(&mut self) {
        self.viewport.state.pending_projection = None;
    }

    pub(crate) fn set_pending_projection_with_hint(
        &mut self,
        intent: TranscriptScrollIntent,
        restore: TranscriptProjectionRestore,
        local_scroll_top: Option<RowIndex>,
        hint: Option<TranscriptProjectionHint>,
    ) -> TranscriptScrollIntent {
        let active_record_range_before = Self::trace_record_range(self.active_range());
        let previous = self.viewport.state.pending_projection.take();
        let mut next_restore = restore;
        let (intent, local_scroll_top, hint, active_record_range_before) = match (previous, intent)
        {
            (
                Some(PendingTranscriptProjection {
                    intent: TranscriptScrollIntent::UserDelta { rows: pending },
                    restore: mut pending_restore,
                    local_scroll_top: pending_local_scroll_top,
                    active_record_range_before,
                    ..
                }),
                TranscriptScrollIntent::UserDelta { rows },
            ) => {
                pending_restore.merge(next_restore);
                next_restore = pending_restore;
                let local_scroll_top = local_scroll_top.or_else(|| {
                    pending_local_scroll_top.map(|scroll_top| add_signed_row(scroll_top, rows))
                });
                (
                    TranscriptScrollIntent::UserDelta {
                        rows: pending.saturating_add(rows),
                    },
                    local_scroll_top,
                    None,
                    active_record_range_before,
                )
            }
            (
                Some(PendingTranscriptProjection {
                    intent: superseded,
                    restore: mut pending_restore,
                    local_scroll_top: pending_local_scroll_top,
                    active_record_range_before,
                    ..
                }),
                intent @ TranscriptScrollIntent::UserDelta { rows },
            ) => {
                if matches!(
                    superseded,
                    TranscriptScrollIntent::ScrollbarFraction { .. }
                        | TranscriptScrollIntent::ApproximateRowSeek(_)
                ) {
                    self.records.loads.cancel();
                }
                pending_restore.merge(next_restore);
                next_restore = pending_restore;
                let local_scroll_top = local_scroll_top.or_else(|| {
                    pending_local_scroll_top.map(|scroll_top| add_signed_row(scroll_top, rows))
                });
                (intent, local_scroll_top, None, active_record_range_before)
            }
            (_, intent @ TranscriptScrollIntent::UserDelta { .. }) => {
                (intent, local_scroll_top, None, active_record_range_before)
            }
            (_, intent) => (intent, local_scroll_top, hint, active_record_range_before),
        };
        match intent {
            TranscriptScrollIntent::Tail => {
                self.viewport.state.needs_tail_repin = false;
            }
            TranscriptScrollIntent::UserDelta { rows } if rows < 0 => {
                self.viewport.state.needs_tail_repin = true;
            }
            TranscriptScrollIntent::PageDelta { pages } if pages < 0 => {
                self.viewport.state.needs_tail_repin = true;
            }
            TranscriptScrollIntent::SearchJump { .. }
            | TranscriptScrollIntent::RevealBlock { .. }
            | TranscriptScrollIntent::RevealFirstRecord { .. }
            | TranscriptScrollIntent::ExactContentAnchor(_)
            | TranscriptScrollIntent::RevealPosition { .. }
            | TranscriptScrollIntent::ScrollbarFraction { .. }
            | TranscriptScrollIntent::ApproximateRowSeek(_)
                if !intent.is_explicit_tail_intent() =>
            {
                self.viewport.state.needs_tail_repin = true;
            }
            _ => {}
        }
        self.viewport.state.mode = Self::intent_behavior(&intent).viewport_mode;
        let stored_intent = intent.clone();
        self.viewport.state.pending_projection = Some(PendingTranscriptProjection {
            intent,
            restore: next_restore,
            local_scroll_top,
            hint,
            active_record_range_before,
        });
        stored_intent
    }

    /// Drops the pending projection: a search that is loading its target
    /// decides the next one.
    pub(crate) fn drop_pending_projection(&mut self) {
        self.clear_pending_projection();
        if let Some(trace) = self.viewport.trace.as_mut() {
            trace.clear_pending_input();
        }
    }

    pub(crate) fn local_command_scroll_top(&self, fallback: RowIndex) -> RowIndex {
        self.viewport
            .state
            .pending_projection
            .as_ref()
            .and_then(|pending| pending.local_scroll_top)
            .unwrap_or(fallback)
    }

    pub(crate) fn local_scroll_for_document_command(
        &self,
        command: DocumentCommand,
        viewport_rows: u16,
        fallback_scroll_top: RowIndex,
        cursor_row: RowIndex,
    ) -> Option<TranscriptLocalScroll> {
        let viewport_rows = viewport_rows.max(1);
        let base_scroll = self.local_command_scroll_top(fallback_scroll_top);
        let (cursor_row, next_scroll, cursor_screen_row) = match command {
            DocumentCommand::MoveRows(delta) => {
                let cursor_row = add_signed_row(cursor_row, delta);
                let next_scroll =
                    crate::smelt_edit::scroll_to_show(base_scroll, cursor_row, viewport_rows);
                (
                    cursor_row,
                    next_scroll,
                    transcript_screen_row_or_edge(cursor_row, next_scroll, viewport_rows),
                )
            }
            DocumentCommand::PageRows(pages) => {
                let cursor_row =
                    add_signed_row(cursor_row, (viewport_rows as isize).saturating_mul(pages));
                let next_scroll =
                    crate::smelt_edit::scroll_to_show(base_scroll, cursor_row, viewport_rows);
                (
                    cursor_row,
                    next_scroll,
                    transcript_screen_row_or_edge(cursor_row, next_scroll, viewport_rows),
                )
            }
            DocumentCommand::HalfPageRows(pages) => {
                let rows = (viewport_rows as isize / 2).max(1).saturating_mul(pages);
                let cursor_row = add_signed_row(cursor_row, rows);
                let next_scroll =
                    crate::smelt_edit::scroll_to_show(base_scroll, cursor_row, viewport_rows);
                (
                    cursor_row,
                    next_scroll,
                    transcript_screen_row_or_edge(cursor_row, next_scroll, viewport_rows),
                )
            }
            DocumentCommand::ScrollRows(rows) if rows != 0 => (
                cursor_row,
                add_signed_row(base_scroll, rows),
                transcript_screen_row_or_edge(cursor_row, base_scroll, viewport_rows),
            ),
            _ => return None,
        };
        Some(TranscriptLocalScroll {
            base_scroll,
            next_scroll,
            rows: signed_row_delta(base_scroll, next_scroll),
            cursor_row,
            cursor_screen_row,
        })
    }

    pub(crate) fn has_pending_local_scroll_top(&self) -> bool {
        self.viewport
            .state
            .pending_projection
            .as_ref()
            .and_then(|pending| pending.local_scroll_top)
            .is_some()
    }

    pub(crate) fn pending_cursor_row(&self) -> Option<RowIndex> {
        match &self.viewport.state.pending_projection.as_ref()?.intent {
            TranscriptScrollIntent::RevealPosition {
                cursor_position: Some(position),
                ..
            } => Some(position.row),
            _ => None,
        }
    }

    /// Whether a pending projection moves the view or cursor to a target
    /// that later input cannot build on until it resolves. Row deltas are
    /// not: further deltas add to them, so key-repeat bursts project once.
    pub(crate) fn has_pending_target_projection(&self) -> bool {
        self.viewport
            .state
            .pending_projection
            .as_ref()
            .is_some_and(|pending| {
                !matches!(
                    pending.intent,
                    TranscriptScrollIntent::UserDelta { .. }
                        | TranscriptScrollIntent::PageDelta { .. }
                )
            })
    }

    /// The block a pending reveal moves the cursor to, for navigation that
    /// starts before the reveal lands.
    pub(crate) fn pending_cursor_block(&self) -> Option<TranscriptSemanticAnchor> {
        match &self.viewport.state.pending_projection.as_ref()?.intent {
            TranscriptScrollIntent::RevealBlock {
                record_index,
                block_id,
                cursor: Some(_),
                ..
            } => Some(TranscriptSemanticAnchor {
                record_index: *record_index,
                block_id: *block_id,
                row_offset: 0,
            }),
            _ => None,
        }
    }

    pub(crate) fn has_pending_search_projection(&self) -> bool {
        self.viewport
            .state
            .pending_projection
            .as_ref()
            .is_some_and(|pending| {
                matches!(pending.intent, TranscriptScrollIntent::SearchJump { .. })
            })
    }

    fn exact_viewport_state(
        &self,
        lua: &LuaRuntime,
        width: u16,
        viewport_rows: u16,
    ) -> Option<(
        TranscriptExactViewport,
        smelt_view::transcript_buf::ExactRowTapeState,
    )> {
        let exact = self.viewport.state.exact_viewport?;
        let state = self.content.projection.exact_row_tape_state(
            lua,
            &self.content.transcript.history,
            exact.tape,
            width,
            viewport_rows,
        )?;
        Some((exact, state))
    }

    pub(crate) fn projected_view_is_current(
        &self,
        lua: &LuaRuntime,
        buf: &crate::smelt_edit::Buffer,
        width: u16,
        viewport_rows: u16,
        scroll_top: RowIndex,
        window_rows: Option<crate::smelt_edit::MaterializedRows>,
    ) -> bool {
        if self.viewport.state.pending_projection.is_some()
            || self.viewport.state.needs_tail_repin
            || self
                .next_refresh_at()
                .is_some_and(|deadline| deadline <= lua.transcript_instant_now())
        {
            return false;
        }
        let Some((exact, state)) = self.exact_viewport_state(lua, width, viewport_rows) else {
            return false;
        };
        if exact.active_record_range != self.active_record_range_key()
            || !self.extent_is_current(exact.extent_generation)
            || !self
                .content
                .projection
                .exact_row_tape_matches_buffer(exact.tape, buf)
        {
            return false;
        }

        let expected = crate::smelt_edit::MaterializedRows {
            clamped_scroll: state.rows.clamped_scroll.saturating_add(exact.row_offset),
            row_base: state.rows.row_base.saturating_add(exact.row_offset),
            total_rows: exact.global_total_rows,
            materialized_rows: state.rows.materialized_rows,
        };
        if scroll_top != expected.clamped_scroll {
            return false;
        }
        let viewport_end = expected
            .clamped_scroll
            .saturating_add(RowIndex::from(viewport_rows.max(1)))
            .min(expected.total_rows);
        let materialized_end = expected.row_base.saturating_add(expected.materialized_rows);
        if expected.row_base > expected.clamped_scroll || materialized_end < viewport_end {
            return false;
        }
        window_rows.map_or_else(
            || expected.row_base == 0 && expected.materialized_rows >= expected.total_rows,
            |rows| rows == expected,
        )
    }

    pub(crate) fn trace_retained_view_frame(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        viewport_rows: u16,
    ) {
        let Some((exact, state)) = self.exact_viewport_state(lua, width, viewport_rows) else {
            return;
        };
        let rows = crate::smelt_edit::MaterializedRows {
            clamped_scroll: state.rows.clamped_scroll.saturating_add(exact.row_offset),
            row_base: state.rows.row_base.saturating_add(exact.row_offset),
            total_rows: exact.global_total_rows,
            materialized_rows: state.rows.materialized_rows,
        };
        let Some((mut trace_frame, trace_started_at)) = self.start_scroll_trace_frame(
            width,
            smelt_view::transcript_buf::ScrollTarget::visible_row(rows.clamped_scroll),
            Some((exact.row_offset, exact.global_total_rows)),
        ) else {
            return;
        };
        trace_frame.retained = true;
        let mut trace_ctx = TranscriptScrollTraceFinishContext {
            width,
            row_offset: exact.row_offset,
            viewport_rows,
            trace_frame: Some(trace_frame),
            trace_started_at,
        };
        self.finish_scroll_trace_frame(lua, rows, &mut trace_ctx);
    }

    pub(crate) fn prime_local_scroll_base(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        viewport_rows: u16,
        scroll_top: RowIndex,
    ) {
        if matches!(
            self.viewport.state.resolved_anchor,
            Some(TranscriptResolvedViewportAnchor {
                top: TranscriptScrollAnchor::Content(_),
                scroll_top: anchored_scroll,
                ..
            }) if anchored_scroll == scroll_top
        ) {
            return;
        }
        let exact_viewport =
            self.exact_viewport_state(lua, width, viewport_rows)
                .filter(|(exact, state)| {
                    state.rows.clamped_scroll.saturating_add(exact.row_offset) == scroll_top
                });
        let Some((exact, _)) = exact_viewport else {
            self.viewport.state.exact_viewport = None;
            return;
        };
        self.capture_viewport_anchor_with_offset(
            lua,
            width,
            scroll_top,
            viewport_rows,
            exact.row_offset,
            TranscriptScrollAnchor::EstimatedRow(scroll_top),
        );
    }

    pub(crate) fn reanchor_retained_viewport(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        viewport_rows: u16,
        scroll_top: RowIndex,
    ) {
        let Some(mut exact) = self
            .viewport
            .state
            .exact_viewport
            .filter(|exact| exact.width == width)
        else {
            return;
        };
        let tape = scroll_top
            .checked_sub(exact.row_offset)
            .and_then(|local_scroll_top| {
                self.content.projection.retarget_exact_row_tape(
                    lua,
                    &self.content.transcript.history,
                    exact.tape,
                    width,
                    viewport_rows,
                    local_scroll_top,
                )
            });
        self.viewport.state.exact_viewport = tape.map(|tape| {
            exact.tape = tape;
            exact
        });
        self.capture_viewport_anchor_with_offset(
            lua,
            width,
            scroll_top,
            viewport_rows,
            exact.row_offset,
            TranscriptScrollAnchor::EstimatedRow(scroll_top),
        );
    }

    pub(crate) fn needs_tail_repin(&self) -> bool {
        self.viewport.state.needs_tail_repin
    }

    pub(crate) fn clear_pending_local_scroll_top(&mut self) {
        if let Some(pending) = self.viewport.state.pending_projection.as_mut() {
            pending.local_scroll_top = None;
        }
    }

    /// Where the scrollbar thumb belongs while a seek waits for its record window.
    pub(crate) fn pending_scrollbar_display_scroll_top(
        &self,
        total_rows: RowIndex,
        viewport_rows: u16,
    ) -> Option<RowIndex> {
        let pending = self.viewport.state.pending_projection.as_ref()?;
        match &pending.intent {
            TranscriptScrollIntent::ScrollbarFraction {
                numerator,
                denominator,
            } => Some(Self::scrollbar_fraction_scroll_top(
                *numerator,
                *denominator,
                total_rows,
                viewport_rows,
            )),
            TranscriptScrollIntent::ApproximateRowSeek(row) => Some(*row),
            _ => None,
        }
    }

    pub(crate) fn take_pending_projection_restore(&mut self) -> TranscriptProjectionRestore {
        self.viewport
            .state
            .pending_projection
            .take()
            .map(|pending| pending.restore)
            .unwrap_or_default()
    }

    fn intent_behavior(intent: &TranscriptScrollIntent) -> TranscriptIntentBehavior {
        let repin_at_semantic_tail = intent.may_repin_when_semantic_tail_reached();
        match intent {
            TranscriptScrollIntent::Tail => TranscriptIntentBehavior {
                viewport_mode: TranscriptViewportMode::Tail,
                repin_at_semantic_tail,
            },
            TranscriptScrollIntent::UserDelta { .. } | TranscriptScrollIntent::PageDelta { .. } => {
                TranscriptIntentBehavior {
                    viewport_mode: TranscriptViewportMode::Anchored,
                    repin_at_semantic_tail,
                }
            }
            TranscriptScrollIntent::ScrollbarFraction { .. } => TranscriptIntentBehavior {
                viewport_mode: TranscriptViewportMode::FarSeek,
                repin_at_semantic_tail,
            },
            TranscriptScrollIntent::ApproximateRowSeek(_) => TranscriptIntentBehavior {
                viewport_mode: TranscriptViewportMode::FarSeek,
                repin_at_semantic_tail,
            },
            TranscriptScrollIntent::PreserveViewport
            | TranscriptScrollIntent::ExactContentAnchor(_)
            | TranscriptScrollIntent::RevealPosition { .. }
            | TranscriptScrollIntent::SearchJump { .. }
            | TranscriptScrollIntent::RevealBlock { .. }
            | TranscriptScrollIntent::RevealFirstRecord { .. }
            | TranscriptScrollIntent::ResizeReflow { .. } => TranscriptIntentBehavior {
                viewport_mode: TranscriptViewportMode::Anchored,
                repin_at_semantic_tail,
            },
        }
    }

    fn trace_record_range(
        range: Option<Range<smelt_store::TranscriptRecordOffset>>,
    ) -> Option<TranscriptRecordTraceRange> {
        range
            .as_ref()
            .map(TranscriptRecordTraceRange::from_store_range)
    }

    fn trace_anchor(anchor: TranscriptScrollAnchor) -> TranscriptTraceAnchor {
        match anchor {
            TranscriptScrollAnchor::Tail => TranscriptTraceAnchor::Tail,
            TranscriptScrollAnchor::Content(anchor) => TranscriptTraceAnchor::Content {
                virtual_row: anchor.fallback_row,
                record_index: anchor.record_index,
                block_id: anchor.block_id,
                node_id: anchor.row_anchor.id,
                row_offset: anchor.row_anchor.row_offset,
            },
            TranscriptScrollAnchor::EstimatedRow(row) => TranscriptTraceAnchor::EstimatedRow(row),
        }
    }

    pub(crate) fn trace_anchor_at_row(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        row: RowIndex,
    ) -> TranscriptTraceAnchor {
        let row_offset = self.row_offset(width);
        let anchor = self
            .content_anchor_at_row_with_offset(
                lua,
                width,
                row,
                row_offset,
                TranscriptAnchorBias::Top,
            )
            .map(TranscriptScrollAnchor::Content)
            .unwrap_or(TranscriptScrollAnchor::EstimatedRow(row));
        Self::trace_anchor(anchor)
    }

    fn trace_projection_target(
        target: smelt_view::transcript_buf::ScrollTarget,
    ) -> TranscriptProjectionTargetTrace {
        match target {
            smelt_view::transcript_buf::ScrollTarget::Visible(
                smelt_view::transcript_buf::ScrollAnchor::Tail,
            ) => TranscriptProjectionTargetTrace::Tail,
            smelt_view::transcript_buf::ScrollTarget::Visible(
                smelt_view::transcript_buf::ScrollAnchor::ExactRow(row),
            ) => TranscriptProjectionTargetTrace::ExactRow(row),
            smelt_view::transcript_buf::ScrollTarget::Visible(
                smelt_view::transcript_buf::ScrollAnchor::StableRowDelta { row, delta, .. },
            ) => TranscriptProjectionTargetTrace::StableRowDelta { row, delta },
        }
    }

    fn start_scroll_trace_frame(
        &mut self,
        width: u16,
        projection_target: smelt_view::transcript_buf::ScrollTarget,
        exact_extent: Option<(RowIndex, RowIndex)>,
    ) -> Option<(TranscriptScrollTraceFrameStart, Option<Instant>)> {
        let projection_target = Self::trace_projection_target(projection_target);
        let (input, record_timings) = {
            let trace = self.viewport.trace.as_mut()?;
            (
                trace.take_pending_input_or_default(projection_target),
                trace.record_timings(),
            )
        };
        let viewport_anchor_before = self
            .viewport
            .state
            .resolved_anchor
            .map(|anchor| Self::trace_anchor(anchor.top));
        let active_record_range_before = Self::trace_record_range(self.active_range());
        let (prefix_estimate_before, suffix_estimate_before) = exact_extent
            .map(|(row_offset, total_rows)| (row_offset, total_rows.saturating_sub(row_offset)))
            .or_else(|| {
                self.viewport
                    .state
                    .exact_viewport
                    .filter(|exact| exact.width == width)
                    .map(|exact| {
                        (
                            exact.row_offset,
                            exact.global_total_rows.saturating_sub(exact.row_offset),
                        )
                    })
            })
            .unwrap_or_else(|| {
                let row_offset = self.row_offset(width);
                let total_rows = self.scrollbar_total_rows(width, 0);
                (row_offset, total_rows.saturating_sub(row_offset))
            });
        let exact_observation_count = self.extent.span_count();
        let started_at = record_timings.then(Instant::now);
        Some((
            TranscriptScrollTraceFrameStart {
                retained: false,
                input,
                viewport_anchor_before,
                projection_target,
                active_record_range_before,
                prefix_estimate_before,
                suffix_estimate_before,
                exact_observation_count,
            },
            started_at,
        ))
    }

    fn finish_scroll_trace_frame(
        &mut self,
        lua: &LuaRuntime,
        rows: crate::smelt_edit::MaterializedRows,
        ctx: &mut TranscriptScrollTraceFinishContext,
    ) {
        let Some(trace_frame) = ctx.trace_frame.take() else {
            return;
        };
        let viewport_rows = RowIndex::from(ctx.viewport_rows.max(1));
        let first_visible_content_anchor = self.trace_visible_content_anchor_at_row_with_offset(
            lua,
            ctx.width,
            rows.clamped_scroll,
            ctx.row_offset,
        );
        let last_visible_row = rows
            .clamped_scroll
            .saturating_add(viewport_rows.saturating_sub(1))
            .min(rows.total_rows.saturating_sub(1));
        let last_visible_content_anchor = self.trace_visible_content_anchor_at_row_with_offset(
            lua,
            ctx.width,
            last_visible_row,
            ctx.row_offset,
        );
        let active_record_range_after = Self::trace_record_range(self.active_range());
        let viewport_anchor_after = self
            .viewport
            .state
            .resolved_anchor
            .map(|anchor| Self::trace_anchor(anchor.top));
        let visible_record_or_block_ids = self.visible_block_ids_for_virtual_range(
            rows.clamped_scroll..rows.clamped_scroll.saturating_add(viewport_rows),
            ctx.row_offset,
        );
        let render_or_projection_ms = ctx.trace_started_at.take().map(|started| {
            let millis = started.elapsed().as_millis();
            millis.min(u128::from(u64::MAX)) as u64
        });
        let frame = trace_frame.finish(
            rows.clamped_scroll,
            viewport_anchor_after,
            active_record_range_after,
            rows.materialized_range(),
            !rows.covers_viewport(rows.clamped_scroll, ctx.viewport_rows.max(1)),
            first_visible_content_anchor,
            last_visible_content_anchor,
            visible_record_or_block_ids,
            render_or_projection_ms,
        );
        if let Some(trace) = self.viewport.trace.as_mut() {
            trace.push(frame);
        }
    }

    fn trace_visible_content_anchor_at_row_with_offset(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        row: RowIndex,
        row_offset: RowIndex,
    ) -> Option<TranscriptVisibleContentAnchor> {
        self.row_anchor_at_row_with_offset(lua, width, row, row_offset)
            .map(|anchor| TranscriptVisibleContentAnchor {
                virtual_row: row,
                node_id: anchor.id,
                row_offset: anchor.row_offset,
            })
    }

    fn visible_block_ids_for_virtual_range(
        &self,
        range: Range<RowIndex>,
        row_offset: RowIndex,
    ) -> Vec<BlockId> {
        self.content
            .projection
            .visible_block_layout()
            .filter_map(|(id, first_row, rows)| {
                let first_row = first_row.saturating_add(row_offset);
                let end = first_row.saturating_add(rows);
                (first_row < range.end && end > range.start).then_some(id)
            })
            .collect()
    }

    fn approximate_average_record_rows(&mut self, width: u16) -> RowIndex {
        let Some(total) = self.total_count().filter(|total| *total > 0) else {
            return 2;
        };
        (self.rows_before_record(width, total) / total as RowIndex).max(1)
    }

    fn active_record_range_key(&self) -> Option<(usize, usize)> {
        self.active_range()
            .map(|range| (range.start.get(), range.end.get()))
    }

    /// Hand the extent's rows for the active window to the projection, so its
    /// unmeasured nodes estimate exactly what the extent already knows.
    fn sync_row_hints(&mut self, width: u16) {
        self.refresh_window_rows(width);
        let Some(window) = self.window_rows.as_mut().filter(|window| !window.hinted) else {
            return;
        };
        window.hinted = true;
        let (_, start, end, _) = window.key;
        let history = &self.content.transcript.history;
        let hints = (start..end)
            .filter_map(|record| {
                Some((
                    history.block_at_record(record)?,
                    window.rows(record..record + 1),
                ))
            })
            .collect();
        self.content
            .projection
            .set_row_hints(&self.content.transcript.history, width, hints);
    }

    /// The extent, current with the records and the view state, and its
    /// store estimates at `width`.
    fn extent_at(&mut self, width: u16) -> (&mut TranscriptExtent, ExtentEstimates<'_>) {
        self.sync_extent();
        let estimates = ExtentEstimates {
            store: self
                .records
                .store_address
                .as_ref()
                .and_then(|address| self.store_cache.cached_store_for_session(address)),
            captured_records: self.history().captured_record_count(),
            width,
        };
        (&mut self.extent, estimates)
    }

    /// Whether the extent is still at `generation`, with no record moves or
    /// view changes it has not seen.
    fn extent_is_current(&self, generation: u64) -> bool {
        generation == self.extent.generation()
            && !self.history().records_moved_pending()
            && self.presentation_seen == self.content.projection.presentation_generation()
    }

    /// Brings the extent up to date: it forgets the rows of records that
    /// moved, and of nodes whose view state changed, since it last looked.
    fn sync_extent(&mut self) {
        if let Some(record) = self.content.transcript.history.take_records_moved_from() {
            self.extent.invalidate_from(record);
        }
        self.forget_view_changed_rows();
    }

    /// Forget the extent rows of the nodes whose view state changed since the
    /// extent last looked: they were laid out in the old state.
    fn forget_view_changed_rows(&mut self) {
        let projection = &self.content.projection;
        let generation = projection.presentation_generation();
        if generation == self.presentation_seen {
            return;
        }
        match projection.view_changed_blocks_since(self.presentation_seen) {
            Some(blocks) => {
                let history = &self.content.transcript.history;
                let records: Vec<usize> = blocks
                    .into_iter()
                    .filter_map(|id| history.record_index(id))
                    .collect();
                self.extent.forget_records(records);
            }
            None => self.extent.forget_layout(),
        }
        // The projection dropped the hints of the changed nodes too.
        if let Some(window) = self.window_rows.as_mut() {
            window.hinted = false;
        }
        self.presentation_seen = generation;
    }

    /// Computes the extent's rows for the active window at `width` unless
    /// they are current.
    fn refresh_window_rows(&mut self, width: u16) {
        let Some(active) = self.active_range() else {
            return;
        };
        let (start, end) = (active.start.get(), active.end.get());
        self.sync_extent();
        let key = (width, start, end, self.extent.revision());
        if self
            .window_rows
            .as_ref()
            .is_some_and(|rows| rows.key == key)
        {
            return;
        }
        let (extent, estimates) = self.extent_at(width);
        let rows = extent.record_rows(&estimates, start..end);
        let prefix = std::iter::once(0)
            .chain(rows.into_iter().scan(0, |sum: &mut RowIndex, rows| {
                *sum = sum.saturating_add(rows);
                Some(*sum)
            }))
            .collect();
        self.window_rows = Some(WindowRows {
            key,
            prefix,
            hinted: false,
        });
    }

    /// Rows above `record` in transcript coordinates.
    fn rows_before_record(&mut self, width: u16, record: usize) -> RowIndex {
        let (extent, estimates) = self.extent_at(width);
        extent.rows_before(&estimates, record)
    }

    /// The record at transcript row `row` and the row's offset inside it.
    fn record_at_row(&mut self, width: u16, row: RowIndex) -> Option<(usize, RowIndex)> {
        let total = self.total_count()?;
        let (extent, estimates) = self.extent_at(width);
        extent.record_at_row(&estimates, total, row)
    }

    /// Transcript row of the first loaded row.
    fn row_offset(&mut self, width: u16) -> RowIndex {
        match self.active_range() {
            Some(active) if self.total_count().is_some() => {
                let start = active.start.get();
                self.rows_before_record(width, start)
            }
            _ => 0,
        }
    }

    /// Feed what the projection laid out back into the extent so records keep
    /// their projected rows after they leave the loaded window.
    fn observe_projected_heights(&mut self) {
        let _perf = smelt_perf::perf::begin("transcript:observe_projected_heights");
        let (Some(total), Some(active)) = (self.total_count(), self.active_range()) else {
            return;
        };
        let (width, mut heights) = self.content.projection.node_heights();
        let (start, end) = (active.start.get(), active.end.get());
        // A window edge can cut a group unless it is also a transcript edge.
        if start != 0 {
            heights.next();
        }
        if end != total {
            heights.next_back();
        }
        let history = &self.content.transcript.history;
        let spans: Vec<_> = heights
            .filter_map(|(blocks, rows)| {
                let rows = rows?;
                let mut records = blocks.block_ids().map(|id| history.record_index(id));
                let first = records.next()??;
                let last = records.try_fold(first, |last, record| Some(last.max(record?)))?;
                (start <= first && last < end).then_some((first..last + 1, rows))
            })
            .collect();
        self.observe_spans(width, spans, start);
    }

    /// The active window's records and the transcript rows above and below it.
    fn rows_around_window(&mut self, width: u16) -> Option<(Range<usize>, RowIndex, RowIndex)> {
        let total = self.total_count()?;
        let active = self.active_range()?;
        let (start, end) = (active.start.get(), active.end.get());
        let before = self.rows_before_record(width, start);
        let after = self
            .rows_before_record(width, total)
            .saturating_sub(self.rows_before_record(width, end));
        Some((start..end, before, after))
    }

    /// A window that renders shorter than the viewport has its neighbors folded
    /// into its edge groups, so the unloaded records around it render nothing
    /// until they are loaded. Returns whether that changed the extent.
    fn observe_underfilled_window(&mut self, width: u16) -> bool {
        let Some((window, before, after)) = self.rows_around_window(width) else {
            return false;
        };
        if before == 0 && after == 0 {
            return false;
        }
        let total = self.total_count().unwrap_or(window.end);
        self.observe_spans(
            width,
            [(0..window.start, 0), (window.end..total, 0)],
            window.start,
        );
        true
    }

    fn observe_spans(
        &mut self,
        width: u16,
        spans: impl IntoIterator<Item = (Range<usize>, RowIndex)>,
        keep_near: usize,
    ) {
        let (renderer_generation, render_env_key) = self.content.projection.measured_renderer();
        let layout = ExtentLayoutKey {
            width,
            renderer_generation,
            render_env_key,
        };
        let (extent, estimates) = self.extent_at(width);
        extent.observe(&estimates, layout, spans, keep_near);
    }

    /// Scrollbar total: estimated rows around the loaded window plus its exact rows.
    fn scrollbar_total_rows(&mut self, width: u16, loaded_rows: RowIndex) -> RowIndex {
        if let Some((_, before, after)) = self.rows_around_window(width) {
            return before.saturating_add(loaded_rows).saturating_add(after);
        }
        match self.total_count() {
            Some(total) => self.rows_before_record(width, total),
            None => loaded_rows,
        }
    }

    fn exact_loaded_row_for_virtual_content_row(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        row: RowIndex,
    ) -> Option<RowIndex> {
        let row_offset = self.row_offset(width);
        self.exact_loaded_row_for_virtual_content_row_with_offset(lua, width, row, row_offset)
    }

    fn exact_loaded_row_for_virtual_content_row_with_offset(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        row: RowIndex,
        row_offset: RowIndex,
    ) -> Option<RowIndex> {
        let loaded_rows = self.content.projection.estimated_total_rows(
            lua,
            &mut self.content.transcript.history,
            width,
        );
        let loaded_end = row_offset.saturating_add(loaded_rows);
        (row_offset <= row && row < loaded_end).then_some(row.saturating_sub(row_offset))
    }

    fn offset_node_row(
        &mut self,
        width: u16,
        mut node: smelt_view::transcript_buf::TranscriptNodeRow,
    ) -> smelt_view::transcript_buf::TranscriptNodeRow {
        let offset = self.row_offset(width);
        node.first_row = node.first_row.saturating_add(offset);
        node
    }

    #[cfg(test)]
    pub(crate) fn extent_store_read_count_for_harness(&self) -> usize {
        self.store_cache
            .store
            .as_ref()
            .map_or(0, |(_, store)| store.extent_read_count())
    }

    #[cfg(all(test, feature = "transcript-bench"))]
    pub(crate) fn retained_store_reader_count_for_harness(&self) -> usize {
        usize::from(self.store_cache.store.is_some())
    }

    #[cfg(test)]
    pub(crate) fn store_payload_read_count_for_harness(&self) -> usize {
        self.store_cache.payload_read_count
    }

    #[cfg(test)]
    pub(crate) fn store_open_attempt_count_for_harness(&self) -> usize {
        self.store_cache.open_attempt_count
    }

    #[cfg(test)]
    pub(crate) fn projection_count_for_harness(&self) -> usize {
        self.viewport.projection_count
    }

    #[cfg(test)]
    pub(crate) fn reset_projection_counters_for_harness(&mut self) {
        self.content.projection.reset_counters();
    }

    #[cfg(test)]
    pub(crate) fn projection_counters_for_harness(
        &self,
    ) -> smelt_view::transcript_buf::TranscriptProjectionCounters {
        self.content.projection.counters()
    }

    #[cfg(test)]
    pub(crate) fn inline_options(&self) -> &InlineOptions {
        self.content.projection.inline_options()
    }

    pub(crate) fn set_inline_options(&mut self, options: InlineOptions) {
        if self.content.projection.set_inline_options(options) {
            self.extent.forget_layout();
        }
    }

    pub(crate) fn invalidate_theme(&mut self) {
        self.content.projection.invalidate_theme();
    }

    pub(crate) fn build_rows(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        theme: &Theme,
    ) -> Arc<Vec<String>> {
        self.content
            .projection
            .build_rows(lua, &mut self.content.transcript.history, width, theme)
    }

    /// Total transcript rows, the extent the scrollbar spans.
    pub(crate) fn total_rows(&mut self, lua: &LuaRuntime, width: u16) -> RowIndex {
        let loaded_rows = self.content.projection.estimated_total_rows(
            lua,
            &mut self.content.transcript.history,
            width,
        );
        self.scrollbar_total_rows(width, loaded_rows)
    }

    fn materialize_exact_loaded_block_layout_with_offset(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        row_offset: RowIndex,
    ) -> Vec<(BlockId, RowIndex, RowIndex)> {
        self.content
            .projection
            .materialize_block_layout(lua, &mut self.content.transcript.history, width)
            .into_iter()
            .map(|(id, first_row, rows)| (id, first_row.saturating_add(row_offset), rows))
            .collect()
    }

    pub(crate) fn materialize_exact_loaded_block_layout(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
    ) -> Vec<(BlockId, RowIndex, RowIndex)> {
        let row_offset = self.row_offset(width);
        self.materialize_exact_loaded_block_layout_with_offset(lua, width, row_offset)
    }

    fn block_snapshot_for_block(
        &self,
        block_id: BlockId,
        first_row: crate::smelt_edit::RowIndex,
        rows: crate::smelt_edit::RowIndex,
    ) -> Option<TranscriptBlockSnapshot> {
        let history = self.history();
        let record_index = self
            .record_index_for_block_id(block_id)
            .or_else(|| history.window_position(block_id))?;
        Some(TranscriptBlockSnapshot {
            record_index,
            block_id,
            role: history.block_kind(block_id)?,
            first_row,
            rows,
            first_line: history.first_line(block_id).unwrap_or_default(),
            streaming: history.status(block_id) == Some(Status::Streaming),
        })
    }

    fn block_snapshots_from_layout(
        &self,
        layout: impl Iterator<
            Item = (
                BlockId,
                crate::smelt_edit::RowIndex,
                crate::smelt_edit::RowIndex,
            ),
        >,
    ) -> Vec<TranscriptBlockSnapshot> {
        layout
            .filter_map(|(block_id, first_row, rows)| {
                self.block_snapshot_for_block(block_id, first_row, rows)
            })
            .collect()
    }

    pub(crate) fn visible_block_snapshots(&self) -> Vec<TranscriptBlockSnapshot> {
        self.block_snapshots_from_layout(self.visible_block_layout())
    }

    pub(crate) fn materialize_block_snapshots(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
    ) -> Vec<TranscriptBlockSnapshot> {
        let layout = self.materialize_exact_loaded_block_layout(lua, width);
        self.block_snapshots_from_layout(layout.into_iter())
    }

    /// The navigation entry of resident block `block_id` at `record_index`.
    fn resident_navigation_block(
        &self,
        record_index: usize,
        block_id: BlockId,
    ) -> Option<TranscriptNavigationBlock> {
        let history = self.history();
        let first_line = transcript_raw_first_line(history, block_id);
        (!first_line.is_empty()).then(|| TranscriptNavigationBlock {
            record_index,
            block_id,
            role: transcript_history_role(history, block_id),
            first_line,
        })
    }

    fn record_index_for_block_id(&self, block_id: BlockId) -> Option<usize> {
        let history = self.history();
        if let Some(index) = history.record_index(block_id) {
            return Some(index);
        }
        // A resident block that is never saved, such as a streaming tool
        // draft, has no record in the store either.
        if history.contains(block_id) && !history.is_persisted_block(block_id) {
            return None;
        }
        self.total_count()?;
        self.stored_record_index_for_block_idx(block_id.get())
    }

    pub(crate) fn record_matches_block_id(&self, record_index: usize, block_id: BlockId) -> bool {
        if let Some(resident) = self.history().block_at_record(record_index) {
            return resident == block_id;
        }
        self.total_count().is_some()
            && self.stored_record_index_for_block_idx(block_id.get()) == Some(record_index)
    }

    /// The record of stored block `block_idx`, while the store's record
    /// indices match the ones in memory.
    fn stored_record_index_for_block_idx(&self, block_idx: u64) -> Option<usize> {
        if self.history().record_shifts_pending() {
            return None;
        }
        let store_address = self.store_address()?;
        self.store_cache
            .cached_store_for_session(store_address)?
            .record_index_for_block_idx(block_idx)
            .ok()
            .flatten()
    }

    pub(crate) fn activate_record_window_for_block_idx(
        &mut self,
        width: u16,
        block_idx: u64,
        viewport_rows: u16,
    ) -> bool {
        if self.total_count().is_none() {
            return false;
        }
        let record_index = self.record_index_for_block_id(BlockId::new(block_idx));
        let Some(record_index) = record_index else {
            return false;
        };
        let Some(range) =
            self.record_window_for(width, viewport_rows, WindowTarget::Holding(record_index))
        else {
            return false;
        };
        self.activate_record_window(range, true)
    }

    fn content_anchor_at_row_with_offset(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        row: RowIndex,
        row_offset: RowIndex,
        bias: TranscriptAnchorBias,
    ) -> Option<TranscriptContentAnchor> {
        let row_anchor = self.row_anchor_at_row_with_offset(lua, width, row, row_offset)?;
        self.content_anchor_for_row_anchor(row_anchor, row, bias)
    }

    fn content_anchor_for_row_anchor(
        &self,
        row_anchor: TranscriptRowAnchor,
        fallback_row: RowIndex,
        bias: TranscriptAnchorBias,
    ) -> Option<TranscriptContentAnchor> {
        let (block_id, position) = if let Some(block_id) = row_anchor.id.as_block_id() {
            let position = self
                .content
                .projection
                .block_text_position_for_anchor(&self.content.transcript.history, row_anchor)?;
            (block_id, position)
        } else {
            let block_id = self
                .content
                .projection
                .representative_block_id_for_row_anchor(row_anchor)?;
            let position = smelt_view::transcript_buf::BlockTextPosition {
                row: 0,
                rows_above_text: 0,
            };
            (block_id, position)
        };
        let record_index = self.record_index_for_block_id(block_id)?;
        Some(TranscriptContentAnchor {
            record_index,
            block_id,
            block_row_offset: position.row,
            rows_above_text: position.rows_above_text,
            text_position: None,
            bias,
            row_anchor,
            fallback_row,
        })
    }

    fn node_row_at_row(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        row: RowIndex,
    ) -> Option<NodeRowAnchor> {
        let node = self.node_metadata_at_row(lua, width, row)?;
        let block_id = self
            .content
            .projection
            .representative_block_id_for_node_index(node.index)?;
        Some(NodeRowAnchor {
            block_id,
            node_index: node.index,
            row_anchor: TranscriptRowAnchor {
                id: node.id,
                row_offset: node.row_offset,
            },
        })
    }

    fn node_anchor_at_row(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        row: RowIndex,
    ) -> Option<TranscriptNodeAnchor> {
        let node = self.node_row_at_row(lua, width, row)?;
        Some(TranscriptNodeAnchor {
            record_index: self.record_index_for_block_id(node.block_id)?,
            block_id: node.block_id,
            node_index: node.node_index,
            row_anchor: node.row_anchor,
        })
    }

    pub(crate) fn search_anchor_at_row(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        row: RowIndex,
    ) -> TranscriptSearchAnchor {
        self.node_anchor_at_row(lua, width, row)
            .map(TranscriptSearchAnchor::Content)
            .unwrap_or(TranscriptSearchAnchor::EstimatedRow(row))
    }

    /// Activate a window containing `record_index` and return its row offset.
    fn semantic_row_offset(
        &mut self,
        width: u16,
        viewport_rows: u16,
        record_index: usize,
    ) -> Option<RowIndex> {
        let _ = self.activate_record_window_for(
            width,
            viewport_rows,
            WindowTarget::Holding(record_index),
        );
        Some(self.row_offset(width))
    }

    fn row_for_content_anchor(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        viewport_rows: u16,
        anchor: TranscriptContentAnchor,
    ) -> Option<RowIndex> {
        let row_offset = self.semantic_row_offset(width, viewport_rows, anchor.record_index)?;
        self.row_for_content_anchor_with_offset(lua, width, anchor, row_offset)
    }

    fn row_for_content_anchor_with_offset(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        anchor: TranscriptContentAnchor,
        row_offset: RowIndex,
    ) -> Option<RowIndex> {
        if anchor.row_anchor.id.as_block_id().is_none() {
            if let Some(row) =
                self.row_for_anchor_with_offset(lua, width, anchor.row_anchor, row_offset)
            {
                return Some(row);
            }
        }
        let row_anchor = self.block_row_anchor_for_content_anchor(lua, width, anchor)?;
        self.row_for_anchor_with_offset(lua, width, row_anchor, row_offset)
    }

    /// The block-node row of `anchor` by its block: its text row, moved up
    /// into the leading gap when it sits there.
    fn block_row_anchor_for_content_anchor(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        anchor: TranscriptContentAnchor,
    ) -> Option<TranscriptRowAnchor> {
        let block_id = self.current_block_id_for_content_anchor(anchor);
        let mut row_anchor = self.content.projection.row_anchor_for_block(
            lua,
            &mut self.content.transcript.history,
            width,
            block_id,
            anchor.block_row_offset,
        )?;
        row_anchor.row_offset = row_anchor.row_offset.saturating_sub(anchor.rows_above_text);
        Some(row_anchor)
    }

    fn row_for_preserved_content_anchor(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        viewport_rows: u16,
        anchor: TranscriptContentAnchor,
    ) -> Option<RowIndex> {
        if self.total_count().is_none() {
            return self.row_for_content_anchor(lua, width, viewport_rows, anchor);
        }
        if self.active_range().is_some_and(|range| {
            range.start.get() <= anchor.record_index && anchor.record_index < range.end.get()
        }) {
            if let Some(row) = self.row_for_content_anchor(lua, width, viewport_rows, anchor) {
                return Some(row);
            }
            return None;
        }
        let _ = self.activate_record_window_for(
            width,
            viewport_rows,
            WindowTarget::starting_at(anchor.record_index),
        );
        let row_offset = self.row_offset(width);
        self.row_for_content_anchor_with_offset(lua, width, anchor, row_offset)
    }

    fn row_for_node_anchor_with_offset(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        anchor: NodeRowAnchor,
        row_offset: RowIndex,
    ) -> Option<RowIndex> {
        if let Some(row) =
            self.row_for_anchor_with_offset(lua, width, anchor.row_anchor, row_offset)
        {
            return Some(row);
        }
        let row_anchor = self.content.projection.row_anchor_for_block_node_row(
            lua,
            &mut self.content.transcript.history,
            width,
            anchor.block_id,
            anchor.row_anchor.row_offset,
        )?;
        self.row_for_anchor_with_offset(lua, width, row_anchor, row_offset)
    }

    /// The current display row of search position `anchor`, resolved
    /// without loading a record window.
    pub(crate) fn row_for_search_position(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        viewport_rows: u16,
        anchor: TranscriptSearchAnchor,
    ) -> Option<RowIndex> {
        match anchor {
            TranscriptSearchAnchor::Content(anchor) => {
                self.row_for_node_anchor(lua, width, viewport_rows, anchor)
            }
            TranscriptSearchAnchor::EstimatedRow(row) => Some(row),
        }
    }

    fn row_for_node_anchor(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        viewport_rows: u16,
        anchor: TranscriptNodeAnchor,
    ) -> Option<RowIndex> {
        let row_offset = self.semantic_row_offset(width, viewport_rows, anchor.record_index)?;
        self.row_for_node_anchor_with_offset(lua, width, anchor.node_row(), row_offset)
    }

    fn content_anchor_at_or_after_row_with_offset(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        top_row: RowIndex,
        viewport_rows: u16,
        row_offset: RowIndex,
    ) -> Option<(TranscriptContentAnchor, isize)> {
        let viewport_rows = RowIndex::from(viewport_rows.max(1));
        for offset in 0..viewport_rows {
            let row = top_row.saturating_add(offset);
            if let Some(anchor) = self.content_anchor_at_row_with_offset(
                lua,
                width,
                row,
                row_offset,
                TranscriptAnchorBias::Top,
            ) {
                return Some((anchor, -(offset as isize)));
            }
        }

        None
    }

    pub(crate) fn current_navigation_anchor(&self) -> Option<TranscriptSemanticAnchor> {
        if let Some(anchor) = self.viewport.state.navigation_anchor {
            return Some(anchor);
        }

        if let Some(TranscriptResolvedViewportAnchor {
            top: TranscriptScrollAnchor::Content(anchor),
            ..
        }) = self.viewport.state.resolved_anchor
        {
            return Some(TranscriptSemanticAnchor {
                record_index: anchor.record_index,
                block_id: anchor.block_id,
                row_offset: anchor.block_row_offset,
            });
        }

        let history = self.history();
        let record_index = history.window_start();
        history
            .block_at_record(record_index)
            .map(|block_id| TranscriptSemanticAnchor {
                record_index,
                block_id,
                row_offset: 0,
            })
    }

    fn navigation_record_from_store(
        &self,
        role: &str,
        anchor_index: usize,
        direction: TranscriptNavigationDirection,
    ) -> Option<TranscriptNavigationBlock> {
        let _perf = smelt_perf::perf::begin("transcript:navigation:record_from_store");
        let store_address = self.store_address()?;
        let store = self.store_cache.cached_store_for_session(store_address)?;
        let (record_index, row) = match direction {
            TranscriptNavigationDirection::Previous => {
                let before = anchor_index.checked_sub(1)?;
                store.record_before_kind(role, before).ok().flatten()?
            }
            TranscriptNavigationDirection::Next => store
                .record_after_kind(role, anchor_index.saturating_add(1))
                .ok()
                .flatten()?,
        };
        let record = TranscriptBlockRecordWithId::try_from(row).ok()?;
        let first_line = smelt_transcript::transcript_model::block_first_line(
            &record.record.block,
            record.record.tool_state.as_ref(),
        );
        (!first_line.is_empty()).then(|| TranscriptNavigationBlock {
            record_index,
            block_id: record.block_id,
            role: record.record.block.kind(),
            first_line,
        })
    }

    fn choose_navigation_block(
        first: Option<TranscriptNavigationBlock>,
        second: Option<TranscriptNavigationBlock>,
        direction: TranscriptNavigationDirection,
    ) -> Option<TranscriptNavigationBlock> {
        match (first, second) {
            (Some(first), Some(second)) => match direction {
                TranscriptNavigationDirection::Previous => {
                    Some(if first.record_index >= second.record_index {
                        first
                    } else {
                        second
                    })
                }
                TranscriptNavigationDirection::Next => {
                    Some(if first.record_index <= second.record_index {
                        first
                    } else {
                        second
                    })
                }
            },
            (Some(block), None) | (None, Some(block)) => Some(block),
            (None, None) => None,
        }
    }

    /// The block `anchor` lies in when it is actionable and has any of `roles`.
    fn containing_navigation_block(
        &self,
        anchor: TranscriptSemanticAnchor,
        roles: &[&str],
    ) -> Option<TranscriptNavigationBlock> {
        let history = self.history();
        if history.block_at_record(anchor.record_index) != Some(anchor.block_id)
            || !roles.contains(&transcript_history_role(history, anchor.block_id))
        {
            return None;
        }
        self.resident_navigation_block(anchor.record_index, anchor.block_id)
    }

    /// Nearest actionable block matching any of `roles` in `direction`. A block
    /// containing the anchor below its first row counts as the previous one.
    pub(crate) fn navigation_block(
        &self,
        anchor: TranscriptSemanticAnchor,
        roles: &[&str],
        direction: TranscriptNavigationDirection,
    ) -> Option<TranscriptNavigationBlock> {
        let _perf = smelt_perf::perf::begin("transcript:navigation:block_from_anchor");
        if direction == TranscriptNavigationDirection::Previous && anchor.row_offset > 0 {
            if let Some(block) = self.containing_navigation_block(anchor, roles) {
                return Some(block);
            }
        }

        let resident = self.resident_navigation_record(anchor.record_index, roles, direction);
        let Some(total) = self.total_count() else {
            return resident;
        };
        // SQLite can only improve the result if there is a gap between the
        // anchor and the nearest match (or the end of the search).
        let found = resident.as_ref().map(|block| block.record_index);
        let between = match direction {
            TranscriptNavigationDirection::Previous => {
                found.map_or(0, |i| i + 1)..anchor.record_index
            }
            TranscriptNavigationDirection::Next => {
                anchor.record_index.saturating_add(1)..found.unwrap_or(total)
            }
        };
        if self.history().records_resident(between) {
            return resident;
        }
        // The store holds the saved records; resident ones may be newer.
        let stored = roles
            .iter()
            .filter_map(|role| {
                self.navigation_record_from_store(role, anchor.record_index, direction)
            })
            .fold(None, |best, block| {
                Self::choose_navigation_block(best, Some(block), direction)
            });
        Self::choose_navigation_block(resident, stored, direction)
    }

    /// Nearest resident actionable block matching any of `roles` in
    /// `direction` from record `anchor_index`.
    fn resident_navigation_record(
        &self,
        anchor_index: usize,
        roles: &[&str],
        direction: TranscriptNavigationDirection,
    ) -> Option<TranscriptNavigationBlock> {
        let history = self.history();
        history
            .resident_records_from(
                anchor_index,
                direction == TranscriptNavigationDirection::Next,
            )
            .filter(|(_, block_id)| roles.contains(&transcript_history_role(history, *block_id)))
            .find_map(|(record_index, block_id)| {
                self.resident_navigation_block(record_index, block_id)
            })
    }

    #[cfg(test)]
    pub(crate) fn previous_navigation_block(
        &self,
        roles: &[&str],
    ) -> Option<TranscriptNavigationBlock> {
        self.navigation_block(
            self.current_navigation_anchor()?,
            roles,
            TranscriptNavigationDirection::Previous,
        )
    }

    #[cfg(test)]
    pub(crate) fn next_navigation_block(
        &self,
        roles: &[&str],
    ) -> Option<TranscriptNavigationBlock> {
        self.navigation_block(
            self.current_navigation_anchor()?,
            roles,
            TranscriptNavigationDirection::Next,
        )
    }

    /// The block of record `record`: resident, or read from the store while
    /// its record indices match the ones in memory.
    pub(crate) fn block_id_at_record(&self, record: usize) -> Option<BlockId> {
        let history = &self.content.transcript.history;
        if let Some(id) = history.block_at_record(record) {
            return Some(id);
        }
        if history.record_shifts_pending() || record >= history.record_count() {
            return None;
        }
        let store = self
            .records
            .store_address
            .as_ref()
            .and_then(|address| self.store_cache.cached_store_for_session(address))?;
        store
            .block_idx_at_record(record)
            .ok()
            .flatten()
            .map(BlockId::new)
    }

    fn record_block_target_row(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        record_index: usize,
        row_offset: RowIndex,
        viewport_rows: u16,
    ) -> Option<(
        BlockId,
        RowIndex,
        smelt_view::transcript_buf::TranscriptRowAnchor,
    )> {
        let _ = self.activate_record_window_for(
            width,
            viewport_rows,
            WindowTarget::Showing {
                record: record_index,
                above: 2,
            },
        );
        let block_id = self.history().block_at_record(record_index)?;

        let (target_row, row_anchor) = self.block_target_row(lua, width, block_id, row_offset)?;
        Some((block_id, target_row, row_anchor))
    }

    /// Transcript row `row_offset` rows into `block_id`, measuring only that
    /// block. `None` when the block is not part of the loaded projection.
    fn block_target_row(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        block_id: BlockId,
        row_offset: RowIndex,
    ) -> Option<(RowIndex, TranscriptRowAnchor)> {
        let global_row_offset = self.row_offset(width);
        let target = self.content.projection.exact_block_row_target(
            lua,
            &mut self.content.transcript.history,
            width,
            block_id,
            row_offset,
        );
        let (row_anchor, local_target_row) = target?;
        Some((
            global_row_offset.saturating_add(local_target_row),
            row_anchor,
        ))
    }

    /// The block `count` block motions among blocks with any of `roles` land on
    /// from `from`, found by record identity so blocks outside the loaded
    /// window resolve exactly. Each block is landed on at the start of its
    /// text. The block holding `from` counts as the previous one when `from`
    /// is past its text start, and as the next one from the gap rows above
    /// it; from its chrome rows above the text, the cursor is already there.
    /// `None` when no such block lies that way.
    pub(crate) fn block_jump(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        from: TranscriptNavigationOrigin,
        roles: &[&str],
        direction: TranscriptNavigationDirection,
        count: usize,
    ) -> Option<TranscriptNavigationBlock> {
        let (mut anchor, past_text, in_gap) = match from {
            TranscriptNavigationOrigin::Position(from) => {
                let (anchor, within) = self.block_position_at(lua, width, from)?;
                let past_text = within.is_some_and(|within| {
                    let text_start = self
                        .block_text_start(lua, width, anchor.block_id)
                        .unwrap_or_default();
                    within > text_start
                });
                (anchor, past_text, within.is_none())
            }
            TranscriptNavigationOrigin::BlockText(anchor) => (anchor, false, false),
        };
        // `navigation_block` counts the holding block as previous exactly when
        // the anchor is inside it.
        anchor.row_offset = RowIndex::from(past_text);
        let mut count = count.max(1);
        let mut target = None;
        if direction == TranscriptNavigationDirection::Next && in_gap {
            if let Some(block) = self.containing_navigation_block(anchor, roles) {
                target = Some(block);
                count -= 1;
            }
        }
        for _ in 0..count {
            let block = self.navigation_block(anchor, roles, direction)?;
            anchor = TranscriptSemanticAnchor {
                record_index: block.record_index,
                block_id: block.block_id,
                row_offset: 0,
            };
            target = Some(block);
        }
        target
    }

    /// The block holding display position `from` and where in the block it
    /// lies, `None` within the gap rows that precede the block.
    fn block_position_at(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        from: DocPosition,
    ) -> Option<(TranscriptSemanticAnchor, Option<DocPosition>)> {
        // `from` is a window row, numbered by the last presented frame.
        let row_anchor = match self.viewport.state.presented_rows.anchor_at(from.row) {
            Some(anchor) => {
                self.content.projection.prepare_row_index(
                    lua,
                    &mut self.content.transcript.history,
                    width,
                );
                anchor
            }
            None => {
                let row_offset = self.row_offset(width);
                match self.row_anchor_at_row_with_offset(lua, width, from.row, row_offset) {
                    Some(anchor) => anchor,
                    None => return self.block_position_outside_window(width, from),
                }
            }
        };
        if let Some(anchor) =
            self.content_anchor_for_row_anchor(row_anchor, from.row, TranscriptAnchorBias::Top)
        {
            let within = DocPosition {
                row: anchor.block_row_offset,
                byte_col: from.byte_col,
            };
            return Some((TranscriptSemanticAnchor::from(anchor), Some(within)));
        }
        let block_id = row_anchor.id.as_block_id()?;
        let record_index = self.record_index_for_block_id(block_id)?;
        let anchor = TranscriptSemanticAnchor {
            record_index,
            block_id,
            row_offset: 0,
        };
        Some((anchor, None))
    }

    /// [`Self::block_position_at`] for a row outside the loaded window, found
    /// from the extent. Each record but the first opens with one gap row, as
    /// the extent counts them.
    fn block_position_outside_window(
        &mut self,
        width: u16,
        from: DocPosition,
    ) -> Option<(TranscriptSemanticAnchor, Option<DocPosition>)> {
        let (record_index, record_row) = self.record_at_row(width, from.row)?;
        let block_id = self.block_id_at_record(record_index)?;
        let anchor = TranscriptSemanticAnchor {
            record_index,
            block_id,
            row_offset: 0,
        };
        let within = record_row
            .checked_sub(RowIndex::from(record_index > 0))
            .map(|row| DocPosition {
                row,
                byte_col: from.byte_col,
            });
        Some((anchor, within))
    }

    /// Where the text of the block [`Self::block_jump`] lands on starts, estimated
    /// for a block outside the loaded window.
    pub(crate) fn block_landing(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        from: DocPosition,
        roles: &[&str],
        direction: TranscriptNavigationDirection,
        count: usize,
    ) -> Option<DocPosition> {
        let block = self.block_jump(
            lua,
            width,
            TranscriptNavigationOrigin::Position(from),
            roles,
            direction,
            count,
        )?;
        let Some((start, _)) = self.block_target_row(lua, width, block.block_id, 0) else {
            return Some(DocPosition {
                row: self.rows_before_record(width, block.record_index),
                byte_col: 0,
            });
        };
        let text = self
            .block_text_start(lua, width, block.block_id)
            .unwrap_or_default();
        Some(DocPosition {
            row: start.saturating_add(text.row),
            byte_col: text.byte_col,
        })
    }

    /// Where the text of `block_id` starts: a row inside the block, past any
    /// padding or header chrome that opens it, and a byte column.
    fn block_text_start(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        block_id: BlockId,
    ) -> Option<DocPosition> {
        self.content.projection.block_text_start(
            lua,
            &mut self.content.transcript.history,
            width,
            block_id,
        )
    }

    pub(crate) fn record_block_reveal_position(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        record_index: usize,
        row_offset: RowIndex,
        viewport_rows: u16,
    ) -> Option<TranscriptBlockRevealPosition> {
        let (block_id, target_row, row_anchor) =
            self.record_block_target_row(lua, width, record_index, row_offset, viewport_rows)?;
        Some(TranscriptBlockRevealPosition {
            block_id,
            target_row,
            row_anchor,
        })
    }

    pub(crate) fn materialize_exact_loaded_search_layout(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
    ) -> smelt_view::transcript_buf::TranscriptSearchLayout {
        let offset = self.row_offset(width);
        let mut layout = self.content.projection.materialize_search_layout(
            lua,
            &mut self.content.transcript.history,
            width,
        );
        for entry in &mut layout.entries {
            entry.first_row = entry.first_row.saturating_add(offset);
        }
        layout
    }

    pub(crate) fn materialize_exact_loaded_search_layout_for_blocks(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        block_indices: &[u64],
    ) -> smelt_view::transcript_buf::TranscriptSearchLayout {
        let offset = self.row_offset(width);
        let mut layout = self
            .content
            .projection
            .materialize_search_layout_for_blocks(
                lua,
                &mut self.content.transcript.history,
                width,
                block_indices,
            );
        for entry in &mut layout.entries {
            entry.first_row = entry.first_row.saturating_add(offset);
        }
        layout
    }

    pub(crate) fn block_id_at_or_before_row(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        row: crate::smelt_edit::RowIndex,
        forward: bool,
    ) -> Option<BlockId> {
        let local_row = self.exact_loaded_row_for_virtual_content_row(lua, width, row)?;
        self.content.projection.block_id_at_or_before_row(
            lua,
            &mut self.content.transcript.history,
            width,
            local_row,
            forward,
        )
    }

    /// The blocks the presented frame laid out, as `(block, first row, rows)`
    /// in that frame's rows, which the transcript window scrolls by.
    pub(crate) fn visible_block_layout(
        &self,
    ) -> impl Iterator<
        Item = (
            BlockId,
            crate::smelt_edit::RowIndex,
            crate::smelt_edit::RowIndex,
        ),
    > + '_ {
        let row_offset = self.viewport.state.presented_rows.row_offset;
        self.content
            .projection
            .visible_block_layout()
            .map(move |(id, first_row, rows)| (id, first_row.saturating_add(row_offset), rows))
    }

    /// Rows a record window holds for a `viewport_rows` viewport.
    pub(crate) fn record_window_rows(viewport_rows: u16) -> RowIndex {
        RowIndex::from(viewport_rows.max(1)).saturating_mul(TRANSCRIPT_RECORD_WINDOW_SCREENS)
    }

    /// The window grown from record `core` until it holds
    /// [`Self::record_window_rows`] rows or its records reach the byte
    /// budget. `above` is the share of its rows, in quarters, it takes from
    /// the records before `core`; a side with too few records leaves its
    /// share to the other. The budget never cuts it below three viewports
    /// of rows, so the screen fills however large its blocks are.
    fn grow_record_window(
        &mut self,
        width: u16,
        viewport_rows: u16,
        core: usize,
        above: RowIndex,
    ) -> (Range<smelt_store::TranscriptRecordOffset>, RecordCosts) {
        let total = self.total_count().unwrap_or(0);
        let core = core.min(total.saturating_sub(1));
        let target = Self::record_window_rows(viewport_rows);
        let want_above = target.saturating_mul(above.min(4)) / 4;
        let want_below = target.saturating_sub(want_above);
        let min_rows = RowIndex::from(viewport_rows.max(1)).saturating_mul(3);
        let budget = self.memory_budget.record_window;
        let mut costs = self.record_costs(width, core..(core + 1).min(total));
        let (mut start, mut end) = (core, (core + 1).min(total));
        let mut used_rows: RowIndex = costs.rows(start..end).sum();
        let mut used_bytes: usize = costs.bytes(start..end).sum();
        let (mut rows_above, mut rows_below): (RowIndex, RowIndex) = (0, 0);
        while used_rows < target {
            let deficit = |want: RowIndex, taken: RowIndex| want as i128 - taken as i128;
            let grow_above = match (start > 0, end < total) {
                (true, true) => deficit(want_above, rows_above) >= deficit(want_below, rows_below),
                (true, false) => true,
                (false, true) => false,
                (false, false) => break,
            };
            let record = if grow_above { start - 1 } else { end };
            if !costs.covers(record) {
                let read = if grow_above {
                    record.saturating_sub(TRANSCRIPT_RECORD_WINDOW_READ_STEP - 1)..costs.start
                } else {
                    costs.end()
                        ..record
                            .saturating_add(TRANSCRIPT_RECORD_WINDOW_READ_STEP)
                            .min(total)
                };
                let chunk = self.record_costs(width, read);
                costs.join(chunk);
            }
            let (rows, bytes) = costs.at(record);
            if used_rows >= min_rows && used_bytes.saturating_add(bytes) > budget {
                break;
            }
            used_rows = used_rows.saturating_add(rows);
            used_bytes = used_bytes.saturating_add(bytes);
            if grow_above {
                rows_above = rows_above.saturating_add(rows);
                start = record;
            } else {
                rows_below = rows_below.saturating_add(rows);
                end = record + 1;
            }
        }
        let range = smelt_store::TranscriptRecordOffset::new(start)
            ..smelt_store::TranscriptRecordOffset::new(end);
        (range, costs)
    }

    /// Rows and text bytes of each record of `range`.
    fn record_costs(&mut self, width: u16, range: Range<usize>) -> RecordCosts {
        let (extent, estimates) = self.extent_at(width);
        let rows = extent.record_rows(&estimates, range.clone());
        RecordCosts {
            start: range.start,
            bytes: self.record_bytes(range).into(),
            rows: rows.into(),
        }
    }

    /// Transcript rows of the records of `range`.
    fn record_range_rows(&mut self, width: u16, range: Range<usize>) -> RowIndex {
        if range.is_empty() {
            return 0;
        }
        self.refresh_window_rows(width);
        if let Some(window) = self.window_rows.as_ref().filter(|window| {
            let (rows_width, start, end, _) = window.key;
            rows_width == width && start <= range.start && range.end <= end
        }) {
            return window.rows(range);
        }
        self.rows_before_record(width, range.end)
            .saturating_sub(self.rows_before_record(width, range.start))
    }

    /// Plain text and user messages have their exact sizes in memory. Use one
    /// store read for gaps or complex saved records: counting tool labels and
    /// arguments again for every frame costs more than reading their sizes.
    fn record_bytes(&self, range: Range<usize>) -> Vec<usize> {
        let history = &self.content.transcript.history;
        let stored = self
            .records
            .store_address
            .as_ref()
            .filter(|_| {
                range.clone().any(|record| {
                    history.block_at_record(record).is_none_or(|id| {
                        !history.is_unsaved(id)
                            && !matches!(
                                history.block(id),
                                Some(Block::Text { .. } | Block::User { .. })
                            )
                    })
                })
            })
            .and_then(|address| self.store_cache.cached_store_for_session(address))
            .and_then(|store| store.text_bytes_of_records(range.clone()).ok())
            .unwrap_or_default();
        range
            .clone()
            .map(|record| {
                let resident = history.block_at_record(record);
                let stored = stored.get(record - range.start).copied().flatten();
                match (resident, stored) {
                    (Some(id), _) if history.is_unsaved(id) => history.record_text_bytes(id),
                    (_, Some(bytes)) => bytes as usize,
                    (Some(id), None) => history.record_text_bytes(id),
                    (None, None) => 0,
                }
            })
            .collect()
    }

    /// The window to show `target` in, when a store holds records.
    fn record_window_for(
        &mut self,
        width: u16,
        viewport_rows: u16,
        target: WindowTarget,
    ) -> Option<Range<smelt_store::TranscriptRecordOffset>> {
        let total = self.total_count().filter(|total| *total > 0)?;
        let clamp = |record: usize| record.min(total - 1);
        let (record, above, reused) = match target {
            WindowTarget::Grown { record, above } => (clamp(record), above, None),
            WindowTarget::Holding(record) => {
                let record = clamp(record);
                let active = self
                    .active_range()
                    .filter(|active| (active.start.get()..active.end.get()).contains(&record));
                (record, 2, active)
            }
            WindowTarget::Showing { record, above } => {
                let record = clamp(record);
                let active = self.active_window_keeping(width, viewport_rows, record);
                (record, above, active)
            }
        };
        Some(reused.unwrap_or_else(|| {
            self.grow_record_window(width, viewport_rows, record, above)
                .0
        }))
    }

    /// Moves the window to show `target`. Returns whether it changed.
    fn activate_record_window_for(
        &mut self,
        width: u16,
        viewport_rows: u16,
        target: WindowTarget,
    ) -> bool {
        self.record_window_for(width, viewport_rows, target)
            .is_some_and(|range| self.activate_record_window(range, false))
    }

    /// The active window while it keeps an eighth of a window's rows on each
    /// side of `record`, or reaches the transcript's edge, so the viewport
    /// fills around the record. Nearby targets reuse it instead of loading a
    /// window a few records off.
    fn active_window_keeping(
        &mut self,
        width: u16,
        viewport_rows: u16,
        record: usize,
    ) -> Option<Range<smelt_store::TranscriptRecordOffset>> {
        let total = self.total_count()?;
        let active = self.active_range()?;
        let (start, end) = (active.start.get(), active.end.get());
        if !(start..end).contains(&record) {
            return None;
        }
        let margin = Self::record_window_rows(viewport_rows) / 8;
        let room_above = start == 0 || self.record_range_rows(width, start..record) >= margin;
        let room_below = end >= total || self.record_range_rows(width, record + 1..end) >= margin;
        (room_above && room_below).then_some(active)
    }

    /// The record at `row`, or one estimated from the average record rows
    /// past the rows the extent knows.
    fn record_at_approximate_row(&mut self, width: u16, row: RowIndex) -> Option<usize> {
        let total = self.total_count()?;
        if let Some((record, _)) = self.record_at_row(width, row) {
            return Some(record);
        }
        let avg_rows = self.approximate_average_record_rows(width).max(1);
        Some(((row / avg_rows) as usize).min(total.saturating_sub(1)))
    }

    fn resolve_semantic_far_seek(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        viewport_rows: u16,
        scroll_top: RowIndex,
    ) -> TranscriptFarSeekResolution {
        let Some((record_index, in_record_row)) = self.record_at_row(width, scroll_top) else {
            return TranscriptFarSeekResolution::Unresolved;
        };
        let _ = self.activate_record_window_for(
            width,
            viewport_rows,
            WindowTarget::starting_at(record_index),
        );
        let target_is_active = self.active_range().is_some_and(|range| {
            range.start.get() <= record_index && record_index < range.end.get()
        });
        if !target_is_active && self.records.loads.is_pending() {
            return TranscriptFarSeekResolution::Loading;
        }
        let Some(block_id) = self.history().block_at_record(record_index) else {
            return TranscriptFarSeekResolution::Unresolved;
        };
        // Record rows count the gap above the block, as node rows do.
        let Some(row_anchor) = self.content.projection.row_anchor_for_block_node_row_exact(
            lua,
            &mut self.content.transcript.history,
            width,
            block_id,
            in_record_row,
        ) else {
            return TranscriptFarSeekResolution::Unresolved;
        };
        TranscriptFarSeekResolution::Resolved(TranscriptSemanticFarSeek {
            scroll_top,
            row_anchor,
        })
    }

    /// The window that shows the tail: the active one while it ends there,
    /// covers what a fresh one would, and stays within an eighth past its
    /// rows and byte budget, else a fresh one. A resumed tail grows to a full
    /// window, and a growing session keeps a bounded one.
    fn tail_record_window_range(
        &mut self,
        width: u16,
        viewport_rows: u16,
    ) -> Option<Range<smelt_store::TranscriptRecordOffset>> {
        let total = self.total_count().filter(|&total| total > 0)?;
        let active = self.active_range().filter(|range| range.end.get() == total);
        let key = active.as_ref().map(|range| {
            (
                range.start.get()..total,
                width,
                viewport_rows,
                self.kept_record(),
            )
        });
        if key.is_some() && key == self.records.tail_within_bounds {
            return active;
        }

        // Grow once. The byte counts read to find the new start usually cover
        // the old window too, so only read an uncovered prefix from the store.
        let (fresh, costs) = self.grow_record_window(width, viewport_rows, total - 1, 2);
        let Some(active) = active else {
            return Some(fresh);
        };
        let stretched = self.stretch_to_kept(fresh.clone());
        let within = if stretched != fresh {
            stretched == active
        } else {
            let rows = Self::record_window_rows(viewport_rows);
            let budget = self.memory_budget.record_window;
            let start = active.start.get();
            start <= fresh.start.get()
                && self.record_range_rows(width, start..total) <= rows.saturating_add(rows / 8)
                && self.tail_window_bytes(start, &costs) <= budget.saturating_add(budget / 8)
        };
        if within {
            self.records.tail_within_bounds = key;
            Some(active)
        } else {
            Some(fresh)
        }
    }

    fn tail_window_bytes(&self, start: usize, costs: &RecordCosts) -> usize {
        let known: usize = costs.bytes(start.max(costs.start)..costs.end()).sum();
        if start < costs.start {
            known.saturating_add(self.record_bytes(start..costs.start).iter().sum())
        } else {
            known
        }
    }

    /// Keeps `marks` on their content, and returns where they are now: rows
    /// measured above a mark move it. Windows keep the record of the
    /// selection start while the cursor stays within two windows of it, so
    /// its text stays exact.
    pub(crate) fn keep_marks(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        marks: crate::smelt_edit::DocMarks,
    ) -> crate::smelt_edit::DocMarks {
        if self.begin_width_change(width) {
            return marks;
        }
        let mut shown = Marks::of(marks);
        // The cursor is kept while it ends a selection; else it keeps its
        // screen row.
        if marks.selection_anchor.is_none() {
            shown.clear_cursor();
        }
        let kept = self.records.marks;
        let followed: [_; 5] =
            std::array::from_fn(|i| self.follow_mark(lua, width, shown.0[i], kept.0[i]));
        self.records.marks = Marks(followed.map(|(_, kept)| kept));
        Marks(followed.map(|(position, _)| position)).into_doc(marks.cursor)
    }

    /// The record windows stretch to cover: where the selection started.
    fn kept_record(&self) -> Option<usize> {
        self.records
            .marks
            .selection_anchor()
            .and_then(|start| start.at)
            .map(|start| start.record)
    }

    /// Where mark `shown` is now, and its content. The document resolves
    /// every mark after rows move, so a mark still where it was last shown
    /// is the view's unchanged mark; one elsewhere is set anew there.
    fn follow_mark(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        shown: Option<crate::smelt_edit::DocPosition>,
        kept: Option<PositionMark>,
    ) -> (Option<crate::smelt_edit::DocPosition>, Option<PositionMark>) {
        let Some(shown) = shown else {
            return (None, None);
        };
        let position = match kept {
            Some(kept) if kept.shown == shown => self.position_of_mark(lua, width, kept),
            _ => shown,
        };
        (
            Some(position),
            Some(self.mark_position(lua, width, position)),
        )
    }

    /// `range` stretched to cover the kept record, while the stretched
    /// window stays within its rows and the byte budget. Past that the kept
    /// record is read from the store again, so memory stays bounded.
    fn stretch_to_kept(
        &mut self,
        range: Range<smelt_store::TranscriptRecordOffset>,
    ) -> Range<smelt_store::TranscriptRecordOffset> {
        let (Some(kept), Some((width, viewport_rows))) = (self.kept_record(), self.viewport.size)
        else {
            return range;
        };
        let start = range.start.get().min(kept);
        let end = range.end.get().max(kept + 1);
        if (start, end) == (range.start.get(), range.end.get()) {
            return range;
        }
        let rows = self
            .rows_before_record(width, end)
            .saturating_sub(self.rows_before_record(width, start));
        if rows > Self::record_window_rows(viewport_rows).saturating_mul(2)
            || self.record_bytes(start..end).iter().sum::<usize>()
                > self.memory_budget.record_window
        {
            return range;
        }
        smelt_store::TranscriptRecordOffset::new(start)
            ..smelt_store::TranscriptRecordOffset::new(end)
    }

    /// Makes `range` the window. Records all in memory switch it now;
    /// others start a load, and the window moves when it lands. Returns
    /// whether the window changed now.
    fn activate_record_window(
        &mut self,
        range: Range<smelt_store::TranscriptRecordOffset>,
        semantic: bool,
    ) -> bool {
        let range = self.stretch_to_kept(range);
        if self.active_range().as_ref() == Some(&range) {
            return false;
        }
        let history = &self.content.transcript.history;
        // The record above the window decides its first gap, so it must be
        // resident too.
        if history.records_resident(range.start.get().saturating_sub(1)..range.end.get()) {
            self.install_window(range.start.get()..range.end.get(), Vec::new(), None);
            return true;
        }
        // Without a store nothing can serve the load, so it is never queued.
        // Until the store's records line up with memory, a read would miss.
        let loadable = self.records.failed_load.as_ref() != Some(&range)
            && self.records.store_address.is_some();
        if let Some(layout) = history.stored_layout().filter(|_| loadable) {
            self.records.loads.request(range, semantic, layout);
        }
        false
    }

    fn active_virtual_row_span(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
    ) -> Option<(RowIndex, RowIndex)> {
        let loaded_rows = self.content.projection.estimated_total_rows(
            lua,
            &mut self.content.transcript.history,
            width,
        );
        if self.active_range().is_none() {
            return Some((0, loaded_rows));
        }
        let row_offset = self.row_offset(width);
        Some((row_offset, row_offset.saturating_add(loaded_rows)))
    }

    /// A window centered on the record at transcript row `row`, when it
    /// differs from the active one.
    fn activate_record_window_covering_approximate_display_row(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        row: RowIndex,
        viewport_rows: u16,
    ) {
        let viewport_row_count = RowIndex::from(viewport_rows.max(1));
        if let Some(record) = self.record_at_approximate_row(width, row) {
            let _ = self.activate_record_window_for(
                width,
                viewport_rows,
                WindowTarget::Holding(record),
            );
        }
        if self.records.loads.is_pending() {
            return;
        }
        // Each step installs a window that measures its rows exactly, which
        // moves the row estimates. A window shown before ends the walk, so
        // two windows that each point at the other cannot loop.
        let mut shown = Vec::new();
        while let Some((loaded_start, loaded_end)) = self.active_virtual_row_span(lua, width) {
            let target_end = row.saturating_add(viewport_row_count);
            if row >= loaded_start && target_end <= loaded_end {
                return;
            }
            shown.extend(self.active_range());
            let edge = if row < loaded_start { row } else { target_end };
            let Some(range) = self
                .record_at_row(width, edge)
                .and_then(|(record, _)| {
                    self.record_window_for(width, viewport_rows, WindowTarget::centered(record))
                })
                .filter(|range| !shown.contains(range))
            else {
                return;
            };
            if !self.activate_record_window(range, false) {
                return;
            }
        }
    }

    /// Moves the window to the tail. Returns whether the tail is still
    /// loading.
    fn ensure_tail_record_window(&mut self, width: u16, viewport_rows: u16) -> bool {
        if let Some(range) = self.tail_record_window_range(width, viewport_rows) {
            let _ = self.activate_record_window(range, false);
        }
        !self.projection_covers_persisted_tail() && self.window_load_is_pending()
    }

    fn scroll_anchor_for_projection_target(
        &self,
        scroll_target: smelt_view::transcript_buf::ScrollTarget,
    ) -> TranscriptScrollAnchor {
        match scroll_target {
            smelt_view::transcript_buf::ScrollTarget::Visible(
                smelt_view::transcript_buf::ScrollAnchor::Tail,
            ) => TranscriptScrollAnchor::Tail,
            smelt_view::transcript_buf::ScrollTarget::Visible(
                smelt_view::transcript_buf::ScrollAnchor::ExactRow(row),
            ) => TranscriptScrollAnchor::EstimatedRow(row),
            smelt_view::transcript_buf::ScrollTarget::Visible(
                smelt_view::transcript_buf::ScrollAnchor::StableRowDelta { row, delta, .. },
            ) => TranscriptScrollAnchor::EstimatedRow(add_signed_row(row, delta)),
        }
    }

    fn stable_viewport_anchor(&self, anchor: TranscriptContentAnchor) -> bool {
        self.history().is_stable_scroll_anchor(anchor.block_id)
    }

    fn current_block_id_for_content_anchor(&self, anchor: TranscriptContentAnchor) -> BlockId {
        self.history()
            .block_at_record(anchor.record_index)
            .unwrap_or(anchor.block_id)
    }

    fn stable_row_anchor_for_content_anchor(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        anchor: TranscriptContentAnchor,
    ) -> Option<smelt_view::transcript_buf::StableRowAnchor> {
        if anchor.row_anchor.id.as_block_id().is_none() {
            let stable_anchor = anchor.row_anchor.into();
            if self.content.projection.stable_anchor_is_present(
                lua,
                &mut self.content.transcript.history,
                width,
                stable_anchor,
            ) {
                return Some(stable_anchor);
            }
        }
        self.block_row_anchor_for_content_anchor(lua, width, anchor)
            .map(Into::into)
    }

    /// Starts a projection at `width`. Once the width changed since the last
    /// one, takes the text positions of the marks and the viewport anchor
    /// from the layout at the previous width, before anything measures
    /// `width`. Returns whether the width changed: the marks then wait for
    /// the projection at `width` to place them.
    fn begin_width_change(&mut self, width: u16) -> bool {
        let Some((previous, _)) = self
            .viewport
            .size
            .filter(|(previous, _)| *previous != width)
        else {
            return false;
        };
        let mut marks = self.records.marks;
        for at in marks
            .0
            .iter_mut()
            .flatten()
            .filter_map(|mark| mark.at.as_mut())
        {
            if at.text_offset.is_none() {
                at.text_offset = self.block_text_offset_of(previous, *at);
            }
        }
        self.records.marks = marks;
        if let Some(TranscriptResolvedViewportAnchor {
            top: TranscriptScrollAnchor::Content(anchor),
            ..
        }) = self.viewport.state.resolved_anchor.as_mut()
        {
            if anchor.text_position.is_none() {
                let block_id = self
                    .content
                    .transcript
                    .history
                    .block_at_record(anchor.record_index)
                    .unwrap_or(anchor.block_id);
                anchor.text_position = self.content.projection.block_row_position(
                    &self.content.transcript.history,
                    previous,
                    block_id,
                    anchor.block_row_offset,
                );
            }
        }
        true
    }

    /// Moves the viewport's content anchor to the row that holds its text at
    /// `width`, by the text position [`Self::begin_width_change`] took. The
    /// anchor keeps it, so consecutive reflows never re-derive it from a
    /// wrapped row start.
    fn reflow_viewport_anchor(&mut self, lua: &LuaRuntime, width: u16) {
        let Some(TranscriptResolvedViewportAnchor {
            top: TranscriptScrollAnchor::Content(mut anchor),
            ..
        }) = self.viewport.state.resolved_anchor
        else {
            return;
        };
        let block_id = self.current_block_id_for_content_anchor(anchor);
        if let Some(row) = anchor.text_position.and_then(|position| {
            self.content.projection.block_row_for_position(
                lua,
                &mut self.content.transcript.history,
                width,
                block_id,
                position,
            )
        }) {
            anchor.block_row_offset = row;
        }
        if let Some(resolved) = self.viewport.state.resolved_anchor.as_mut() {
            resolved.top = TranscriptScrollAnchor::Content(anchor);
        }
    }

    /// The row that shows `anchor` among the materialized rows, the rows the
    /// viewport's scroll top counts. Measurements can disagree with them once
    /// estimates above the viewport change after the projection.
    fn materialized_row_for_content_anchor(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        anchor: TranscriptContentAnchor,
        row_offset: RowIndex,
    ) -> Option<RowIndex> {
        let node_row = anchor
            .row_anchor
            .id
            .as_block_id()
            .is_none()
            .then(|| {
                self.content
                    .projection
                    .materialized_row_for_anchor(anchor.row_anchor)
            })
            .flatten();
        let row = match node_row {
            Some(row) => row,
            None => {
                let row_anchor = self.block_row_anchor_for_content_anchor(lua, width, anchor)?;
                self.content
                    .projection
                    .materialized_row_for_anchor(row_anchor)?
            }
        };
        Some(row.saturating_add(row_offset))
    }

    fn capture_fallback_content_anchor_with_offset(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        top_row: RowIndex,
        viewport_rows: u16,
        mut anchor: TranscriptContentAnchor,
        row_offset: RowIndex,
    ) -> Option<(Option<TranscriptScrollAnchor>, isize)> {
        let anchor_row = self
            .materialized_row_for_content_anchor(lua, width, anchor, row_offset)
            .or_else(|| self.row_for_content_anchor_with_offset(lua, width, anchor, row_offset))?;
        let viewport_rows = RowIndex::from(viewport_rows.max(1));
        let visible_end = top_row.saturating_add(viewport_rows);
        let anchor_window_end = anchor_row.saturating_add(viewport_rows);
        if anchor_row >= visible_end || top_row >= anchor_window_end {
            return None;
        }
        let offset = signed_row_delta(anchor_row, top_row);
        anchor.fallback_row = anchor_row;
        Some((Some(TranscriptScrollAnchor::Content(anchor)), offset))
    }

    fn capture_viewport_anchor_with_offset(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        top_row: RowIndex,
        viewport_rows: u16,
        row_offset: RowIndex,
        fallback: TranscriptScrollAnchor,
    ) {
        let (top_anchor, top_offset_rows) = match fallback {
            TranscriptScrollAnchor::Tail => (Some(TranscriptScrollAnchor::Tail), 0),
            TranscriptScrollAnchor::Content(anchor) => self
                .capture_fallback_content_anchor_with_offset(
                    lua,
                    width,
                    top_row,
                    viewport_rows,
                    anchor,
                    row_offset,
                )
                .or_else(|| {
                    self.content_anchor_at_or_after_row_with_offset(
                        lua,
                        width,
                        top_row,
                        viewport_rows,
                        row_offset,
                    )
                    .and_then(|(anchor, offset)| {
                        self.stable_viewport_anchor(anchor)
                            .then_some((Some(TranscriptScrollAnchor::Content(anchor)), offset))
                    })
                })
                .unwrap_or((Some(TranscriptScrollAnchor::Content(anchor)), 0)),
            TranscriptScrollAnchor::EstimatedRow(_) => self
                .content_anchor_at_or_after_row_with_offset(
                    lua,
                    width,
                    top_row,
                    viewport_rows,
                    row_offset,
                )
                .and_then(|(anchor, offset)| {
                    self.stable_viewport_anchor(anchor)
                        .then_some((Some(TranscriptScrollAnchor::Content(anchor)), offset))
                })
                .unwrap_or((Some(fallback), 0)),
        };
        self.viewport.state.mode = match top_anchor {
            Some(TranscriptScrollAnchor::Tail) => TranscriptViewportMode::Tail,
            Some(TranscriptScrollAnchor::Content(_)) => TranscriptViewportMode::Anchored,
            Some(TranscriptScrollAnchor::EstimatedRow(_)) | None => TranscriptViewportMode::FarSeek,
        };
        self.viewport.state.resolved_anchor =
            top_anchor.map(|top| TranscriptResolvedViewportAnchor {
                top,
                offset_rows: top_offset_rows,
                scroll_top: top_row,
            });
    }

    fn take_viewport_intent(
        &mut self,
        input: TranscriptViewportProjectionInput,
    ) -> TranscriptViewportIntent {
        if let Some(pending) = self.viewport.state.pending_projection.as_ref() {
            return TranscriptViewportIntent {
                intent: pending.intent.clone(),
                hint: pending.hint,
            };
        }
        let intent = if input.follow_tail {
            TranscriptScrollIntent::Tail
        } else if input.width_changed {
            TranscriptScrollIntent::ResizeReflow {
                previous_width: input.previous_width.unwrap_or_default(),
            }
        } else {
            TranscriptScrollIntent::PreserveViewport
        };
        TranscriptViewportIntent { intent, hint: None }
    }

    fn max_scroll_for_total(total_rows: RowIndex, viewport_rows: u16) -> RowIndex {
        total_rows.saturating_sub(RowIndex::from(viewport_rows.max(1)))
    }

    fn scrollbar_fraction_scroll_top(
        numerator: u64,
        denominator: u64,
        total_rows: RowIndex,
        viewport_rows: u16,
    ) -> RowIndex {
        let denominator = denominator.max(1);
        let total_rows = total_rows.max(RowIndex::from(viewport_rows.max(1)));
        let max_scroll = Self::max_scroll_for_total(total_rows, viewport_rows);
        (numerator.min(denominator) as u128)
            .saturating_mul(max_scroll as u128)
            .checked_div(denominator as u128)
            .unwrap_or(0)
            .min(RowIndex::MAX as u128) as RowIndex
    }

    fn clamp_viewport_anchor_offset(offset_rows: isize, viewport_rows: u16) -> isize {
        let max_offset = viewport_rows.saturating_sub(1) as isize;
        offset_rows.clamp(-max_offset, max_offset)
    }

    fn semantic_far_seek_for_intent(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        viewport_rows: u16,
        intent: &TranscriptScrollIntent,
    ) -> TranscriptFarSeekResolution {
        let scroll_top = match intent {
            TranscriptScrollIntent::ScrollbarFraction {
                numerator,
                denominator,
            } => {
                let denominator = (*denominator).max(1);
                if *numerator >= denominator {
                    return TranscriptFarSeekResolution::Unresolved;
                }
                let total_rows = self.total_rows(lua, width);
                Self::scrollbar_fraction_scroll_top(
                    *numerator,
                    denominator,
                    total_rows,
                    viewport_rows,
                )
            }
            TranscriptScrollIntent::ApproximateRowSeek(row) => {
                let total_rows = self.total_rows(lua, width);
                (*row).min(Self::max_scroll_for_total(total_rows, viewport_rows))
            }
            _ => return TranscriptFarSeekResolution::Unresolved,
        };
        self.resolve_semantic_far_seek(lua, width, viewport_rows, scroll_top)
    }

    fn projected_viewport_reached_semantic_tail(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        rows: crate::smelt_edit::MaterializedRows,
        viewport_rows: u16,
        row_offset: RowIndex,
        local_total_rows: RowIndex,
    ) -> bool {
        let visible_rows = RowIndex::from(viewport_rows.max(1));
        if rows.clamped_scroll.saturating_add(visible_rows) < rows.total_rows {
            return false;
        }
        if self.total_count().is_some() {
            let local_scroll = rows.clamped_scroll.saturating_sub(row_offset);
            if !self.projection_covers_persisted_tail()
                || local_scroll.saturating_add(visible_rows) < local_total_rows
            {
                return false;
            }
            return (0..visible_rows).rev().any(|offset| {
                self.row_anchor_at_row_with_offset(
                    lua,
                    width,
                    rows.clamped_scroll.saturating_add(offset),
                    row_offset,
                )
                .is_some_and(|anchor| self.content.projection.height_suffix_is_exact(anchor))
            });
        }
        let row_offset = self.row_offset(width);
        let loaded_rows = self.content.projection.estimated_total_rows(
            lua,
            &mut self.content.transcript.history,
            width,
        );
        let tail_row = row_offset.saturating_add(loaded_rows);
        rows.clamped_scroll.saturating_add(visible_rows) >= tail_row
    }

    fn projected_scroll_state(&self, reached_semantic_tail: bool) -> VerticalScroll {
        if self.viewport.state.mode == TranscriptViewportMode::Tail || reached_semantic_tail {
            VerticalScroll::Tail
        } else {
            VerticalScroll::Pinned
        }
    }

    fn row_for_trace_anchor(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        viewport_rows: u16,
        anchor: TranscriptTraceAnchor,
    ) -> Option<RowIndex> {
        match anchor {
            TranscriptTraceAnchor::Tail => None,
            TranscriptTraceAnchor::EstimatedRow(row) => Some(row),
            TranscriptTraceAnchor::Content {
                record_index,
                node_id,
                row_offset,
                ..
            } => {
                let _ = self.activate_record_window_for(
                    width,
                    viewport_rows,
                    WindowTarget::Holding(record_index),
                );
                self.row_for_anchor(
                    lua,
                    width,
                    TranscriptRowAnchor {
                        id: node_id,
                        row_offset,
                    },
                )
            }
        }
    }

    pub(crate) fn projected_search_match_row(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        viewport_rows: u16,
        matched: TranscriptSearchMatch,
    ) -> Option<RowIndex> {
        self.row_for_search_anchor(
            lua,
            width,
            viewport_rows,
            matched.anchor,
            matched.start_byte_col(),
            None,
        )
    }

    fn row_for_search_anchor(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        viewport_rows: u16,
        anchor: TranscriptSearchAnchor,
        start_byte_col: usize,
        hint: Option<TranscriptProjectionHint>,
    ) -> Option<RowIndex> {
        match anchor {
            TranscriptSearchAnchor::Content(node_anchor) => {
                let _ = self.activate_record_window_for(
                    width,
                    viewport_rows,
                    WindowTarget::Holding(node_anchor.record_index),
                );
                let (hinted_row, prefer_projected_row) = match hint {
                    Some(TranscriptProjectionHint::SearchProjectedRow {
                        width: hint_width,
                        anchor: hint_anchor,
                        start_byte_col: hint_start_byte_col,
                        row,
                        prefer_projected_row,
                    }) if hint_width.max(1) == width.max(1)
                        && hint_anchor == anchor
                        && hint_start_byte_col == start_byte_col =>
                    {
                        (Some(row), prefer_projected_row)
                    }
                    _ => (None, false),
                };
                let anchored_row =
                    self.row_for_node_anchor(lua, width, viewport_rows, node_anchor)?;
                if prefer_projected_row {
                    hinted_row.or(Some(anchored_row))
                } else {
                    Some(anchored_row)
                }
            }
            TranscriptSearchAnchor::EstimatedRow(row) => Some(row),
        }
    }

    fn row_for_viewport_anchor(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        viewport_rows: u16,
        fallback_scroll_top: RowIndex,
    ) -> Option<RowIndex> {
        let Some(anchor) = self.viewport.state.resolved_anchor else {
            return Some(fallback_scroll_top);
        };
        match anchor.top {
            TranscriptScrollAnchor::Tail => Some(fallback_scroll_top),
            TranscriptScrollAnchor::Content(content) => {
                self.row_for_content_anchor(lua, width, viewport_rows, content)
            }
            TranscriptScrollAnchor::EstimatedRow(row) => Some(row),
        }
        .map(|row| {
            add_signed_row(
                row,
                Self::clamp_viewport_anchor_offset(anchor.offset_rows, viewport_rows),
            )
        })
    }

    fn activate_record_window_for_local_delta(
        &mut self,
        width: u16,
        viewport_rows: u16,
        anchor_record: usize,
        rows: isize,
    ) -> bool {
        let Some(active) = self.active_range() else {
            return false;
        };
        if self.total_count().is_none() {
            return false;
        }
        if rows == 0 || anchor_record < active.start.get() || anchor_record >= active.end.get() {
            return false;
        }
        // Three quarters of the window lie the way the delta moves.
        let above = if rows < 0 { 3 } else { 1 };
        self.activate_record_window_for(
            width,
            viewport_rows,
            WindowTarget::Grown {
                record: anchor_record,
                above,
            },
        )
    }

    fn local_delta_needs_record_expansion(
        &self,
        tape: Option<smelt_view::transcript_buf::ExactRowTapeState>,
        viewport_rows: u16,
        rows: isize,
        anchor_record: Option<usize>,
    ) -> bool {
        let (Some(active), Some(total)) = (self.active_range(), self.total_count()) else {
            return false;
        };
        let active_start = active.start.get();
        let active_end = active.end.get();
        // Unmeasured nodes can compress the estimated row tail. Require the semantic
        // anchor to approach the same record edge before rotating the loaded window.
        let record_guard = active_end
            .saturating_sub(active_start)
            .saturating_div(4)
            .max(1);
        let near_record_edge = anchor_record.is_none_or(|record| {
            (rows < 0 && record.saturating_sub(active_start) <= record_guard)
                || (rows > 0 && active_end.saturating_sub(record) <= record_guard)
        });
        if !near_record_edge {
            return false;
        }
        let Some(tape) = tape else {
            return true;
        };
        let target = add_signed_row(tape.rows.clamped_scroll, rows);
        let viewport_rows = RowIndex::from(viewport_rows.max(1));
        let guard_rows = viewport_rows.saturating_mul(TRANSCRIPT_LOCAL_PAGE_GUARD_VIEWPORTS);
        (rows < 0 && active_start > 0 && target <= guard_rows)
            || (rows > 0
                && active_end < total
                && target
                    .saturating_add(viewport_rows)
                    .saturating_add(guard_rows)
                    >= tape.rows.total_rows)
    }

    fn local_delta_scroll_target(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        viewport_rows: u16,
        fallback_scroll_top: RowIndex,
        rows: isize,
    ) -> smelt_view::transcript_buf::ScrollTarget {
        let exact_viewport =
            self.exact_viewport_state(lua, width, viewport_rows)
                .filter(|(exact, tape)| {
                    tape.rows.clamped_scroll.saturating_add(exact.row_offset) == fallback_scroll_top
                });
        if let Some((exact, _)) = exact_viewport {
            self.capture_viewport_anchor_with_offset(
                lua,
                width,
                fallback_scroll_top,
                viewport_rows,
                exact.row_offset,
                TranscriptScrollAnchor::EstimatedRow(fallback_scroll_top),
            );
        }
        let semantic_viewport_matches = self
            .viewport
            .state
            .resolved_anchor
            .is_some_and(|anchor| anchor.scroll_top == fallback_scroll_top);
        let exact_anchor = exact_viewport.and_then(|(_, tape)| tape.top_anchor);
        let (semantic_anchor, semantic_offset_rows) = match self.viewport.state.resolved_anchor {
            Some(TranscriptResolvedViewportAnchor {
                top: TranscriptScrollAnchor::Content(anchor),
                offset_rows,
                ..
            }) if semantic_viewport_matches => (
                Some(anchor),
                Self::clamp_viewport_anchor_offset(offset_rows, viewport_rows),
            ),
            _ => (None, 0),
        };
        let _semantic_anchor_row = semantic_anchor
            .and_then(|anchor| self.row_for_content_anchor(lua, width, viewport_rows, anchor));
        let base = exact_viewport
            .map(|(exact, tape)| tape.rows.clamped_scroll.saturating_add(exact.row_offset))
            .unwrap_or(fallback_scroll_top);
        let anchor_record = semantic_anchor
            .map(|anchor| anchor.record_index)
            .or_else(|| {
                exact_anchor
                    .and_then(|anchor| anchor.block_id())
                    .and_then(|block_id| self.record_index_for_block_id(block_id))
            });
        let needs_record_expansion = self.local_delta_needs_record_expansion(
            exact_viewport.map(|(_, tape)| tape),
            viewport_rows,
            rows,
            anchor_record,
        );
        if needs_record_expansion {
            if let Some(anchor_record) = anchor_record {
                self.activate_record_window_for_local_delta(
                    width,
                    viewport_rows,
                    anchor_record,
                    rows,
                );
            }
        }
        let reanchored_semantic_anchor = semantic_anchor
            .and_then(|anchor| self.stable_row_anchor_for_content_anchor(lua, width, anchor));
        let content_exact_anchor = exact_anchor.filter(|anchor| anchor.block_id().is_some());
        let present_exact_anchor = content_exact_anchor.and_then(|anchor| {
            self.content
                .projection
                .stable_anchor_is_present(lua, &mut self.content.transcript.history, width, anchor)
                .then_some(anchor)
        });
        let semantic_stable_anchor = reanchored_semantic_anchor
            .or_else(|| semantic_anchor.map(|anchor| anchor.row_anchor.into()));
        let use_semantic_offset = semantic_stable_anchor.is_some() && semantic_offset_rows != 0;
        let stable_anchor = if use_semantic_offset {
            semantic_stable_anchor
                .or(present_exact_anchor)
                .or(content_exact_anchor)
                .or(exact_anchor)
        } else {
            present_exact_anchor
                .or(semantic_stable_anchor)
                .or(content_exact_anchor)
                .or(exact_anchor)
        };
        let (stable_row, stable_delta) = if use_semantic_offset
            || (present_exact_anchor.is_none() && semantic_stable_anchor.is_some())
        {
            (
                add_signed_row(base, semantic_offset_rows.saturating_neg()),
                rows.saturating_add(semantic_offset_rows),
            )
        } else {
            (base, rows)
        };
        smelt_view::transcript_buf::ScrollTarget::visible_stable_anchor_delta(
            stable_row,
            stable_anchor,
            stable_delta,
        )
    }

    fn scroll_target_for_intent(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        viewport_rows: u16,
        fallback_scroll_top: RowIndex,
        intent: &TranscriptScrollIntent,
        hint: Option<TranscriptProjectionHint>,
    ) -> (
        smelt_view::transcript_buf::ScrollTarget,
        Option<TranscriptCursorTarget>,
    ) {
        match intent {
            TranscriptScrollIntent::Tail => (
                smelt_view::transcript_buf::ScrollTarget::visible_tail(),
                None,
            ),
            TranscriptScrollIntent::PreserveViewport => {
                let active_record_range = self.active_record_range_key();
                let exact_anchor = self
                    .exact_viewport_state(lua, width, viewport_rows)
                    .filter(|(exact, tape)| {
                        exact.active_record_range == active_record_range
                            && tape.rows.clamped_scroll.saturating_add(exact.row_offset)
                                == fallback_scroll_top
                    })
                    .and_then(|(_, tape)| tape.top_anchor);
                if let Some(anchor) = exact_anchor {
                    return (
                        smelt_view::transcript_buf::ScrollTarget::visible_stable_anchor_delta(
                            fallback_scroll_top,
                            Some(anchor),
                            0,
                        ),
                        None,
                    );
                }
                if let Some(TranscriptResolvedViewportAnchor {
                    top: TranscriptScrollAnchor::Content(anchor),
                    offset_rows,
                    ..
                }) = self.viewport.state.resolved_anchor
                {
                    if let Some(row) =
                        self.row_for_preserved_content_anchor(lua, width, viewport_rows, anchor)
                    {
                        let stable_anchor = self
                            .stable_row_anchor_for_content_anchor(lua, width, anchor)
                            .unwrap_or_else(|| anchor.row_anchor.into());
                        return (
                            smelt_view::transcript_buf::ScrollTarget::visible_stable_anchor_delta(
                                row,
                                Some(stable_anchor),
                                Self::clamp_viewport_anchor_offset(offset_rows, viewport_rows),
                            ),
                            None,
                        );
                    }
                    return (
                        smelt_view::transcript_buf::ScrollTarget::visible_stable_anchor_delta(
                            anchor.fallback_row,
                            Some(anchor.row_anchor.into()),
                            Self::clamp_viewport_anchor_offset(offset_rows, viewport_rows),
                        ),
                        None,
                    );
                }
                if self.total_count().is_some() {
                    let row_offset = self.row_offset(width);
                    if let Some((anchor, offset_rows)) = self
                        .content_anchor_at_or_after_row_with_offset(
                            lua,
                            width,
                            fallback_scroll_top,
                            viewport_rows,
                            row_offset,
                        )
                    {
                        if let Some(row) =
                            self.row_for_preserved_content_anchor(lua, width, viewport_rows, anchor)
                        {
                            let stable_anchor = self
                                .stable_row_anchor_for_content_anchor(lua, width, anchor)
                                .unwrap_or_else(|| anchor.row_anchor.into());
                            return (
                                smelt_view::transcript_buf::ScrollTarget::visible_stable_anchor_delta(
                                    row,
                                    Some(stable_anchor),
                                    Self::clamp_viewport_anchor_offset(offset_rows, viewport_rows),
                                ),
                                None,
                            );
                        }
                    }
                }
                let target = match self.row_for_viewport_anchor(
                    lua,
                    width,
                    viewport_rows,
                    fallback_scroll_top,
                ) {
                    Some(row) => smelt_view::transcript_buf::ScrollTarget::visible_row(row),
                    None => smelt_view::transcript_buf::ScrollTarget::visible_tail(),
                };
                (target, None)
            }
            TranscriptScrollIntent::ResizeReflow { .. } => {
                let target = match self.viewport.state.resolved_anchor {
                    Some(TranscriptResolvedViewportAnchor {
                        top: TranscriptScrollAnchor::Content(anchor),
                        offset_rows,
                        ..
                    }) => {
                        let row = self.row_for_preserved_content_anchor(
                            lua,
                            width,
                            viewport_rows,
                            anchor,
                        );
                        let stable_anchor = row.and_then(|_| {
                            self.stable_row_anchor_for_content_anchor(lua, width, anchor)
                        });
                        match row.zip(stable_anchor) {
                            Some((row, stable_anchor)) => {
                                smelt_view::transcript_buf::ScrollTarget::visible_stable_anchor_delta(
                                    row,
                                    Some(stable_anchor),
                                    Self::clamp_viewport_anchor_offset(offset_rows, viewport_rows),
                                )
                            }
                            None => smelt_view::transcript_buf::ScrollTarget::visible_tail(),
                        }
                    }
                    Some(TranscriptResolvedViewportAnchor {
                        top: TranscriptScrollAnchor::EstimatedRow(row),
                        offset_rows,
                        ..
                    }) => smelt_view::transcript_buf::ScrollTarget::visible_row(add_signed_row(
                        row,
                        Self::clamp_viewport_anchor_offset(offset_rows, viewport_rows),
                    )),
                    Some(TranscriptResolvedViewportAnchor {
                        top: TranscriptScrollAnchor::Tail,
                        offset_rows,
                        ..
                    }) => smelt_view::transcript_buf::ScrollTarget::visible_row(add_signed_row(
                        fallback_scroll_top,
                        Self::clamp_viewport_anchor_offset(offset_rows, viewport_rows),
                    )),
                    None => {
                        smelt_view::transcript_buf::ScrollTarget::visible_row(fallback_scroll_top)
                    }
                };
                (target, None)
            }
            TranscriptScrollIntent::UserDelta { rows } => (
                self.local_delta_scroll_target(
                    lua,
                    width,
                    viewport_rows,
                    fallback_scroll_top,
                    *rows,
                ),
                None,
            ),
            TranscriptScrollIntent::PageDelta { pages } => {
                let rows = pages.saturating_mul(viewport_rows.max(1) as isize);
                (
                    self.local_delta_scroll_target(
                        lua,
                        width,
                        viewport_rows,
                        fallback_scroll_top,
                        rows,
                    ),
                    None,
                )
            }
            TranscriptScrollIntent::ExactContentAnchor(anchor) => {
                let Some(row) = self.row_for_trace_anchor(lua, width, viewport_rows, *anchor)
                else {
                    return (
                        smelt_view::transcript_buf::ScrollTarget::visible_tail(),
                        None,
                    );
                };
                if matches!(*anchor, TranscriptTraceAnchor::EstimatedRow(_)) {
                    self.activate_record_window_covering_approximate_display_row(
                        lua,
                        width,
                        row,
                        viewport_rows,
                    );
                }
                (
                    smelt_view::transcript_buf::ScrollTarget::visible_stable_row_delta(
                        row, None, 0,
                    ),
                    None,
                )
            }
            TranscriptScrollIntent::RevealPosition {
                anchor,
                target_screen_row,
                cursor_position,
            } => {
                let Some(row) = self.row_for_trace_anchor(lua, width, viewport_rows, *anchor)
                else {
                    return (
                        smelt_view::transcript_buf::ScrollTarget::visible_tail(),
                        None,
                    );
                };
                if matches!(*anchor, TranscriptTraceAnchor::EstimatedRow(_)) {
                    self.activate_record_window_covering_approximate_display_row(
                        lua,
                        width,
                        row,
                        viewport_rows,
                    );
                }
                let target_screen_row =
                    (*target_screen_row).min(RowIndex::from(viewport_rows.saturating_sub(1)));
                let requested_row = match anchor {
                    TranscriptTraceAnchor::Content { virtual_row, .. } => *virtual_row,
                    TranscriptTraceAnchor::EstimatedRow(row) => *row,
                    TranscriptTraceAnchor::Tail => row,
                };
                let scroll_target = match anchor {
                    TranscriptTraceAnchor::Content {
                        node_id,
                        row_offset,
                        ..
                    } => smelt_view::transcript_buf::ScrollTarget::visible_stable_row_delta(
                        requested_row,
                        Some(TranscriptRowAnchor {
                            id: *node_id,
                            row_offset: *row_offset,
                        }),
                        -(target_screen_row.min(isize::MAX as RowIndex) as isize),
                    ),
                    TranscriptTraceAnchor::EstimatedRow(_) | TranscriptTraceAnchor::Tail => {
                        smelt_view::transcript_buf::ScrollTarget::visible_row(
                            requested_row.saturating_sub(target_screen_row),
                        )
                    }
                };
                (
                    scroll_target,
                    cursor_position.map(|position| TranscriptCursorTarget::ResolvedPosition {
                        row: position.row,
                        byte_col: position.byte_col,
                    }),
                )
            }
            TranscriptScrollIntent::SearchJump {
                anchor,
                target_screen_row,
                match_start_byte_col,
                match_end_byte_col,
            } => {
                let Some(row) = self.row_for_search_anchor(
                    lua,
                    width,
                    viewport_rows,
                    *anchor,
                    *match_start_byte_col,
                    hint,
                ) else {
                    return (
                        smelt_view::transcript_buf::ScrollTarget::visible_tail(),
                        None,
                    );
                };
                if matches!(*anchor, TranscriptSearchAnchor::EstimatedRow(_)) {
                    self.activate_record_window_covering_approximate_display_row(
                        lua,
                        width,
                        row,
                        viewport_rows,
                    );
                }
                let target_screen_row =
                    (*target_screen_row).min(viewport_rows.saturating_sub(1) as RowIndex);
                let scroll_target = match anchor {
                    TranscriptSearchAnchor::Content(anchor) => {
                        smelt_view::transcript_buf::ScrollTarget::visible_stable_row_delta(
                            row,
                            Some(anchor.row_anchor),
                            -(target_screen_row.min(isize::MAX as RowIndex) as isize),
                        )
                    }
                    TranscriptSearchAnchor::EstimatedRow(_) => {
                        smelt_view::transcript_buf::ScrollTarget::visible_row(
                            row.saturating_sub(target_screen_row),
                        )
                    }
                };
                (
                    scroll_target,
                    Some(TranscriptCursorTarget::Search {
                        anchor: *anchor,
                        start_byte_col: *match_start_byte_col,
                        end_byte_col: *match_end_byte_col,
                    }),
                )
            }
            TranscriptScrollIntent::RevealBlock {
                record_index,
                block_id,
                screen_padding_top,
                cursor,
            } => {
                let Some(reveal) =
                    self.record_block_reveal_position(lua, width, *record_index, 0, viewport_rows)
                else {
                    return (
                        smelt_view::transcript_buf::ScrollTarget::visible_tail(),
                        None,
                    );
                };
                // The window around the block is still loading: resolve once
                // it lands, so the scroll is not clamped to the old window.
                if reveal.block_id != *block_id || self.records.loads.is_pending() {
                    return (
                        smelt_view::transcript_buf::ScrollTarget::visible_tail(),
                        None,
                    );
                }
                let cursor = cursor.map(|cursor| {
                    let at = match cursor {
                        TranscriptRevealCursor::BlockStart { byte_col } => {
                            DocPosition { row: 0, byte_col }
                        }
                        TranscriptRevealCursor::TextStart => self
                            .block_text_start(lua, width, *block_id)
                            .unwrap_or_default(),
                    };
                    TranscriptCursorTarget::BlockPosition {
                        row_anchor: TranscriptRowAnchor {
                            row_offset: reveal.row_anchor.row_offset.saturating_add(at.row),
                            ..reveal.row_anchor
                        },
                        planned_row: reveal.target_row.saturating_add(at.row),
                        byte_col: at.byte_col,
                    }
                });
                let screen_padding_top = (*screen_padding_top).min(isize::MAX as RowIndex) as isize;
                (
                    smelt_view::transcript_buf::ScrollTarget::visible_stable_row_delta(
                        reveal.target_row,
                        Some(reveal.row_anchor),
                        -screen_padding_top,
                    ),
                    cursor,
                )
            }
            TranscriptScrollIntent::RevealFirstRecord { .. } => (
                smelt_view::transcript_buf::ScrollTarget::visible_tail(),
                None,
            ),
            TranscriptScrollIntent::ScrollbarFraction {
                numerator,
                denominator,
            } => {
                let denominator = (*denominator).max(1);
                if *numerator >= denominator {
                    return (
                        smelt_view::transcript_buf::ScrollTarget::visible_tail(),
                        None,
                    );
                }
                let total_rows = self.total_rows(lua, width);
                let row = Self::scrollbar_fraction_scroll_top(
                    *numerator,
                    denominator,
                    total_rows,
                    viewport_rows,
                );
                (
                    smelt_view::transcript_buf::ScrollTarget::visible_row(row),
                    None,
                )
            }
            TranscriptScrollIntent::ApproximateRowSeek(row) => (
                smelt_view::transcript_buf::ScrollTarget::visible_row(*row),
                None,
            ),
        }
    }

    fn resolve_cursor_target(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        row_offset: RowIndex,
        target: TranscriptCursorTarget,
    ) -> Option<DocRange> {
        let (row, start_byte_col, end_byte_col) = match target {
            TranscriptCursorTarget::Search {
                anchor: TranscriptSearchAnchor::Content(anchor),
                start_byte_col,
                end_byte_col,
            } => (
                self.row_for_node_anchor_with_offset(lua, width, anchor.node_row(), row_offset)?,
                start_byte_col,
                end_byte_col,
            ),
            TranscriptCursorTarget::Search {
                anchor: TranscriptSearchAnchor::EstimatedRow(_),
                ..
            } => return None,
            TranscriptCursorTarget::ResolvedPosition { row, byte_col } => (row, byte_col, byte_col),
            TranscriptCursorTarget::BlockPosition {
                row_anchor,
                planned_row,
                byte_col,
            } => (
                self.row_for_anchor_with_offset(lua, width, row_anchor, row_offset)
                    .unwrap_or(planned_row),
                byte_col,
                byte_col,
            ),
        };
        if start_byte_col > end_byte_col {
            return None;
        }
        Some(DocRange {
            start: DocPosition {
                row,
                byte_col: start_byte_col,
            },
            end: DocPosition {
                row,
                byte_col: end_byte_col,
            },
        })
    }

    fn plan_exact_local_delta(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        viewport_rows: u16,
        fallback_scroll_top: RowIndex,
        rows: isize,
    ) -> Option<TranscriptProjectionPlan> {
        let (exact, tape) = self.exact_viewport_state(lua, width, viewport_rows)?;
        if exact.active_record_range != self.active_record_range_key() {
            return None;
        }
        if tape.rows.clamped_scroll.saturating_add(exact.row_offset) != fallback_scroll_top {
            return None;
        }
        let anchor_record = tape
            .top_anchor
            .and_then(|anchor| anchor.block_id())
            .and_then(|block_id| self.record_index_for_block_id(block_id));
        if self.local_delta_needs_record_expansion(Some(tape), viewport_rows, rows, anchor_record) {
            return None;
        }
        let inner = self.content.projection.plan_exact_row_tape_scroll(
            lua,
            &self.content.transcript.history,
            exact.tape,
            width,
            rows,
            viewport_rows,
        )?;
        let local_rows = inner.rows();
        let target_top_anchor = inner.top_anchor();
        if self.total_count().is_some() && rows != 0 {
            let target_anchor_record = target_top_anchor
                .and_then(|anchor| anchor.block_id())
                .and_then(|block_id| self.record_index_for_block_id(block_id));
            if target_anchor_record.is_none()
                || self.local_delta_needs_record_expansion(
                    Some(smelt_view::transcript_buf::ExactRowTapeState {
                        rows: local_rows,
                        top_anchor: target_top_anchor,
                    }),
                    viewport_rows,
                    rows,
                    target_anchor_record,
                )
            {
                return None;
            }
        }
        let total_rows = self.scrollbar_total_rows(width, local_rows.total_rows);
        let reaches_loaded_tail = rows > 0
            && local_rows
                .clamped_scroll
                .saturating_add(RowIndex::from(viewport_rows.max(1)))
                >= local_rows.total_rows
            && self.projection_covers_persisted_tail();
        if reaches_loaded_tail && !self.projection_covers_persisted_tail() {
            return None;
        }
        let repin_at_semantic_tail = reaches_loaded_tail;
        let row_offset = self.row_offset(width);
        let target = local_rows.clamped_scroll.saturating_add(row_offset);
        let scroll_target = if rows == 0 {
            smelt_view::transcript_buf::ScrollTarget::visible_stable_anchor_delta(
                target,
                tape.top_anchor,
                0,
            )
        } else {
            smelt_view::transcript_buf::ScrollTarget::visible_row(target)
        };
        let (trace_frame, trace_started_at) = self
            .start_scroll_trace_frame(width, scroll_target, Some((row_offset, total_rows)))
            .map_or((None, None), |(frame, started_at)| {
                (Some(frame), started_at)
            });
        Some(TranscriptProjectionPlan {
            materialization: TranscriptMaterializationPlan::ExactRowTape(inner),
            row_offset,
            total_rows,
            planned_loaded_rows: local_rows.total_rows,
            requested_scroll: None,
            repin_at_semantic_tail,
            cursor_target: None,
            scroll_anchor: TranscriptScrollAnchor::EstimatedRow(target),
            width,
            viewport_rows,
            trace_frame,
            trace_started_at,
        })
    }

    pub(crate) fn plan_viewport_projection_measured(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        input: TranscriptViewportProjectionInput,
        viewport_rows: u16,
    ) -> Result<TranscriptProjectionPlan, TranscriptProjectionPending> {
        let _perf = smelt_perf::perf::begin("transcript:plan_viewport_projection");
        #[cfg(test)]
        {
            self.viewport.projection_count = self.viewport.projection_count.saturating_add(1);
        }
        self.begin_width_change(width);
        self.fit_memory_budget_to_viewport(width, viewport_rows);
        self.sync_row_hints(width);
        let previous_top_anchor = self.viewport.state.resolved_anchor.map(|anchor| anchor.top);
        let deferred_projection = self.viewport.state.pending_projection.clone();
        let active_record_range_before = deferred_projection
            .as_ref()
            .map(|pending| pending.active_record_range_before)
            .unwrap_or_else(|| Self::trace_record_range(self.active_range()));
        let pending_intent = self.take_viewport_intent(input);
        let mut intent = pending_intent.intent;
        if matches!(intent, TranscriptScrollIntent::ResizeReflow { .. }) {
            self.reflow_viewport_anchor(lua, width);
        }
        if let TranscriptScrollIntent::RevealFirstRecord {
            screen_padding_top,
            cursor,
        } = &intent
        {
            let screen_padding_top = *screen_padding_top;
            let cursor = *cursor;
            if let Some(reveal) = self.record_block_reveal_position(lua, width, 0, 0, viewport_rows)
            {
                intent = TranscriptScrollIntent::RevealBlock {
                    record_index: 0,
                    block_id: reveal.block_id,
                    screen_padding_top,
                    cursor,
                };
                if let Some(pending) = self.viewport.state.pending_projection.as_mut() {
                    pending.intent = intent.clone();
                }
                if let Some(trace) = self.viewport.trace.as_mut() {
                    trace.replace_pending_intent(intent.clone());
                }
            }
        }
        let preserve_anchor_intent = matches!(
            intent,
            TranscriptScrollIntent::PreserveViewport | TranscriptScrollIntent::ResizeReflow { .. }
        );
        let local_delta_rows = match &intent {
            TranscriptScrollIntent::PreserveViewport => Some(0),
            TranscriptScrollIntent::UserDelta { rows } => Some(*rows),
            TranscriptScrollIntent::PageDelta { pages } => {
                Some(pages.saturating_mul(viewport_rows.max(1) as isize))
            }
            _ => None,
        };
        let projection_fallback_scroll_top = local_delta_rows
            .and_then(|rows| {
                self.viewport
                    .state
                    .pending_projection
                    .as_ref()
                    .and_then(|pending| pending.local_scroll_top)
                    .map(|target| add_signed_row(target, rows.saturating_neg()))
            })
            .unwrap_or(input.fallback_scroll_top);
        let preserve_previous_content_anchor = preserve_anchor_intent
            || matches!(
                intent,
                TranscriptScrollIntent::UserDelta { .. } | TranscriptScrollIntent::PageDelta { .. }
            );
        let preserve_anchor_outside_active_window = matches!(
            (&intent, self.viewport.state.resolved_anchor),
            (
                TranscriptScrollIntent::PreserveViewport,
                Some(TranscriptResolvedViewportAnchor {
                    top: TranscriptScrollAnchor::Content(anchor),
                    ..
                })
            ) if self.total_count().is_some()
                && !self.active_range().is_some_and(|range| {
                range.start.get() <= anchor.record_index
                    && anchor.record_index < range.end.get()
            })
        );
        if let Some(rows) = local_delta_rows.filter(|_| !preserve_anchor_outside_active_window) {
            if let Some(mut plan) = self.plan_exact_local_delta(
                lua,
                width,
                viewport_rows,
                projection_fallback_scroll_top,
                rows,
            ) {
                if preserve_anchor_intent {
                    if let Some(anchor @ TranscriptScrollAnchor::Content(_)) = self
                        .viewport
                        .state
                        .resolved_anchor
                        .map(|anchor| anchor.top)
                        .or(previous_top_anchor)
                    {
                        plan.scroll_anchor = anchor;
                    }
                }
                if let Some(trace_frame) = plan.trace_frame.as_mut() {
                    trace_frame.active_record_range_before = active_record_range_before;
                }
                return Ok(plan);
            }
        }
        let behavior = Self::intent_behavior(&intent);
        let semantic_far_seek =
            self.semantic_far_seek_for_intent(lua, width, viewport_rows, &intent);
        let unresolved_far_seek = matches!(semantic_far_seek, TranscriptFarSeekResolution::Loading);
        let (scroll_target, cursor_target) = match semantic_far_seek {
            TranscriptFarSeekResolution::Resolved(far_seek) => (
                smelt_view::transcript_buf::ScrollTarget::visible_stable_row_delta(
                    far_seek.scroll_top,
                    Some(far_seek.row_anchor),
                    0,
                ),
                None,
            ),
            TranscriptFarSeekResolution::Loading | TranscriptFarSeekResolution::Unresolved => self
                .scroll_target_for_intent(
                    lua,
                    width,
                    viewport_rows,
                    projection_fallback_scroll_top,
                    &intent,
                    pending_intent.hint,
                ),
        };
        let unresolved_command_target = matches!(
            intent,
            TranscriptScrollIntent::ExactContentAnchor(_)
                | TranscriptScrollIntent::RevealPosition { .. }
                | TranscriptScrollIntent::SearchJump { .. }
                | TranscriptScrollIntent::RevealBlock { .. }
                | TranscriptScrollIntent::RevealFirstRecord { .. }
        ) && matches!(
            scroll_target,
            smelt_view::transcript_buf::ScrollTarget::Visible(
                smelt_view::transcript_buf::ScrollAnchor::Tail
            )
        ) && self.window_load_is_pending();
        let unresolved_local_delta = matches!(
            intent,
            TranscriptScrollIntent::UserDelta { .. } | TranscriptScrollIntent::PageDelta { .. }
        ) && self.records.loads.is_pending();
        let unresolved_preserve = preserve_anchor_intent && self.window_load_is_pending();
        if unresolved_command_target
            || unresolved_local_delta
            || unresolved_far_seek
            || unresolved_preserve
        {
            if self.viewport.state.pending_projection.is_none() {
                self.viewport.state.pending_projection = deferred_projection.or_else(|| {
                    Some(PendingTranscriptProjection {
                        intent: intent.clone(),
                        restore: TranscriptProjectionRestore::default(),
                        local_scroll_top: None,
                        hint: pending_intent.hint,
                        active_record_range_before,
                    })
                });
            }
            let pending = if unresolved_command_target {
                TranscriptProjectionPending::CommandTarget
            } else if unresolved_local_delta {
                TranscriptProjectionPending::LocalDelta
            } else if unresolved_far_seek {
                TranscriptProjectionPending::FarSeek
            } else {
                TranscriptProjectionPending::PreserveViewport
            };
            return Err(pending);
        }
        if self.scroll_trace_enabled() && !self.scroll_trace_has_pending_input() {
            self.set_next_scroll_trace_input(TranscriptScrollTraceRenderInput {
                input_event_or_tick: "render_frame".to_string(),
                scroll_intent: intent.clone(),
                window_scroll_before: self
                    .last_traced_resolved_scroll_top()
                    .unwrap_or(input.fallback_scroll_top),
                window_scroll_after_input: input.fallback_scroll_top,
            });
        }
        let mut plan = match self.plan_window_projection(
            lua,
            width,
            scroll_target,
            viewport_rows,
            TranscriptProjectionOptions {
                repin_at_semantic_tail: behavior.repin_at_semantic_tail,
            },
        ) {
            Ok(plan) => plan,
            Err(error) => {
                if self.viewport.state.pending_projection.is_none() {
                    self.viewport.state.pending_projection = deferred_projection.or_else(|| {
                        Some(PendingTranscriptProjection {
                            intent: intent.clone(),
                            restore: TranscriptProjectionRestore::default(),
                            local_scroll_top: None,
                            hint: pending_intent.hint,
                            active_record_range_before,
                        })
                    });
                }
                return Err(error);
            }
        };
        if preserve_previous_content_anchor {
            if let Some(anchor @ TranscriptScrollAnchor::Content(_)) = self
                .viewport
                .state
                .resolved_anchor
                .map(|anchor| anchor.top)
                .or(previous_top_anchor)
            {
                plan.scroll_anchor = anchor;
            }
        }
        plan.cursor_target = cursor_target;
        if let Some(trace_frame) = plan.trace_frame.as_mut() {
            trace_frame.active_record_range_before = active_record_range_before;
        }
        Ok(plan)
    }

    #[cfg(test)]
    pub(crate) fn plan_projection_measured(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        scroll_target: smelt_view::transcript_buf::ScrollTarget,
        viewport_rows: u16,
    ) -> Result<TranscriptProjectionPlan, TranscriptProjectionPending> {
        self.plan_window_projection(
            lua,
            width,
            scroll_target,
            viewport_rows,
            TranscriptProjectionOptions {
                repin_at_semantic_tail: false,
            },
        )
    }

    fn plan_window_projection(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        scroll_target: smelt_view::transcript_buf::ScrollTarget,
        viewport_rows: u16,
        options: TranscriptProjectionOptions,
    ) -> Result<TranscriptProjectionPlan, TranscriptProjectionPending> {
        self.sync_row_hints(width);
        let _perf = smelt_perf::perf::begin("transcript:plan_window_projection");
        let scroll_anchor = self.scroll_anchor_for_projection_target(scroll_target);
        match scroll_target {
            smelt_view::transcript_buf::ScrollTarget::Visible(
                smelt_view::transcript_buf::ScrollAnchor::ExactRow(row),
            ) => {
                self.activate_record_window_covering_approximate_display_row(
                    lua,
                    width,
                    row,
                    viewport_rows,
                );
                if self.window_load_is_pending() {
                    return Err(TranscriptProjectionPending::FarSeek);
                }
            }
            smelt_view::transcript_buf::ScrollTarget::Visible(
                smelt_view::transcript_buf::ScrollAnchor::StableRowDelta { .. },
            ) => {}
            smelt_view::transcript_buf::ScrollTarget::Visible(
                smelt_view::transcript_buf::ScrollAnchor::Tail,
            ) => {
                let _perf = smelt_perf::perf::begin("transcript:sparse:activate_tail_window");
                if self.ensure_tail_record_window(width, viewport_rows) {
                    return Err(TranscriptProjectionPending::TailRecordWindow);
                }
            }
        }
        let mut row_offset = self.row_offset(width);
        let viewport_row_count = RowIndex::from(viewport_rows.max(1));
        let projection_covers_persisted_tail = self.projection_covers_persisted_tail();
        let requested_scroll = match scroll_target {
            smelt_view::transcript_buf::ScrollTarget::Visible(
                smelt_view::transcript_buf::ScrollAnchor::ExactRow(row),
            ) => Some(row),
            smelt_view::transcript_buf::ScrollTarget::Visible(
                smelt_view::transcript_buf::ScrollAnchor::StableRowDelta { .. }
                | smelt_view::transcript_buf::ScrollAnchor::Tail,
            ) => None,
        };
        let local_target = match scroll_target {
            smelt_view::transcript_buf::ScrollTarget::Visible(
                smelt_view::transcript_buf::ScrollAnchor::ExactRow(row),
            ) => smelt_view::transcript_buf::ScrollTarget::visible_row(
                row.saturating_sub(row_offset),
            ),
            smelt_view::transcript_buf::ScrollTarget::Visible(
                smelt_view::transcript_buf::ScrollAnchor::StableRowDelta { row, anchor, delta },
            ) => smelt_view::transcript_buf::ScrollTarget::visible_stable_anchor_delta(
                row.saturating_sub(row_offset),
                anchor,
                delta,
            ),
            smelt_view::transcript_buf::ScrollTarget::Visible(
                smelt_view::transcript_buf::ScrollAnchor::Tail,
            ) => smelt_view::transcript_buf::ScrollTarget::visible_tail(),
        };
        let mut inner = self.content.projection.plan_projection(
            lua,
            &mut self.content.transcript.history,
            width,
            local_target,
            viewport_rows,
        );
        let mut loaded_rows = inner.total_rows();
        if loaded_rows < viewport_row_count && self.observe_underfilled_window(width) {
            row_offset = self.row_offset(width);
        }
        let mut total_rows = {
            let _perf = smelt_perf::perf::begin("transcript:sparse:scrollbar_total_rows");
            self.scrollbar_total_rows(width, loaded_rows)
        };
        let target_reaches_tail = match scroll_target {
            smelt_view::transcript_buf::ScrollTarget::Visible(
                smelt_view::transcript_buf::ScrollAnchor::Tail,
            ) => true,
            smelt_view::transcript_buf::ScrollTarget::Visible(
                smelt_view::transcript_buf::ScrollAnchor::ExactRow(row),
            ) => row >= total_rows.saturating_sub(viewport_row_count),
            smelt_view::transcript_buf::ScrollTarget::Visible(
                smelt_view::transcript_buf::ScrollAnchor::StableRowDelta { .. },
            ) => false,
        };
        if target_reaches_tail && projection_covers_persisted_tail {
            let planned_as_tail = matches!(
                local_target,
                smelt_view::transcript_buf::ScrollTarget::Visible(
                    smelt_view::transcript_buf::ScrollAnchor::Tail
                )
            );
            if !planned_as_tail && options.repin_at_semantic_tail {
                inner = self.content.projection.plan_projection(
                    lua,
                    &mut self.content.transcript.history,
                    width,
                    smelt_view::transcript_buf::ScrollTarget::visible_tail(),
                    viewport_rows,
                );
                loaded_rows = inner.total_rows();
                total_rows = self.scrollbar_total_rows(width, loaded_rows);
            }
        }
        let materialization = TranscriptMaterializationPlan::Loaded(inner);
        let (trace_frame, trace_started_at) = self
            .start_scroll_trace_frame(width, scroll_target, None)
            .map_or((None, None), |(frame, started_at)| {
                (Some(frame), started_at)
            });
        Ok(TranscriptProjectionPlan {
            materialization,
            row_offset,
            total_rows,
            planned_loaded_rows: loaded_rows,
            requested_scroll,
            repin_at_semantic_tail: options.repin_at_semantic_tail,
            cursor_target: None,
            scroll_anchor,
            width,
            viewport_rows,
            trace_frame,
            trace_started_at,
        })
    }

    fn applied_viewport(
        &self,
        rows: crate::smelt_edit::MaterializedRows,
        viewport_rows: u16,
        scroll_state: VerticalScroll,
        cursor_range: Option<DocRange>,
    ) -> AppliedTranscriptViewport {
        debug_assert!(
            rows.covers_viewport(rows.clamped_scroll, viewport_rows.max(1)),
            "applied transcript viewport {}..{} escaped exact backing {:?}",
            rows.clamped_scroll,
            rows.viewport_range(rows.clamped_scroll, viewport_rows.max(1))
                .end,
            rows.materialized_range(),
        );
        AppliedTranscriptViewport {
            materialized_rows: rows,
            #[cfg(test)]
            top_anchor: self
                .viewport
                .state
                .resolved_anchor
                .map(|anchor| Self::trace_anchor(anchor.top)),
            scroll_state,
            cursor_range,
        }
    }

    pub(crate) fn project_applied_viewport(
        &mut self,
        lua: &LuaRuntime,
        buf: &mut Buffer,
        theme: &Theme,
        plan: TranscriptProjectionPlan,
    ) -> AppliedTranscriptViewport {
        let TranscriptProjectionPlan {
            materialization,
            row_offset,
            total_rows,
            planned_loaded_rows,
            requested_scroll,
            repin_at_semantic_tail,
            cursor_target,
            scroll_anchor,
            width,
            viewport_rows,
            trace_frame,
            trace_started_at,
        } = plan;
        let mut trace_ctx = TranscriptScrollTraceFinishContext {
            width,
            row_offset,
            viewport_rows,
            trace_frame,
            trace_started_at,
        };
        let mut rows = match materialization {
            TranscriptMaterializationPlan::ExactRowTape(exact) => self
                .content
                .projection
                .apply_exact_row_tape_scroll(buf, exact)
                .expect("exact transcript row tape changed before frame application"),
            TranscriptMaterializationPlan::Loaded(inner) => self
                .content
                .projection
                .project_planned(lua, buf, &mut self.content.transcript.history, theme, inner),
        };
        let mut exact_rows = rows;
        let local_total_rows = rows.total_rows;
        let mut row_offset = row_offset;
        let mut total_rows = total_rows
            .saturating_sub(planned_loaded_rows)
            .saturating_add(local_total_rows);
        self.observe_projected_heights();
        // A block can shrink after planning (for example, a streaming reply).
        if local_total_rows < RowIndex::from(viewport_rows.max(1))
            && self.observe_underfilled_window(width)
        {
            row_offset = self.row_offset(width);
            total_rows = self.scrollbar_total_rows(width, local_total_rows);
            trace_ctx.row_offset = row_offset;
        }
        rows.clamped_scroll = rows.clamped_scroll.saturating_add(row_offset);
        rows.row_base = rows.row_base.saturating_add(row_offset);
        let viewport_rows_count = RowIndex::from(viewport_rows.max(1));
        rows.total_rows = total_rows.max(minimum_materialized_total_rows(
            rows.row_base,
            rows.clamped_scroll,
            viewport_rows,
        ));
        if let Some(requested) = requested_scroll {
            let requested = requested.min(rows.total_rows.saturating_sub(viewport_rows_count));
            if rows.covers_viewport(requested, viewport_rows.max(1)) {
                rows.clamped_scroll = requested;
            }
        }
        debug_assert!(
            rows.covers_viewport(rows.clamped_scroll, viewport_rows.max(1)),
            "planned transcript viewport {}..{} escaped exact backing {:?}",
            rows.clamped_scroll,
            rows.viewport_range(rows.clamped_scroll, viewport_rows.max(1))
                .end,
            rows.materialized_range(),
        );
        exact_rows.clamped_scroll = rows
            .clamped_scroll
            .checked_sub(row_offset)
            .expect("global transcript scroll must include its row offset");
        debug_assert!(exact_rows.covers_viewport(exact_rows.clamped_scroll, viewport_rows.max(1)));
        let exact_tape = self
            .content
            .projection
            .exact_row_tape_handle(exact_rows)
            .expect("projected transcript rows must belong to the current exact row tape");
        let cursor_range = cursor_target
            .and_then(|target| self.resolve_cursor_target(lua, width, row_offset, target))
            .filter(|range| rows.contains_abs_row(range.start.row));
        self.capture_viewport_anchor_with_offset(
            lua,
            width,
            rows.clamped_scroll,
            viewport_rows,
            row_offset,
            scroll_anchor,
        );
        self.viewport.state.navigation_anchor = self
            .content_anchor_at_or_after_row_with_offset(
                lua,
                width,
                rows.clamped_scroll,
                viewport_rows,
                row_offset,
            )
            .map(|(anchor, _)| anchor.into());
        let active_record_range = self
            .active_range()
            .map(|range| (range.start.get(), range.end.get()));
        self.sync_extent();
        let extent_generation = self.extent.generation();
        self.viewport.state.exact_viewport = Some(TranscriptExactViewport {
            tape: exact_tape,
            width,
            row_offset,
            global_total_rows: rows.total_rows,
            active_record_range,
            extent_generation,
        });
        let (first_row, anchors) = self.content.projection.materialized_row_anchors();
        self.viewport.state.presented_rows = TranscriptPresentedRows {
            first_row: first_row.saturating_add(row_offset),
            row_offset,
            anchors,
        };
        self.clear_pending_projection();
        let reached_semantic_tail = repin_at_semantic_tail
            && self.projected_viewport_reached_semantic_tail(
                lua,
                width,
                rows,
                viewport_rows,
                row_offset,
                local_total_rows,
            );
        let scroll_state = self.projected_scroll_state(reached_semantic_tail);
        if matches!(scroll_state, VerticalScroll::Tail) {
            self.viewport.state.needs_tail_repin = false;
        }
        self.finish_scroll_trace_frame(lua, rows, &mut trace_ctx);
        self.applied_viewport(rows, viewport_rows, scroll_state, cursor_range)
    }

    #[cfg(test)]
    pub(crate) fn project_planned(
        &mut self,
        lua: &LuaRuntime,
        buf: &mut Buffer,
        theme: &Theme,
        plan: TranscriptProjectionPlan,
    ) -> crate::smelt_edit::MaterializedRows {
        self.project_applied_viewport(lua, buf, theme, plan)
            .materialized_rows
    }

    pub(crate) fn exact_or_gap_display_rows_for_range(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        theme: &Theme,
        start: crate::smelt_edit::RowIndex,
        count: crate::smelt_edit::RowIndex,
    ) -> crate::smelt_edit::DisplayRows {
        let row_offset = self.row_offset(width);
        let end = start.saturating_add(count);
        if count == 0 || end <= start {
            return DisplayRows::empty();
        }
        let mut rows = Vec::new();
        if start < row_offset {
            let prefix_end = end.min(row_offset);
            rows.extend(inert_sparse_gap_rows(prefix_end.saturating_sub(start)));
            if end <= row_offset {
                return DisplayRows { rows };
            }
        }
        let loaded_rows = self.content.projection.estimated_total_rows(
            lua,
            &mut self.content.transcript.history,
            width,
        );
        let loaded_end = row_offset.saturating_add(loaded_rows);
        if start >= loaded_end {
            return DisplayRows {
                rows: inert_sparse_gap_rows(count),
            };
        }
        let local_start = start.saturating_sub(row_offset);
        let local_end = end.saturating_sub(row_offset).min(loaded_rows);
        let mut loaded = self.content.projection.display_rows_for_range(
            lua,
            &mut self.content.transcript.history,
            width,
            theme,
            local_start..local_end,
        );
        rows.append(&mut loaded.rows);
        if end > loaded_end {
            rows.extend(inert_sparse_gap_rows(end.saturating_sub(loaded_end)));
        }
        DisplayRows { rows }
    }

    pub(crate) fn search_matches_for_row_range(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        theme: &Theme,
        start: RowIndex,
        count: RowIndex,
        query: &str,
    ) -> Vec<TranscriptSearchMatch> {
        if query.is_empty() || count == 0 {
            return Vec::new();
        }
        let display = self.exact_or_gap_display_rows_for_range(lua, width, theme, start, count);
        let mut matches = Vec::new();
        let mut current_node = None;
        let mut match_ordinal = 0;
        for (offset, row) in display.rows.iter().enumerate() {
            let row_index = start.saturating_add(offset as RowIndex);
            let anchor = self.search_anchor_at_row(lua, width, row_index);
            match anchor {
                TranscriptSearchAnchor::Content(anchor) => {
                    let node = (anchor.record_index, anchor.block_id, anchor.node_index);
                    if current_node != Some(node) {
                        current_node = Some(node);
                        match_ordinal = 0;
                    }
                }
                TranscriptSearchAnchor::EstimatedRow(_) => {
                    current_node = None;
                    match_ordinal = 0;
                }
            }
            for range in crate::smelt_edit::display_row_matches(row, row_index, query) {
                matches.push(TranscriptSearchMatch::new(range, anchor, match_ordinal));
                match_ordinal = match_ordinal.saturating_add(1);
            }
        }
        matches
    }

    pub(crate) fn node_metadata_at_row(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        row: crate::smelt_edit::RowIndex,
    ) -> Option<smelt_view::transcript_buf::TranscriptNodeRow> {
        let local_row = self.exact_loaded_row_for_virtual_content_row(lua, width, row)?;
        self.content
            .projection
            .node_metadata_at_row(lua, &mut self.content.transcript.history, width, local_row)
            .map(|node| self.offset_node_row(width, node))
    }

    #[cfg(test)]
    pub(crate) fn row_anchor_at_row(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        row: crate::smelt_edit::RowIndex,
    ) -> Option<TranscriptRowAnchor> {
        let row_offset = self.row_offset(width);
        self.row_anchor_at_row_with_offset(lua, width, row, row_offset)
    }

    fn row_anchor_at_row_with_offset(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        row: crate::smelt_edit::RowIndex,
        row_offset: RowIndex,
    ) -> Option<TranscriptRowAnchor> {
        let local_row = row.checked_sub(row_offset)?;
        if let Some(anchor) = self.content.projection.materialized_row_anchor(local_row) {
            return Some(anchor);
        }
        let local_row =
            self.exact_loaded_row_for_virtual_content_row_with_offset(lua, width, row, row_offset)?;
        self.content.projection.row_anchor_at_row(
            lua,
            &mut self.content.transcript.history,
            width,
            local_row,
        )
    }

    pub(crate) fn row_for_anchor(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        anchor: TranscriptRowAnchor,
    ) -> Option<crate::smelt_edit::RowIndex> {
        let row_offset = self.row_offset(width);
        self.row_for_anchor_with_offset(lua, width, anchor, row_offset)
    }

    fn row_for_anchor_with_offset(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        anchor: TranscriptRowAnchor,
        row_offset: RowIndex,
    ) -> Option<crate::smelt_edit::RowIndex> {
        self.content
            .projection
            .row_for_anchor(lua, &mut self.content.transcript.history, width, anchor)
            .map(|row| row.saturating_add(row_offset))
    }

    /// `position` with the content there, to find it again once rows move.
    pub(super) fn mark_position(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        position: crate::smelt_edit::DocPosition,
    ) -> PositionMark {
        PositionMark {
            shown: position,
            at: self.content_position(lua, width, position),
        }
    }

    /// Where the content of `mark` is now; where it was shown when it has
    /// no content.
    pub(super) fn position_of_mark(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        mark: PositionMark,
    ) -> crate::smelt_edit::DocPosition {
        let Some(at) = mark.at else {
            return mark.shown;
        };
        if let Some(position) = self.reflowed_position(lua, width, at) {
            return position;
        }
        crate::smelt_edit::DocPosition {
            row: self.content_row(lua, width, at),
            byte_col: at.byte_col,
        }
    }

    /// `marks` with the content at each, to find them again once rows move.
    pub(super) fn mark_view(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        marks: crate::smelt_edit::DocMarks,
    ) -> ViewMarks {
        Marks::of(marks).map(|position| self.mark_position(lua, width, position))
    }

    /// Where the content of `marks` is now.
    pub(super) fn position_of_view_marks(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        marks: ViewMarks,
    ) -> crate::smelt_edit::DocMarks {
        marks
            .map(|mark| self.position_of_mark(lua, width, mark))
            .into_doc(crate::smelt_edit::DocPosition::default())
    }

    /// The text offset of `position` in its block at `width`, the width of
    /// the active layout.
    fn block_text_offset_of(
        &self,
        width: u16,
        position: ContentPosition,
    ) -> Option<BlockTextOffset> {
        let anchor = position.anchor?;
        let block_id = anchor.row_anchor.id.as_block_id()?;
        let history = &self.content.transcript.history;
        let text = self
            .content
            .projection
            .block_text_position_for_anchor(history, anchor.row_anchor)?;
        if text.rows_above_text > 0 {
            return None;
        }
        self.content.projection.block_text_offset(
            history,
            width,
            block_id,
            crate::smelt_edit::DocPosition {
                row: text.row,
                byte_col: position.byte_col,
            },
        )
    }

    /// Where `position` is at `width` by its text offset, while its record
    /// is loaded.
    fn reflowed_position(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        position: ContentPosition,
    ) -> Option<crate::smelt_edit::DocPosition> {
        let offset = position.text_offset?;
        let block_id = position.anchor?.row_anchor.id.as_block_id()?;
        let loaded = self
            .active_range()
            .is_none_or(|active| (active.start.get()..active.end.get()).contains(&position.record));
        if !loaded {
            return None;
        }
        let history = &mut self.content.transcript.history;
        let projection = &mut self.content.projection;
        let text =
            projection.block_position_for_text_offset(lua, history, width, block_id, offset)?;
        let anchor = projection.row_anchor_for_block(lua, history, width, block_id, text.row)?;
        let row = projection.row_for_anchor(lua, history, width, anchor)?;
        Some(crate::smelt_edit::DocPosition {
            row: row.saturating_add(self.row_offset(width)),
            byte_col: text.byte_col,
        })
    }

    pub(super) fn search_range_anchor(
        &mut self,
        matched: TranscriptSearchMatch,
        query: String,
    ) -> TranscriptSearchRangeAnchor {
        TranscriptSearchRangeAnchor {
            anchor: matched.anchor,
            match_ordinal: matched.match_ordinal,
            query,
            start_byte_col: matched.start_byte_col(),
            end_byte_col: matched.end_byte_col(),
            fallback_range: matched.range,
        }
    }

    pub(super) fn resolve_search_range_anchor(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        theme: &Theme,
        anchor: TranscriptSearchRangeAnchor,
    ) -> TranscriptSearchMatch {
        if let TranscriptSearchAnchor::Content(target) = anchor.anchor {
            if !self.content.transcript.history.contains(target.block_id) {
                let _ = self.activate_record_window_for(
                    width,
                    20,
                    WindowTarget::Holding(target.record_index),
                );
            }
            let layout = self.materialize_exact_loaded_search_layout_for_blocks(
                lua,
                width,
                &[target.block_id.get()],
            );
            for entry in layout.entries {
                let matches = self.search_matches_for_row_range(
                    lua,
                    width,
                    theme,
                    entry.first_row,
                    entry.rows,
                    &anchor.query,
                );
                if let Some(matched) = matches.into_iter().find(|matched| {
                    let TranscriptSearchAnchor::Content(candidate) = matched.anchor else {
                        return false;
                    };
                    candidate.record_index == target.record_index
                        && candidate.block_id == target.block_id
                        && candidate.node_index == target.node_index
                        && matched.match_ordinal == anchor.match_ordinal
                }) {
                    return matched;
                }
            }
        }

        let row = self
            .row_for_search_anchor(lua, width, 20, anchor.anchor, anchor.start_byte_col, None)
            .unwrap_or(anchor.fallback_range.start.row);
        let range = crate::smelt_edit::DocRange {
            start: crate::smelt_edit::DocPosition {
                row,
                byte_col: anchor.start_byte_col,
            },
            end: crate::smelt_edit::DocPosition {
                row,
                byte_col: anchor.end_byte_col,
            },
        };
        TranscriptSearchMatch::new(range, anchor.anchor, anchor.match_ordinal)
    }

    pub(crate) fn fold_node_at_row(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        row: crate::smelt_edit::RowIndex,
        action: smelt_view::transcript_buf::FoldAction,
        activation: smelt_view::transcript_buf::FoldActivation,
    ) -> bool {
        let Some(local_row) = self.exact_loaded_row_for_virtual_content_row(lua, width, row) else {
            return false;
        };
        self.content.projection.fold_node_at_row(
            lua,
            &mut self.content.transcript.history,
            width,
            smelt_view::transcript_buf::FoldAtRow {
                row: local_row,
                action,
                activation,
            },
        )
    }

    pub(crate) fn prepare_layout(&mut self, lua: &LuaRuntime, width: u16) {
        self.content
            .projection
            .prepare_layout(lua, &mut self.content.transcript.history, width);
    }

    pub(crate) fn fold_node(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        id: smelt_view::transcript_scene::RenderNodeId,
        action: smelt_view::transcript_buf::FoldAction,
    ) -> bool {
        self.prepare_layout(lua, width);
        self.content
            .projection
            .fold_node(&self.content.transcript.history, id, action)
    }

    pub(crate) fn fold_all(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        action: smelt_view::transcript_buf::FoldAction,
    ) -> bool {
        let _perf = smelt_perf::perf::begin("transcript:fold_all");
        self.prepare_layout(lua, width);
        self.content
            .projection
            .fold_all(&self.content.transcript.history, action)
    }

    pub(crate) fn fold_block_kind(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        kind: &str,
        action: smelt_view::transcript_buf::FoldAction,
    ) -> bool {
        self.prepare_layout(lua, width);
        self.content
            .projection
            .fold_block_kind(&self.content.transcript.history, kind, action)
    }

    /// Copies `range`. A range reaching past the loaded window is copied one
    /// window of records at a time, then the window is put back.
    pub(crate) fn copy_range(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        theme: &Theme,
        range: crate::smelt_edit::DocRange,
        markdown: crate::smelt_edit::BlockMarkdown,
    ) -> Option<crate::smelt_edit::CopyOutput> {
        let row_offset = self.row_offset(width);
        let loaded_rows = self.content.projection.estimated_total_rows(
            lua,
            &mut self.content.transcript.history,
            width,
        );
        let loaded = row_offset..row_offset.saturating_add(loaded_rows);
        if loaded.contains(&range.start.row) && range.last_selected_row() < loaded.end {
            return Some(self.copy_loaded_range(lua, width, theme, range, markdown));
        }
        self.copy_across_windows(lua, width, theme, range, markdown)
            .map(crate::smelt_edit::CopyOutput::same)
    }

    /// Copies `range` window by window, then puts the window back. `None`
    /// when the records cannot be read now.
    fn copy_across_windows(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        theme: &Theme,
        range: crate::smelt_edit::DocRange,
        markdown: crate::smelt_edit::BlockMarkdown,
    ) -> Option<String> {
        let _perf = smelt_perf::perf::begin("transcript:copy_across_windows");
        let original = self.active_range()?;
        self.content.transcript.history.stored_layout()?;
        let start = self.content_position(lua, width, range.start)?;
        let end = self.content_position(lua, width, range.copy_end())?;
        let copied = self.copy_windows(lua, width, theme, start, end, markdown);
        self.show_records(original);
        copied
    }

    /// Copies from `start` to `end`, one window of records at a time. Each
    /// window starts at the node the window before it did not finish, so no
    /// node is cut.
    fn copy_windows(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        theme: &Theme,
        start: ContentPosition,
        end: ContentPosition,
        markdown: crate::smelt_edit::BlockMarkdown,
    ) -> Option<String> {
        let total = self.total_count()?;
        let mut copied = smelt_buffer::copy::CopyRangeAccumulator::new(markdown);
        let mut from = start;
        loop {
            if !self.show_records_from(from.record) {
                return None;
            }
            let history = &mut self.content.transcript.history;
            self.content
                .projection
                .measure_all_nodes(lua, history, width);
            let first = self.loaded_row_of(lua, width, from)?;
            let window_end = self.active_range()?.end.get();
            let (last, next) = if end.record < window_end {
                let row = self.loaded_row_of(lua, width, end)?;
                (
                    crate::smelt_edit::DocPosition {
                        row,
                        byte_col: end.byte_col,
                    },
                    None,
                )
            } else {
                let next = self.unfinished_node_record(from.record, window_end);
                let next_row = if next < window_end {
                    self.loaded_row_of(lua, width, ContentPosition::record_start(next))?
                } else {
                    let history = &mut self.content.transcript.history;
                    self.content
                        .projection
                        .estimated_total_rows(lua, history, width)
                };
                let last = crate::smelt_edit::DocPosition {
                    row: next_row.saturating_sub(1),
                    byte_col: usize::MAX,
                };
                (last, (next < total).then_some(next))
            };
            let local = crate::smelt_edit::DocRange {
                start: crate::smelt_edit::DocPosition {
                    row: first,
                    byte_col: from.byte_col,
                },
                end: last,
            };
            self.content.projection.copy_rows_into(
                lua,
                &mut self.content.transcript.history,
                width,
                theme,
                local,
                &mut copied,
            );
            let Some(next) = next else {
                return Some(copied.finish());
            };
            from = ContentPosition::record_start(next);
        }
    }

    /// Where `position` is by content, which outlives window moves and
    /// rows measured above it.
    fn content_position(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        position: crate::smelt_edit::DocPosition,
    ) -> Option<ContentPosition> {
        let anchor = self.node_row_at_row(lua, width, position.row);
        let own_record = anchor.and_then(|anchor| self.record_index_for_block_id(anchor.block_id));
        let (record, row_in_record) = match self.record_at_row(width, position.row) {
            Some(at) => at,
            None => (own_record?, 0),
        };
        Some(ContentPosition {
            record: own_record.unwrap_or(record),
            anchor,
            row_in_record,
            byte_col: position.byte_col,
            text_offset: None,
        })
    }

    /// The transcript row of `position` now: exact while its record is
    /// loaded, else from the extent. Loads nothing.
    fn content_row(&mut self, lua: &LuaRuntime, width: u16, position: ContentPosition) -> RowIndex {
        let loaded = self
            .active_range()
            .is_none_or(|active| (active.start.get()..active.end.get()).contains(&position.record));
        if let Some(row) = loaded
            .then(|| self.loaded_row_of(lua, width, position))
            .flatten()
        {
            return row.saturating_add(self.row_offset(width));
        }
        self.rows_before_record(width, position.record)
            .saturating_add(position.row_in_record)
    }

    /// The loaded row of `position`, once its record is in the window. A
    /// block node is measured exactly first: a height estimate would clamp
    /// rows inside it.
    fn loaded_row_of(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        end: ContentPosition,
    ) -> Option<RowIndex> {
        if let Some(anchor) = end.anchor {
            let history = &mut self.content.transcript.history;
            let projection = &mut self.content.projection;
            let row = match anchor.row_anchor.id.as_block_id() {
                Some(block_id) => projection
                    .row_anchor_for_block_node_row_exact(
                        lua,
                        history,
                        width,
                        block_id,
                        anchor.row_anchor.row_offset,
                    )
                    .and_then(|exact| projection.row_for_anchor(lua, history, width, exact)),
                None => self.row_for_node_anchor_with_offset(lua, width, anchor, 0),
            };
            if row.is_some() {
                return row;
            }
        }
        let history = &mut self.content.transcript.history;
        let block = history.block_at_record(end.record)?;
        let anchor = self.content.projection.row_anchor_for_block_node_row(
            lua,
            history,
            width,
            block,
            end.row_in_record,
        )?;
        self.content
            .projection
            .row_for_anchor(lua, history, width, anchor)
    }

    /// The record the last node of a window from `start` to `end` begins
    /// at, when that node may go on past `end`; else `end`.
    fn unfinished_node_record(&self, start: usize, end: usize) -> usize {
        if Some(end) == self.total_count() {
            return end;
        }
        let projection = &self.content.projection;
        projection
            .last_node_id()
            .and_then(|id| {
                projection.representative_block_id_for_row_anchor(TranscriptRowAnchor {
                    id,
                    row_offset: 0,
                })
            })
            .and_then(|block| self.record_index_for_block_id(block))
            .filter(|record| (start + 1..end).contains(record))
            .unwrap_or(end)
    }

    /// Makes the records from `start` that fit the record window budget the
    /// window now.
    fn show_records_from(&mut self, start: usize) -> bool {
        let Some(total) = self.total_count().filter(|total| start < *total) else {
            return false;
        };
        let budget = self.memory_budget.record_window;
        let (mut end, mut used) = (start, 0usize);
        'grow: while end < total {
            let step_end = end
                .saturating_add(TRANSCRIPT_RECORD_WINDOW_READ_STEP)
                .min(total);
            for bytes in self.record_bytes(end..step_end) {
                if end > start && used.saturating_add(bytes) > budget {
                    break 'grow;
                }
                used = used.saturating_add(bytes);
                end += 1;
            }
        }
        self.show_records(
            smelt_store::TranscriptRecordOffset::new(start)
                ..smelt_store::TranscriptRecordOffset::new(end),
        )
    }

    /// Makes `range` the window now, reading the records that are not
    /// resident from the store.
    fn show_records(&mut self, range: Range<smelt_store::TranscriptRecordOffset>) -> bool {
        if self.active_range().as_ref() == Some(&range) {
            return true;
        }
        let (start, end) = (range.start.get(), range.end.get());
        let history = &self.content.transcript.history;
        if history.records_resident(start.saturating_sub(1)..end) {
            self.install_window(start..end, Vec::new(), None);
            return true;
        }
        if history.stored_layout().is_none() {
            return false;
        }
        let Some(total) = self.total_count() else {
            return false;
        };
        let Some(window) = self
            .store_cache
            .read_record_slice(
                self.records.store_address.as_ref(),
                (start..end).into(),
                total,
            )
            .and_then(LoadedRecordWindow::from_slice)
        else {
            return false;
        };
        self.install_window(start..end, window.records, window.above);
        true
    }

    fn copy_loaded_range(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        theme: &Theme,
        range: crate::smelt_edit::DocRange,
        markdown: crate::smelt_edit::BlockMarkdown,
    ) -> crate::smelt_edit::CopyOutput {
        let row_offset = self.row_offset(width);
        if range.end.row < row_offset || (range.end.row == row_offset && range.end.byte_col == 0) {
            return crate::smelt_edit::CopyOutput::default();
        }
        let loaded_rows = self.content.projection.estimated_total_rows(
            lua,
            &mut self.content.transcript.history,
            width,
        );
        let mut local_range = range;
        local_range.start.row = local_range.start.row.saturating_sub(row_offset);
        local_range.end.row = local_range
            .end
            .row
            .saturating_sub(row_offset)
            .min(loaded_rows);
        if local_range.start.row > local_range.end.row
            || (local_range.start.row == local_range.end.row
                && local_range.start.byte_col >= local_range.end.byte_col)
        {
            return crate::smelt_edit::CopyOutput::default();
        }
        self.content.projection.copy_range(
            lua,
            &mut self.content.transcript.history,
            width,
            theme,
            local_range,
            markdown,
        )
    }

    pub(crate) fn history(&self) -> &BlockHistory {
        &self.content.transcript.history
    }

    pub(crate) fn history_mut(&mut self) -> &mut BlockHistory {
        &mut self.content.transcript.history
    }

    pub(crate) fn clear(&mut self) {
        self.content.transcript.history.clear();
        let transcript = std::mem::take(&mut self.content.transcript);
        // The cleared history keeps its record changes: its captures in
        // flight still apply to it.
        let record_epoch = self.record_epoch;
        self.replace_transcript(transcript);
        self.record_epoch = record_epoch;
    }

    pub(crate) fn projection_generation(&self) -> u64 {
        self.content.projection.projection_generation()
    }

    pub(crate) fn invalidate_renderer_if_changed(
        &mut self,
        generation: u64,
        render_env_key: u64,
    ) -> bool {
        let changed = self
            .content
            .projection
            .invalidate_renderer_if_changed(generation, render_env_key);
        if changed {
            self.extent.forget_layout();
        }
        changed
    }

    pub(crate) fn is_empty(&self) -> bool {
        let history = &self.content.transcript.history;
        history.window().is_empty() && history.record_count() == 0
    }

    pub(crate) fn has_unloaded_records_before_block(&self, block_idx: usize) -> bool {
        block_idx == 0 && self.content.transcript.history.window_start() > 0
    }

    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn record_total_count(&self) -> Option<usize> {
        self.total_count()
    }

    #[cfg(test)]
    fn observe_record_rows(&mut self, width: u16, record: usize, rows: RowIndex) {
        self.observe_spans(width, [(record..record + 1, rows)], record);
    }

    /// Appends `block` at the end of the transcript and returns its id.
    pub(crate) fn push(&mut self, block: Block) -> Option<BlockId> {
        self.content.transcript.push(block)
    }

    pub(crate) fn push_tool_call(
        &mut self,
        block: Block,
        state: smelt_transcript::transcript_model::ToolState,
    ) {
        self.content.transcript.push_tool_call(block, state);
    }

    pub(crate) fn insert_before(&mut self, before: BlockId, block: Block) -> Option<BlockId> {
        self.content.transcript.insert_before(before, block)
    }

    pub(crate) fn push_with_origin(
        &mut self,
        block: Block,
        origin: smelt_transcript::transcript_model::BlockOrigin,
    ) -> Option<BlockId> {
        self.content.transcript.push_with_origin(block, origin)
    }

    pub(crate) fn set_compaction_preview(&mut self, summary: String) -> Option<BlockId> {
        let summary = smelt_buffer::text::trim_whitespace(&summary).to_owned();

        if let Some(id) = self.content.compaction_preview_id {
            if self.content.transcript.block(id).is_some() {
                self.content
                    .transcript
                    .rewrite_compaction_preview(id, summary);
                return Some(id);
            }
            self.content.compaction_preview_id = None;
        }

        let id = self.content.transcript.push_compaction_preview(summary)?;
        self.content.compaction_preview_id = Some(id);
        Some(id)
    }

    pub(crate) fn clear_compaction_preview(&mut self) -> Option<BlockId> {
        let id = self.content.compaction_preview_id.take()?;
        self.content.transcript.remove_compaction_preview(id);
        Some(id)
    }

    pub(crate) fn set_pending(&mut self, blocks: Vec<Block>) {
        self.content.transcript.set_pending(blocks);
    }

    pub(crate) fn compaction_preview_id(&self) -> Option<BlockId> {
        self.content.compaction_preview_id
    }

    /// Inserts a checkpoint marker as record `record`, resident or not.
    pub(crate) fn insert_checkpoint_marker_at_record(
        &mut self,
        record: usize,
        history_index: usize,
        block: Block,
    ) {
        self.content
            .transcript
            .insert_checkpoint_marker_at_record(record, history_index, block);
    }

    /// Removes the resident block `id` and its record. Returns whether it was resident.
    pub(crate) fn remove_block(&mut self, id: BlockId) -> bool {
        self.content.transcript.remove_block(id)
    }

    pub(crate) fn drain_finished_blocks(&mut self) -> Vec<BlockId> {
        self.content.transcript.drain_finished_blocks()
    }

    /// Removes the records from `len` on, resident or not, and the blocks
    /// never saved after the last one kept.
    pub(crate) fn truncate_records(&mut self, len: usize) {
        if len >= self.content.transcript.history.record_count() {
            return;
        }
        self.content.transcript.truncate_records(len);
        self.invalidate_window_loads();
    }
}

impl Default for TranscriptDocument {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
pub(crate) const TEST_SESSION_ID: &str =
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

#[cfg(test)]
fn create_test_session(root: &std::path::Path) -> TranscriptStoreAddress {
    seed_test_transcript_rows(root, Vec::new())
}

#[cfg(test)]
pub(crate) fn seed_test_transcript_rows(
    root: &std::path::Path,
    records: Vec<smelt_store::StoredTranscriptBlock>,
) -> TranscriptStoreAddress {
    seed_test_transcript_rows_for(root, TEST_SESSION_ID, records)
}

/// Saves an empty session `session_id` under the sessions root `root` with `records`.
#[cfg(test)]
pub(crate) fn seed_test_transcript_rows_for(
    root: &std::path::Path,
    session_id: &str,
    records: Vec<smelt_store::StoredTranscriptBlock>,
) -> TranscriptStoreAddress {
    let mut session = smelt_session::Session::new(1, std::path::PathBuf::from("/tmp"));
    session.id = session_id.into();
    let mut commit = smelt_session::full_commit(&session).unwrap();
    commit.transcript = Some(smelt_store::TranscriptRecordChanges::replace_from(
        0, records,
    ));
    let store = smelt_store::Store::new(root);
    store
        .writer(session_id)
        .unwrap()
        .commit(&smelt_session::store_identity(&session), &commit)
        .unwrap();
    TranscriptStoreAddress::new(store, session_id.into())
}

#[cfg(test)]
mod document_tests {
    use super::*;
    use crate::app::transcript_scroll_trace::{
        TranscriptProjectionTargetTrace, TranscriptRecordTraceRange, TranscriptScrollIntent,
        TranscriptScrollTraceRenderInput, TranscriptTraceAnchor,
    };
    use smelt_transcript::transcript_model::{ToolState, TranscriptBlockRecord};

    fn plan_projection_after_loads(
        document: &mut TranscriptDocument,
        lua: &LuaRuntime,
        width: u16,
        scroll_target: smelt_view::transcript_buf::ScrollTarget,
        viewport_rows: u16,
    ) -> TranscriptProjectionPlan {
        for _ in 0..4 {
            match document.plan_projection_measured(lua, width, scroll_target, viewport_rows) {
                Ok(plan) => return plan,
                Err(_) => assert!(document.service_pending_window_load_for_test()),
            }
        }
        panic!("projection did not converge after window loads")
    }

    fn plan_viewport_after_loads(
        document: &mut TranscriptDocument,
        lua: &LuaRuntime,
        width: u16,
        input: TranscriptViewportProjectionInput,
        viewport_rows: u16,
    ) -> TranscriptProjectionPlan {
        for _ in 0..4 {
            match document.plan_viewport_projection_measured(lua, width, input, viewport_rows) {
                Ok(plan) => return plan,
                Err(_) => assert!(document.service_pending_window_load_for_test()),
            }
        }
        panic!("viewport projection did not converge after window loads")
    }

    #[test]
    fn sparse_offset_and_scrollbar_share_memoized_extent() {
        let records = transcript_records(300);
        let dir = tempfile::tempdir().unwrap();
        let store_address = create_test_session(dir.path());
        crate::session_fixtures::write_transcript_record_suffix(&store_address, 0, &records)
            .unwrap();
        let mut document = TranscriptDocument::from_loaded_transcript(sparse_loaded_transcript(
            &records,
            200..220,
            Some(store_address),
        ));

        let offset = document.row_offset(80);
        assert!(offset > 0);
        assert_eq!(offset, document.rows_before_record(80, 200));
        let total = document.scrollbar_total_rows(80, 20);
        assert!(total >= offset + 20);
        let reads = document.extent_store_read_count_for_harness();
        assert!(reads > 0);
        assert_eq!(document.row_offset(80), offset);
        assert_eq!(document.scrollbar_total_rows(80, 20), total);
        assert_eq!(document.extent_store_read_count_for_harness(), reads);
    }

    #[test]
    fn clear_resets_the_window_and_keeps_the_record_deletion() {
        let records = transcript_records(6);
        let dir = tempfile::tempdir().unwrap();
        let store_address = create_test_session(dir.path());
        let mut document = TranscriptDocument::from_loaded_transcript(sparse_loaded_transcript(
            &records,
            2..5,
            Some(store_address.clone()),
        ));
        document.history_mut().clear_record_changes();
        document.viewport.state.mode = TranscriptViewportMode::FarSeek;
        document.viewport.projection_count = 3;
        let epoch = document.record_epoch();

        assert_eq!(document.total_count(), Some(records.len()));
        assert_eq!(document.active_record_range_key(), Some((2, 5)));
        assert!(!document.history().window().is_empty());

        document.clear();

        assert!(document.history().window().is_empty());
        assert_eq!(document.total_count(), Some(0));
        assert_eq!(document.active_record_range_key(), Some((0, 0)));
        assert!(document.history().record_shifts_pending());
        assert_eq!(document.record_epoch(), epoch);
        assert_eq!(document.store_address(), Some(&store_address));
        assert_eq!(document.viewport.state, TranscriptViewportState::default());
        assert_eq!(document.viewport.projection_count, 0);
    }

    #[test]
    fn zero_height_empty_projection_keeps_exact_row_tape() {
        let lua = LuaRuntime::new();
        let theme = Theme::default();
        let mut document = TranscriptDocument::new();
        let mut buf = Buffer::new(crate::smelt_edit::BufId(400), Default::default());

        for _ in 0..2 {
            let plan = document
                .plan_projection_measured(
                    &lua,
                    80,
                    smelt_view::transcript_buf::ScrollTarget::visible_tail(),
                    0,
                )
                .expect("projection plan");
            let applied = document.project_applied_viewport(&lua, &mut buf, &theme, plan);
            assert_eq!(applied.materialized_rows.materialized_rows, 0);
        }
    }

    #[test]
    fn sparse_tail_document_reports_virtual_prefix_rows() {
        let lua = LuaRuntime::new();
        let mut source = Transcript::new();
        source.push(Block::Text {
            content: "tail one".into(),
        });
        source.push(Block::Text {
            content: "tail two".into(),
        });
        let records = source.history.block_records();
        let loaded = loaded_transcript_with_window(&records, 8, 10, None);
        let mut document = TranscriptDocument::from_loaded_transcript(loaded);
        let loaded_rows = document.content.projection.estimated_total_rows(
            &lua,
            &mut document.content.transcript.history,
            80,
        );

        let total_rows = document.total_rows(&lua, 80);

        assert!(total_rows > loaded_rows);
        assert!(document.row_offset(80) > 0);
    }

    #[test]
    fn shrinking_a_loaded_transcript_during_projection_keeps_the_viewport_backed() {
        let lua = LuaRuntime::new();
        let theme = Theme::default();
        let mut source = Transcript::new();
        source.push(Block::Text {
            content: (0..40)
                .map(|i| format!("line {i}"))
                .collect::<Vec<_>>()
                .join("\n")
                .into(),
        });
        source.push(Block::Text {
            content: "not yet loaded".into(),
        });
        let records = source.history.block_records();
        let loaded = loaded_transcript_with_window(&records[..1], 0, 8, None);
        let mut document = TranscriptDocument::from_loaded_transcript(loaded);
        let id = document.history().window()[0];
        let plan = plan_projection_after_loads(
            &mut document,
            &lua,
            80,
            smelt_view::transcript_buf::ScrollTarget::visible_row(0),
            36,
        );
        assert!(plan.total_rows >= 36);
        assert!(plan.planned_loaded_rows >= 36);
        document.history_mut().rewrite(
            id,
            Block::Text {
                content: (0..21)
                    .map(|i| format!("line {i}"))
                    .collect::<Vec<_>>()
                    .join("\n")
                    .into(),
            },
        );
        let mut buf = Buffer::new(crate::smelt_edit::BufId(401), Default::default());
        let applied = document.project_applied_viewport(&lua, &mut buf, &theme, plan);
        assert_eq!(applied.materialized_rows.total_rows, 21);
        assert_eq!(applied.materialized_rows.row_base, 0);
        assert!(applied.has_exact_backing(36));
    }

    #[test]
    fn unavailable_short_sparse_tail_rebases_to_exact_rows() {
        let lua = LuaRuntime::new();
        let theme = Theme::default();
        let mut source = Transcript::new();
        source.push(Block::Text {
            content: "tail one".into(),
        });
        source.push(Block::Text {
            content: "tail two".into(),
        });
        let records = source.history.block_records();
        let loaded = loaded_transcript_with_window(&records, 8, 10, None);
        let mut document = TranscriptDocument::from_loaded_transcript(loaded);
        let offset = document.row_offset(80);
        let plan = document.plan_projection_measured(
            &lua,
            80,
            smelt_view::transcript_buf::ScrollTarget::visible_tail(),
            10,
        );
        let mut buf = Buffer::new(crate::smelt_edit::BufId(401), Default::default());

        let rows = document.project_planned(&lua, &mut buf, &theme, plan.expect("projection plan"));

        assert!(offset > 0);
        assert_eq!(rows.total_rows, rows.materialized_rows);
        assert_eq!(rows.row_base, 0);
        assert_eq!(rows.clamped_scroll, 0);
        assert!(buf.lines().iter().any(|line| line == "tail two"));
    }

    #[test]
    fn transcript_scroll_trace_records_projection_contract_fields() {
        let lua = LuaRuntime::new();
        let theme = Theme::default();
        let mut source = Transcript::new();
        source.push(Block::Text {
            content: "trace head".into(),
        });
        source.push(Block::Text {
            content: "trace tail".into(),
        });
        let records = source.history.block_records();
        let loaded = loaded_transcript_with_window(&records, 1, 3, None);
        let mut document = TranscriptDocument::from_loaded_transcript(loaded);
        document.set_scroll_trace_enabled(true);
        document.set_next_scroll_trace_input(TranscriptScrollTraceRenderInput {
            input_event_or_tick: "unit_wheel_tick".to_string(),
            scroll_intent: TranscriptScrollIntent::UserDelta { rows: -3 },
            window_scroll_before: 12,
            window_scroll_after_input: 9,
        });
        let plan = document.plan_projection_measured(
            &lua,
            80,
            smelt_view::transcript_buf::ScrollTarget::visible_tail(),
            10,
        );
        let mut buf = Buffer::new(crate::smelt_edit::BufId(409), Default::default());
        let rows = document.project_planned(&lua, &mut buf, &theme, plan.expect("projection plan"));

        let frames = document.take_scroll_trace_frames();
        assert_eq!(frames.len(), 1);
        let frame = &frames[0];
        assert_eq!(frame.input_event_or_tick, "unit_wheel_tick");
        assert_eq!(
            frame.scroll_intent,
            TranscriptScrollIntent::UserDelta { rows: -3 }
        );
        assert_eq!(frame.window_scroll_before, 12);
        assert_eq!(frame.window_scroll_after_input, 9);
        assert_eq!(
            frame.projection_target,
            TranscriptProjectionTargetTrace::Tail
        );
        assert_eq!(frame.resolved_scroll_top, rows.clamped_scroll);
        assert_eq!(frame.materialized_range, rows.materialized_range().into());
        assert_eq!(
            frame.active_record_range_after,
            Some(TranscriptRecordTraceRange { start: 1, end: 3 })
        );
        assert!(!frame.placeholder_rows_visible);
        assert!(matches!(
            frame.viewport_anchor_after,
            Some(TranscriptTraceAnchor::Tail)
        ));
        assert!(frame.first_visible_content_anchor.is_some());
        assert!(!frame.visible_record_or_block_ids.is_empty());
        assert_eq!(frame.render_or_projection_ms, None);
    }

    #[test]
    fn unfinished_tool_draft_viewport_anchor_uses_stable_row() {
        let lua = LuaRuntime::new();
        let theme = Theme::default();
        let width = 80;
        let viewport_rows = 5;
        let mut source = Transcript::new();
        let mut draft = smelt_transcript::content::tool_draft::ToolDraft::new(
            "plan-stream".into(),
            Some("plan-call".into()),
            "present_plan".into(),
        );
        draft.summary = protocol::StyledLines::from_plain("drafting plan");
        draft.append("{}".into());
        source.push(Block::ToolDraft(draft));
        let mut document = TranscriptDocument::from_transcript(source);
        let mut buf = Buffer::new(crate::smelt_edit::BufId(412), Default::default());

        let plan = document.plan_projection_measured(
            &lua,
            width,
            smelt_view::transcript_buf::ScrollTarget::visible_row(0),
            viewport_rows,
        );
        let applied = document.project_applied_viewport(
            &lua,
            &mut buf,
            &theme,
            plan.expect("projection plan"),
        );

        assert_eq!(applied.materialized_rows.clamped_scroll, 0);
        assert!(matches!(
            applied.top_anchor,
            Some(TranscriptTraceAnchor::EstimatedRow(0))
        ));
    }

    #[test]
    fn unfinished_tool_draft_user_delta_uses_row_base_after_rewrite() {
        let lua = LuaRuntime::new();
        let theme = Theme::default();
        let width = 80;
        let viewport_rows = 5;
        let summary = (0..30)
            .map(|i| format!("draft line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut source = Transcript::new();
        let mut draft = smelt_transcript::content::tool_draft::ToolDraft::new(
            "plan-stream".into(),
            Some("plan-call".into()),
            "present_plan".into(),
        );
        draft.summary = protocol::StyledLines::from_plain(summary);
        draft.append("{}".into());
        source.push(Block::ToolDraft(draft));
        let mut document = TranscriptDocument::from_transcript(source);
        let draft_id = *document.history().window().last().expect("draft block id");
        let mut buf = Buffer::new(crate::smelt_edit::BufId(414), Default::default());

        let plan = document.plan_projection_measured(
            &lua,
            width,
            smelt_view::transcript_buf::ScrollTarget::visible_row(10),
            viewport_rows,
        );
        let first = document.project_applied_viewport(
            &lua,
            &mut buf,
            &theme,
            plan.expect("projection plan"),
        );
        assert_eq!(first.materialized_rows.clamped_scroll, 10);

        let rewritten_summary = (0..5)
            .map(|i| format!("new draft prefix {i}"))
            .chain((0..30).map(|i| format!("draft line {i}")))
            .collect::<Vec<_>>()
            .join("\n");
        let mut rewritten_draft = smelt_transcript::content::tool_draft::ToolDraft::new(
            "plan-stream".into(),
            Some("plan-call".into()),
            "present_plan".into(),
        );
        rewritten_draft.summary = protocol::StyledLines::from_plain(rewritten_summary);
        rewritten_draft.append("{}".into());
        document
            .history_mut()
            .rewrite(draft_id, Block::ToolDraft(rewritten_draft));
        document.set_pending_scroll_intent(TranscriptScrollIntent::UserDelta { rows: -3 });
        let plan = document.plan_viewport_projection_measured(
            &lua,
            width,
            TranscriptViewportProjectionInput {
                fallback_scroll_top: first.materialized_rows.clamped_scroll,
                follow_tail: false,
                width_changed: false,
                previous_width: None,
            },
            viewport_rows,
        );
        let applied = document.project_applied_viewport(
            &lua,
            &mut buf,
            &theme,
            plan.expect("projection plan"),
        );

        assert_eq!(applied.materialized_rows.clamped_scroll, 7);
    }

    #[test]
    fn transcript_viewport_state_preserves_anchor_without_window_scroll_change() {
        let lua = LuaRuntime::new();
        let theme = Theme::default();
        let width = 80;
        let viewport_rows = 5;
        let mut document = TranscriptDocument::from_transcript(fixed_transcript(40));
        let mut buf = Buffer::new(crate::smelt_edit::BufId(411), Default::default());

        let plan = document.plan_projection_measured(
            &lua,
            width,
            smelt_view::transcript_buf::ScrollTarget::visible_row(8),
            viewport_rows,
        );
        let first =
            document.project_planned(&lua, &mut buf, &theme, plan.expect("projection plan"));
        assert_eq!(first.clamped_scroll, 8);

        document.set_scroll_trace_enabled(true);
        document.take_scroll_trace_frames();
        let plan = document.plan_viewport_projection_measured(
            &lua,
            width,
            TranscriptViewportProjectionInput {
                fallback_scroll_top: first.clamped_scroll,
                follow_tail: false,
                width_changed: false,
                previous_width: None,
            },
            viewport_rows,
        );
        let applied = document.project_applied_viewport(
            &lua,
            &mut buf,
            &theme,
            plan.expect("projection plan"),
        );

        assert_eq!(
            applied.materialized_rows.clamped_scroll,
            first.clamped_scroll
        );
        assert!(applied.has_exact_backing(viewport_rows));
        let frames = document.take_scroll_trace_frames();
        assert_eq!(frames.len(), 1);
        assert_eq!(
            frames[0].scroll_intent,
            TranscriptScrollIntent::PreserveViewport
        );
        assert_eq!(
            frames[0].projection_target,
            TranscriptProjectionTargetTrace::StableRowDelta {
                row: first.clamped_scroll,
                delta: 0,
            }
        );
    }

    #[test]
    fn transcript_viewport_state_coalesces_pending_user_deltas() {
        let lua = LuaRuntime::new();
        let theme = Theme::default();
        let width = 80;
        let viewport_rows = 5;
        let mut document = TranscriptDocument::from_transcript(fixed_transcript(40));
        let mut buf = Buffer::new(crate::smelt_edit::BufId(412), Default::default());

        let plan = document.plan_projection_measured(
            &lua,
            width,
            smelt_view::transcript_buf::ScrollTarget::visible_row(20),
            viewport_rows,
        );
        let first =
            document.project_planned(&lua, &mut buf, &theme, plan.expect("projection plan"));
        assert_eq!(first.clamped_scroll, 20);

        document.set_scroll_trace_enabled(true);
        document.take_scroll_trace_frames();
        document.set_pending_scroll_intent(TranscriptScrollIntent::UserDelta { rows: -1 });
        document.set_pending_scroll_intent(TranscriptScrollIntent::UserDelta { rows: -2 });
        let plan = document.plan_viewport_projection_measured(
            &lua,
            width,
            TranscriptViewportProjectionInput {
                fallback_scroll_top: first.clamped_scroll,
                follow_tail: false,
                width_changed: false,
                previous_width: None,
            },
            viewport_rows,
        );
        let applied = document.project_applied_viewport(
            &lua,
            &mut buf,
            &theme,
            plan.expect("projection plan"),
        );

        assert_eq!(applied.materialized_rows.clamped_scroll, 17);
        let frames = document.take_scroll_trace_frames();
        assert_eq!(frames.len(), 1);
        assert_eq!(
            frames[0].scroll_intent,
            TranscriptScrollIntent::UserDelta { rows: -3 }
        );
        assert_eq!(
            frames[0].projection_target,
            TranscriptProjectionTargetTrace::StableRowDelta { row: 20, delta: -3 }
        );
    }

    #[test]
    fn exact_tape_local_delta_preserves_sparse_global_scrollbar_total() {
        let lua = LuaRuntime::new();
        let theme = Theme::default();
        let width = 80;
        let viewport_rows = 6;
        let records = transcript_records(1_000);
        let mut document = TranscriptDocument::from_loaded_transcript(sparse_loaded_transcript(
            &records,
            200..800,
            None,
        ));
        let mut buf = Buffer::new(crate::smelt_edit::BufId(416), Default::default());
        let loaded_start = document.row_offset(width);
        let initial_scroll = loaded_start.saturating_add(300);
        let plan = document.plan_projection_measured(
            &lua,
            width,
            smelt_view::transcript_buf::ScrollTarget::visible_row(initial_scroll),
            viewport_rows,
        );
        let first = document.project_applied_viewport(
            &lua,
            &mut buf,
            &theme,
            plan.expect("projection plan"),
        );
        assert!(
            first.materialized_rows.total_rows > 600,
            "test requires a global extent larger than the local record window"
        );

        document.set_pending_scroll_intent(TranscriptScrollIntent::UserDelta { rows: 3 });
        let plan = document
            .plan_viewport_projection_measured(
                &lua,
                width,
                TranscriptViewportProjectionInput {
                    fallback_scroll_top: first.materialized_rows.clamped_scroll,
                    follow_tail: false,
                    width_changed: false,
                    previous_width: None,
                },
                viewport_rows,
            )
            .expect("projection plan");
        assert!(matches!(
            plan.materialization,
            TranscriptMaterializationPlan::ExactRowTape(_)
        ));
        let local = document.project_applied_viewport(&lua, &mut buf, &theme, plan);

        assert_eq!(
            local.materialized_rows.total_rows, first.materialized_rows.total_rows,
            "exact local movement must preserve the sparse global scrollbar extent"
        );
    }

    #[test]
    fn unavailable_far_seek_stays_on_exact_loaded_content() {
        let lua = LuaRuntime::new();
        let theme = Theme::default();
        let width = 80;
        let viewport_rows = 6;
        let records = transcript_records(80);
        let mut document = TranscriptDocument::from_loaded_transcript(sparse_loaded_transcript(
            &records,
            60..80,
            None,
        ));
        let mut buf = Buffer::new(crate::smelt_edit::BufId(413), Default::default());

        let tail_plan = document.plan_viewport_projection_measured(
            &lua,
            width,
            TranscriptViewportProjectionInput {
                fallback_scroll_top: 0,
                follow_tail: true,
                width_changed: false,
                previous_width: None,
            },
            viewport_rows,
        );
        let tail = document.project_applied_viewport(
            &lua,
            &mut buf,
            &theme,
            tail_plan.expect("projection plan"),
        );
        assert!(tail.has_exact_backing(viewport_rows));

        document.set_pending_scroll_intent(TranscriptScrollIntent::UserDelta { rows: -10_000 });
        let local_plan = document.plan_viewport_projection_measured(
            &lua,
            width,
            TranscriptViewportProjectionInput {
                fallback_scroll_top: tail.materialized_rows.clamped_scroll.saturating_sub(10_000),
                follow_tail: false,
                width_changed: false,
                previous_width: None,
            },
            viewport_rows,
        );
        let local = document.project_applied_viewport(
            &lua,
            &mut buf,
            &theme,
            local_plan.expect("projection plan"),
        );
        assert!(
            local.has_exact_backing(viewport_rows),
            "local deltas must stay on exact loaded content instead of sparse placeholders"
        );
        assert!(local.top_anchor.is_some());

        document.set_pending_scroll_intent(TranscriptScrollIntent::ScrollbarFraction {
            numerator: 0,
            denominator: 1,
        });
        let far_plan = document.plan_viewport_projection_measured(
            &lua,
            width,
            TranscriptViewportProjectionInput {
                fallback_scroll_top: local.materialized_rows.clamped_scroll,
                follow_tail: false,
                width_changed: false,
                previous_width: None,
            },
            viewport_rows,
        );
        let far = document.project_applied_viewport(
            &lua,
            &mut buf,
            &theme,
            far_plan.expect("projection plan"),
        );
        assert!(
            far.has_exact_backing(viewport_rows),
            "far seek intents must retain exact loaded content when the target is unavailable"
        );
        assert!(far.top_anchor.is_some());
    }

    #[test]
    fn local_delta_crossing_sparse_boundary_loads_adjacent_window() {
        let lua = LuaRuntime::new();
        let theme = Theme::default();
        let width = 80;
        let viewport_rows = 6;
        let records = transcript_records(100);
        let dir = tempfile::tempdir().unwrap();
        let store_address = create_test_session(dir.path());
        crate::session_fixtures::write_transcript_record_suffix(&store_address, 0, &records)
            .unwrap();
        let mut document = TranscriptDocument::from_loaded_transcript(sparse_loaded_transcript(
            &records,
            60..80,
            Some(store_address.clone()),
        ));
        let mut buf = Buffer::new(crate::smelt_edit::BufId(414), Default::default());
        let loaded_start = document.row_offset(width);
        let plan = plan_projection_after_loads(
            &mut document,
            &lua,
            width,
            smelt_view::transcript_buf::ScrollTarget::visible_row(loaded_start),
            viewport_rows,
        );
        let first = document.project_applied_viewport(&lua, &mut buf, &theme, plan);
        assert!(first.has_exact_backing(viewport_rows));
        assert!(active_history_contains(&document, "block 60"));

        document.set_pending_scroll_intent(TranscriptScrollIntent::UserDelta { rows: -4 });
        let input = TranscriptViewportProjectionInput {
            fallback_scroll_top: first.materialized_rows.clamped_scroll,
            follow_tail: false,
            width_changed: false,
            previous_width: None,
        };
        let open_attempts = document.store_open_attempt_count_for_harness();
        let payload_reads = document.store_payload_read_count_for_harness();
        assert!(
            document
                .plan_viewport_projection_measured(&lua, width, input, viewport_rows)
                .is_err(),
            "cross-boundary planning must defer missing records"
        );
        assert_eq!(
            document.store_open_attempt_count_for_harness(),
            open_attempts,
            "compositor planning must not open a transcript store"
        );
        assert_eq!(
            document.store_payload_read_count_for_harness(),
            payload_reads,
            "compositor planning must not read transcript payloads"
        );
        assert!(document.service_pending_window_load_for_test());
        let plan = plan_viewport_after_loads(&mut document, &lua, width, input, viewport_rows);
        let local = document.project_applied_viewport(&lua, &mut buf, &theme, plan);

        assert!(
            local.has_exact_backing(viewport_rows),
            "local deltas must load adjacent content instead of exposing sparse placeholders"
        );
        let active = document
            .active_range()
            .expect("active adjacent record window");
        assert!(active.start.get() < 60);
        assert!(active.end.get() >= 80);
        assert_window_rows_bounded(&mut document, width, viewport_rows, "adjacent window");
        assert!(active_history_contains(&document, "block 59"));
        assert!(active_history_contains(&document, "block 60"));
        assert!(matches!(
            document.viewport.state.resolved_anchor,
            Some(TranscriptResolvedViewportAnchor {
                top: TranscriptScrollAnchor::Content(_),
                ..
            })
        ));
        assert!(local.materialized_rows.clamped_scroll < first.materialized_rows.clamped_scroll);
    }

    #[test]
    fn local_delta_crossing_sparse_boundary_loads_next_adjacent_window() {
        let lua = LuaRuntime::new();
        let theme = Theme::default();
        let width = 80;
        let viewport_rows = 6;
        let records = transcript_records(100);
        let dir = tempfile::tempdir().unwrap();
        let store_address = create_test_session(dir.path());
        crate::session_fixtures::write_transcript_record_suffix(&store_address, 0, &records)
            .unwrap();
        let mut document = TranscriptDocument::from_loaded_transcript(sparse_loaded_transcript(
            &records,
            20..40,
            Some(store_address.clone()),
        ));
        let mut buf = Buffer::new(crate::smelt_edit::BufId(415), Default::default());
        let (_, loaded_end) = document
            .active_virtual_row_span(&lua, width)
            .expect("active row span");
        let top = loaded_end.saturating_sub(RowIndex::from(viewport_rows));
        let plan = plan_projection_after_loads(
            &mut document,
            &lua,
            width,
            smelt_view::transcript_buf::ScrollTarget::visible_row(top),
            viewport_rows,
        );
        let first = document.project_applied_viewport(&lua, &mut buf, &theme, plan);
        assert!(first.has_exact_backing(viewport_rows));
        assert!(active_history_contains(&document, "block 39"));

        document.set_pending_scroll_intent(TranscriptScrollIntent::UserDelta { rows: 4 });
        let plan = plan_viewport_after_loads(
            &mut document,
            &lua,
            width,
            TranscriptViewportProjectionInput {
                fallback_scroll_top: first.materialized_rows.clamped_scroll,
                follow_tail: false,
                width_changed: false,
                previous_width: None,
            },
            viewport_rows,
        );
        let local = document.project_applied_viewport(&lua, &mut buf, &theme, plan);

        assert!(
            local.has_exact_backing(viewport_rows),
            "local downward deltas must load adjacent content instead of sparse placeholders"
        );
        let active = document
            .active_range()
            .expect("active adjacent record window");
        assert!(active.start.get() <= 20);
        assert!(active.end.get() > 40);
        assert_window_rows_bounded(&mut document, width, viewport_rows, "adjacent window");
        assert!(active_history_contains(&document, "block 39"));
        assert!(active_history_contains(&document, "block 40"));
        assert!(matches!(
            document.viewport.state.resolved_anchor,
            Some(TranscriptResolvedViewportAnchor {
                top: TranscriptScrollAnchor::Content(_),
                ..
            })
        ));
        assert!(local.materialized_rows.clamped_scroll > first.materialized_rows.clamped_scroll);
    }

    #[test]
    fn transcript_scroll_trace_records_injected_exact_observation_count() {
        let lua = LuaRuntime::new();
        let theme = Theme::default();
        let width = 80;
        let records = transcript_records(4);
        let mut document = TranscriptDocument::from_loaded_transcript(sparse_loaded_transcript(
            &records,
            0..4,
            None,
        ));
        document.observe_record_rows(width, 1, 17);
        document.set_scroll_trace_enabled(true);
        document.set_next_scroll_trace_input(TranscriptScrollTraceRenderInput {
            input_event_or_tick: "exact_height_refinement_probe".to_string(),
            scroll_intent: TranscriptScrollIntent::PreserveViewport,
            window_scroll_before: 0,
            window_scroll_after_input: 0,
        });
        let plan = document.plan_projection_measured(
            &lua,
            width,
            smelt_view::transcript_buf::ScrollTarget::visible_row(0),
            10,
        );
        let mut buf = Buffer::new(crate::smelt_edit::BufId(410), Default::default());
        let _rows =
            document.project_planned(&lua, &mut buf, &theme, plan.expect("projection plan"));

        let frames = document.take_scroll_trace_frames();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].exact_observation_count, 1);
    }

    #[test]
    fn sparse_projection_uses_exact_content_for_unavailable_suffix_seek() {
        let lua = LuaRuntime::new();
        let theme = Theme::default();
        let records = transcript_records(100);
        let mut document = TranscriptDocument::from_loaded_transcript(sparse_loaded_transcript(
            &records,
            40..48,
            None,
        ));
        let offset = document.row_offset(80);
        let loaded_rows = document.content.projection.estimated_total_rows(
            &lua,
            &mut document.content.transcript.history,
            80,
        );
        let target = offset.saturating_add(loaded_rows).saturating_add(10);
        let plan = document.plan_projection_measured(
            &lua,
            80,
            smelt_view::transcript_buf::ScrollTarget::visible_row(target),
            10,
        );
        let mut buf = Buffer::new(crate::smelt_edit::BufId(402), Default::default());

        let rows = document.project_planned(&lua, &mut buf, &theme, plan.expect("projection plan"));

        assert_ne!(
            rows.clamped_scroll, target,
            "an unavailable estimated row must not become an interactive viewport"
        );
        assert!(rows.row_base <= rows.clamped_scroll);
        assert!(
            rows.clamped_scroll.saturating_add(10)
                <= rows.row_base.saturating_add(rows.materialized_rows)
        );
        assert!(buf.lines().iter().any(|line| !line.is_empty()));
        assert!(matches!(
            document.viewport.state.resolved_anchor,
            Some(TranscriptResolvedViewportAnchor {
                top: TranscriptScrollAnchor::Content(_),
                ..
            })
        ));
    }

    #[test]
    fn unloaded_sparse_gaps_do_not_provide_content_or_hit_targets() {
        let lua = LuaRuntime::new();
        let theme = Theme::default();
        let records = transcript_records(100);
        let mut document = TranscriptDocument::from_loaded_transcript(sparse_loaded_transcript(
            &records,
            40..48,
            None,
        ));
        let width = 80;
        let offset = document.row_offset(width);
        let gap_row = offset.saturating_sub(1);
        assert!(gap_row > 0);

        let display = document.exact_or_gap_display_rows_for_range(&lua, width, &theme, gap_row, 1);
        assert_eq!(display.rows.len(), 1);
        assert!(display.rows[0].text.is_empty());
        assert!(display.rows[0].actions.is_empty());

        let copy = document.copy_range(
            &lua,
            width,
            &theme,
            DocRange {
                start: crate::smelt_edit::DocPosition {
                    row: gap_row,
                    byte_col: 0,
                },
                end: crate::smelt_edit::DocPosition {
                    row: gap_row.saturating_add(1),
                    byte_col: 0,
                },
            },
            crate::smelt_edit::BlockMarkdown::default(),
        );
        assert!(copy.is_none());
        assert!(document
            .node_metadata_at_row(&lua, width, gap_row)
            .is_none());
        assert!(document.row_anchor_at_row(&lua, width, gap_row).is_none());
        assert!(!document.fold_node_at_row(
            &lua,
            width,
            gap_row,
            smelt_view::transcript_buf::FoldAction::Open,
            smelt_view::transcript_buf::FoldActivation::AnyNodeRow,
        ));

        let action = {
            let mut display_document =
                TranscriptDisplayDocument::new(&mut document, &lua, width, &theme);
            DisplayDocument::action_at(
                &mut display_document,
                crate::smelt_edit::DocPosition {
                    row: gap_row,
                    byte_col: 0,
                },
            )
        };
        assert!(action.is_none());

        let loaded_rows = document.content.projection.estimated_total_rows(
            &lua,
            &mut document.content.transcript.history,
            width,
        );
        let suffix_gap_row = offset.saturating_add(loaded_rows).saturating_add(1);
        let display =
            document.exact_or_gap_display_rows_for_range(&lua, width, &theme, suffix_gap_row, 1);
        assert!(display.rows.iter().all(|row| row.text.is_empty()));
        assert!(display.rows.iter().all(|row| row.actions.is_empty()));
        let copy = document.copy_range(
            &lua,
            width,
            &theme,
            DocRange {
                start: crate::smelt_edit::DocPosition {
                    row: suffix_gap_row,
                    byte_col: 0,
                },
                end: crate::smelt_edit::DocPosition {
                    row: suffix_gap_row.saturating_add(1),
                    byte_col: 0,
                },
            },
            crate::smelt_edit::BlockMarkdown::default(),
        );
        assert!(copy.is_none());
        assert!(document
            .node_metadata_at_row(&lua, width, suffix_gap_row)
            .is_none());
        assert!(document
            .row_anchor_at_row(&lua, width, suffix_gap_row)
            .is_none());
        assert!(!document.fold_node_at_row(
            &lua,
            width,
            suffix_gap_row,
            smelt_view::transcript_buf::FoldAction::Open,
            smelt_view::transcript_buf::FoldActivation::AnyNodeRow,
        ));
        let action = {
            let mut display_document =
                TranscriptDisplayDocument::new(&mut document, &lua, width, &theme);
            DisplayDocument::action_at(
                &mut display_document,
                crate::smelt_edit::DocPosition {
                    row: suffix_gap_row,
                    byte_col: 0,
                },
            )
        };
        assert!(action.is_none());
    }

    #[test]
    fn large_sparse_prefix_uses_persisted_record_estimates() {
        let dir = tempfile::tempdir().unwrap();
        let mut source = Transcript::new();
        for idx in 0..2048 {
            let content = if idx < 2000 {
                format!("block {idx} {}", "wide text ".repeat(40))
            } else {
                format!("block {idx}")
            };
            source.push(Block::Text {
                content: content.into(),
            });
        }
        let records = source.history.block_records();
        let store_address = create_test_session(dir.path());
        crate::session_fixtures::write_transcript_record_suffix(&store_address, 0, &records)
            .unwrap();
        let mut document = TranscriptDocument::from_loaded_transcript(sparse_loaded_transcript(
            &records,
            2000..2040,
            Some(store_address.clone()),
        ));
        let coarse_rows = 2000 * document.approximate_average_record_rows(20);

        let prefix_rows = document.row_offset(20);

        assert!(prefix_rows > coarse_rows);
        assert_eq!(
            prefix_rows,
            records[..2000]
                .iter()
                .map(|record| {
                    record
                        .block
                        .raw_text()
                        .map(|text| smelt_view::estimate_text_rows(&text, 20))
                        .unwrap_or(1)
                        .saturating_add(1)
                })
                .sum::<RowIndex>()
                - 1
        );
    }

    #[test]
    fn viewport_content_anchor_follows_observed_prefix_rows() {
        let lua = LuaRuntime::new();
        let theme = Theme::default();
        let records = transcript_records(100);
        let mut document = TranscriptDocument::from_loaded_transcript(sparse_loaded_transcript(
            &records,
            64..72,
            None,
        ));
        let width = 80;
        let viewport_rows = 10;
        let original_top = document.row_offset(width);
        let mut buf = Buffer::new(crate::smelt_edit::BufId(408), Default::default());
        let plan = document.plan_projection_measured(
            &lua,
            width,
            smelt_view::transcript_buf::ScrollTarget::visible_row(original_top),
            viewport_rows,
        );
        let rows = document.project_planned(&lua, &mut buf, &theme, plan.expect("projection plan"));
        assert_eq!(rows.clamped_scroll, original_top);
        assert!(buf.lines().iter().any(|line| line.contains("block 64")));

        let refined_top = original_top.saturating_add(25);
        document.observe_record_rows(width, 10, 27);
        let plan = plan_viewport_after_loads(
            &mut document,
            &lua,
            width,
            TranscriptViewportProjectionInput {
                fallback_scroll_top: rows.clamped_scroll,
                follow_tail: false,
                width_changed: false,
                previous_width: None,
            },
            viewport_rows,
        );
        let rows = document.project_planned(&lua, &mut buf, &theme, plan);

        assert_eq!(
            rows.clamped_scroll, refined_top,
            "rows observed above the window shift its coordinate with the content"
        );
        assert!(buf.lines().iter().any(|line| line.contains("block 64")));
    }

    #[test]
    fn transcript_action_at_materializes_exact_unrendered_span() {
        let lua = LuaRuntime::new();
        let theme = Theme::default();
        let url = "https://example.test/exact-action";
        let target_index = 120usize;
        let mut source = Transcript::new();
        for index in 0..240 {
            let content = if index == target_index {
                format!("target [link]({url})")
            } else {
                format!("block {index}")
            };
            source.push(Block::Text {
                content: content.into(),
            });
        }
        let mut document = TranscriptDocument::from_transcript(source);
        let (_id, target_row, target_rows) = document
            .materialize_exact_loaded_block_layout(&lua, 80)
            .into_iter()
            .find(|(id, _, _)| *id == BlockId::new(target_index as u64))
            .expect("target block row");
        let target_display_rows =
            document.exact_or_gap_display_rows_for_range(&lua, 80, &theme, target_row, target_rows);
        let (row_offset, byte_col) = target_display_rows
            .rows
            .iter()
            .enumerate()
            .find_map(|(offset, row)| {
                row.actions.first().map(|action| {
                    (
                        offset as crate::smelt_edit::RowIndex,
                        crate::smelt_edit::text::cell_to_byte(&row.text, action.cell_start),
                    )
                })
            })
            .expect("target action span");
        let pos = crate::smelt_edit::DocPosition {
            row: target_row.saturating_add(row_offset),
            byte_col,
        };

        document.content.projection.reset_counters();
        let action = {
            let mut display_document =
                TranscriptDisplayDocument::new(&mut document, &lua, 80, &theme);
            DisplayDocument::action_at(&mut display_document, pos)
        };
        let counters = document.content.projection.counters();

        assert_eq!(
            action,
            Some(smelt_core::buffer::SpanAction::OpenUrl(url.to_string()))
        );
        assert_eq!(counters.full_row_builds, 0);
        assert_eq!(counters.max_range_materialized_blocks, 1);
        assert!(
            counters.max_range_materialized_rows <= target_rows.saturating_add(1) as usize,
            "action hit testing should render only the target block and its leading gap, counters: {counters:?}"
        );
    }

    fn fixed_transcript(count: usize) -> Transcript {
        let mut source = Transcript::new();
        for idx in 0..count {
            source.push(Block::Text {
                content: format!("block {idx}").into(),
            });
        }
        source
    }

    fn transcript_records(count: usize) -> Vec<TranscriptBlockRecord> {
        fixed_transcript(count).history.block_records()
    }

    fn varied_transcript(count: usize) -> Transcript {
        let mut source = Transcript::new();
        for idx in 0..count {
            let repeats = match idx % 9 {
                0 => 1,
                1 | 2 => 4,
                3..=5 => 12,
                _ => 28,
            };
            source.push(Block::Text {
                content: format!("block {idx} {}", "wrapped text ".repeat(repeats)).into(),
            });
        }
        source
    }

    fn varied_transcript_records(count: usize) -> Vec<TranscriptBlockRecord> {
        varied_transcript(count).history.block_records()
    }

    fn extent_accuracy_transcript(count: usize) -> Transcript {
        let mut source = Transcript::new();
        for idx in 0..count {
            let marker = format!("extent-{idx:04}");
            match idx % 6 {
                0 => {
                    let lines = if idx % 42 == 0 { 120 } else { 4 + idx % 19 };
                    source.push(Block::Text {
                        content: (0..lines)
                            .map(|line| format!("{marker} short hard line {line}"))
                            .collect::<Vec<_>>()
                            .join("\n")
                            .into(),
                    });
                }
                1 => {
                    source.push(Block::Text {
                    content: format!(
                        "{marker} {}",
                        "one very long markdown paragraph with `inline code`, **bold**, and wide 語 text "
                            .repeat(8 + idx % 23)
                    )
                    .into(),
                });
                }
                2 => {
                    source.push(Block::Text {
                    content: format!(
                        "# {marker}\n\n| item | value |\n| --- | ---: |\n| alpha | {idx} |\n\n- {}\n\n```rust\nlet extent = {idx};\n```",
                        "list content with wrapping pressure ".repeat(4 + idx % 7)
                    )
                    .into(),
                });
                }
                3 => {
                    source.push(Block::Thinking {
                        title: Some(format!("Reasoning {marker}")),
                        summary_titles: vec![format!("Summary {idx}")],
                        content: format!(
                            "{}\n{}",
                            "thinking paragraph with several wrapped words ".repeat(5 + idx % 13),
                            (0..idx % 11)
                                .map(|line| format!("detail {line}"))
                                .collect::<Vec<_>>()
                                .join("\n")
                        )
                        .into(),
                        kind: protocol::ReasoningKind::default(),
                    });
                }
                4 => {
                    source.push(Block::User {
                        text: format!(
                            "{marker} {}",
                            "user request with Unicode 語界 and wrapped context "
                                .repeat(3 + idx % 9)
                        ),
                        image_labels: vec![format!("image-{idx}")],
                        command: false,
                        sent_at_ms: None,
                    });
                }
                _ => source.push_tool_call(
                    Block::ToolCall {
                        call_id: format!("extent-call-{idx}"),
                        name: "read_file".into(),
                        summary: protocol::StyledLines::from_plain(format!("read {marker}.rs")),
                        args: std::collections::HashMap::from([(
                            "file_path".into(),
                            serde_json::json!(format!("src/{marker}.rs")),
                        )])
                        .into(),
                    },
                    smelt_transcript::transcript_model::ToolState {
                        status: smelt_transcript::transcript_model::ToolStatus::Ok,
                        elapsed: Some(std::time::Duration::from_millis(25)),
                        called_at_ms: None,
                        elapsed_active: false,
                        output: Some(Box::new(smelt_transcript::transcript_model::ToolOutput {
                            content: format!(
                                "{marker} output\n{}",
                                "compact tool detail\n".repeat(2 + idx % 5)
                            )
                            .into(),
                            is_error: false,
                            metadata: None,
                            content_fields: Vec::new(),
                        })),
                        user_message: None,
                        preview_output: None,
                        in_background: false,
                        background_outcome: None,
                    },
                ),
            }
        }
        source
    }

    fn records_with_ids(
        records: &[TranscriptBlockRecord],
        block_id_start: usize,
    ) -> Vec<smelt_core::TranscriptBlockRecordWithId> {
        records
            .iter()
            .enumerate()
            .map(|(offset, record)| smelt_core::TranscriptBlockRecordWithId {
                block_id: BlockId::new(block_id_start.saturating_add(offset) as u64),
                record: record.clone(),
            })
            .collect()
    }

    fn loaded_transcript_with_window(
        records: &[TranscriptBlockRecord],
        start: usize,
        total_count: usize,
        store_address: Option<TranscriptStoreAddress>,
    ) -> LoadedTranscript {
        LoadedTranscript {
            transcript: Transcript::new(),
            record_window: Some(LoadedRecordWindow {
                start: smelt_store::TranscriptRecordOffset::new(start),
                total_count,
                records: records_with_ids(records, start),
                above: None,
            }),
            store_address,
            retained_store: None,
        }
    }

    fn sparse_loaded_transcript(
        records: &[TranscriptBlockRecord],
        range: Range<usize>,
        store_address: Option<TranscriptStoreAddress>,
    ) -> LoadedTranscript {
        loaded_transcript_with_window(
            &records[range.clone()],
            range.start,
            records.len(),
            store_address,
        )
    }

    #[test]
    fn streaming_tail_reads_estimates_only_for_saved_records() {
        let records = transcript_records(3);
        let dir = tempfile::tempdir().unwrap();
        let address = create_test_session(dir.path());
        crate::session_fixtures::write_transcript_record_suffix(&address, 0, &records).unwrap();
        let mut document = TranscriptDocument::from_loaded_transcript(sparse_loaded_transcript(
            &records,
            1..3,
            Some(address),
        ));
        document.push(smelt_core::Block::Text {
            content: "streaming".into(),
        });
        let (extent, estimates) = document.extent_at(80);
        let rows = extent.record_rows(&estimates, 2..4);
        let reads = document.extent_store_read_count_for_harness();
        assert!(reads > 0);
        let (extent, estimates) = document.extent_at(80);
        assert_eq!(extent.record_rows(&estimates, 3..4), rows[1..]);
        assert_eq!(document.extent_store_read_count_for_harness(), reads);
    }

    #[test]
    fn observed_record_rows_override_estimates() {
        let records = transcript_records(3);
        let mut document = TranscriptDocument::from_loaded_transcript(sparse_loaded_transcript(
            &records,
            0..3,
            None,
        ));
        let width = 80;
        // Record 0 renders no separator above it.
        assert_eq!(document.rows_before_record(width, 3), 5);

        document.observe_record_rows(width, 1, 17);

        assert_eq!(document.rows_before_record(width, 1), 1);
        assert_eq!(document.rows_before_record(width, 3), 20);
    }

    #[test]
    fn observed_record_rows_are_width_and_invalidation_scoped() {
        let records = transcript_records(2);
        let mut document = TranscriptDocument::from_loaded_transcript(sparse_loaded_transcript(
            &records,
            0..2,
            None,
        ));
        let width = 80;
        assert!(!document.invalidate_renderer_if_changed(7, 11));
        document.observe_record_rows(width, 0, 19);
        assert_eq!(document.rows_before_record(width, 1), 19);
        assert_eq!(document.rows_before_record(width - 1, 1), 1);

        document.invalidate_theme();
        assert_eq!(
            document.rows_before_record(width, 1),
            19,
            "theme invalidation should keep observed record rows"
        );

        assert!(document.invalidate_renderer_if_changed(8, 11));
        assert_eq!(document.rows_before_record(width, 1), 1);

        document.observe_record_rows(width, 0, 19);
        document.set_inline_options(InlineOptions::default());
        assert_eq!(
            document.rows_before_record(width, 1),
            19,
            "unchanged inline options should keep observed record rows"
        );

        document.set_inline_options(InlineOptions {
            math_graphics: true,
            ..InlineOptions::default()
        });
        assert_eq!(document.rows_before_record(width, 1), 1);
    }

    fn skewed_transcript_records(count: usize) -> Vec<TranscriptBlockRecord> {
        let mut source = Transcript::new();
        for idx in 0..count {
            let repeats = if idx < count / 2 { 80 } else { 1 };
            source.push(Block::Text {
                content: format!("block {idx} {}", "skewed text ".repeat(repeats)).into(),
            });
        }
        source.history.block_records()
    }

    #[test]
    fn resumed_sparse_prefix_rows_use_persisted_record_estimates() {
        let width = 24;
        let records = skewed_transcript_records(300);
        let dir = tempfile::tempdir().unwrap();
        let store_address = create_test_session(dir.path());
        crate::session_fixtures::write_transcript_record_suffix(&store_address, 0, &records)
            .unwrap();
        let expected = SqliteTranscriptStore::open_read_only(&store_address)
            .unwrap()
            .estimated_record_rows(width, 0..220)
            .unwrap() as RowIndex
            - 1;

        let mut document = TranscriptDocument::from_loaded_transcript(sparse_loaded_transcript(
            &records,
            220..235,
            Some(store_address),
        ));

        assert_eq!(document.row_offset(width), expected);
    }

    #[test]
    fn observed_record_rows_survive_active_window_switch() {
        let width = 80;
        let records = transcript_records(8);
        let dir = tempfile::tempdir().unwrap();
        let store_address = create_test_session(dir.path());
        crate::session_fixtures::write_transcript_record_suffix(&store_address, 0, &records)
            .unwrap();
        let mut document = TranscriptDocument::from_loaded_transcript(sparse_loaded_transcript(
            &records,
            0..3,
            Some(store_address.clone()),
        ));
        document.observe_record_rows(width, 1, 17);

        let window = LoadedRecordWindow {
            start: smelt_store::TranscriptRecordOffset::new(5),
            total_count: records.len(),
            records: records_with_ids(&records[5..8], 5),
            above: None,
        };
        assert!(document.merge_record_window(window));
        let persisted_prefix = SqliteTranscriptStore::open_read_only(&store_address)
            .unwrap()
            .estimated_record_rows(width, 0..5)
            .unwrap() as RowIndex;
        assert_eq!(document.row_offset(width), persisted_prefix + 17 - 2 - 1);
    }

    /// A window holds about a fresh window's rows: the last record it takes
    /// may pass them, and a tail window may grow an eighth past them.
    fn assert_window_rows_bounded(
        document: &mut TranscriptDocument,
        width: u16,
        viewport_rows: u16,
        context: &str,
    ) {
        let Some(active) = document.active_range() else {
            return;
        };
        let rows = document.record_range_rows(width, active.start.get()..active.end.get());
        let max = TranscriptDocument::record_window_rows(viewport_rows);
        assert!(
            rows <= max + max / 4,
            "{context}: record window grew past its rows: rows={rows}, max={max}, active={active:?}"
        );
    }

    fn assert_sparse_projection_is_bounded(
        document: &mut TranscriptDocument,
        rows: &crate::smelt_edit::MaterializedRows,
        width: u16,
        viewport_rows: u16,
        step: usize,
    ) {
        assert_window_rows_bounded(
            document,
            width,
            viewport_rows,
            &format!("scroll step {step}"),
        );

        let max_materialized_rows = RowIndex::from(viewport_rows.max(1)).saturating_mul(2);
        assert!(
            rows.materialized_rows <= max_materialized_rows,
            "scroll step {step} materialized too many rows: max={max_materialized_rows}, rows={rows:?}"
        );
    }

    fn materialized_viewport_lines(
        buf: &Buffer,
        rows: &crate::smelt_edit::MaterializedRows,
        viewport_rows: u16,
    ) -> Vec<String> {
        let start = rows.clamped_scroll.saturating_sub(rows.row_base) as usize;
        (start
            ..start
                .saturating_add(viewport_rows as usize)
                .min(buf.line_count()))
            .map(|row| buf.get_line(row).unwrap_or_default().to_string())
            .collect()
    }

    fn active_history_contains(document: &TranscriptDocument, needle: &str) -> bool {
        document
            .content
            .transcript
            .history
            .block_records()
            .iter()
            .any(|record| record.block.raw_text().is_some_and(|text| text == needle))
    }

    #[test]
    fn resumed_sparse_scroll_up_never_stalls_or_reverses() {
        let lua = LuaRuntime::new();
        let theme = Theme::default();
        let width = 24;
        let viewport_rows = 12;
        let records = varied_transcript_records(400);
        let dir = tempfile::tempdir().unwrap();
        let store_address = create_test_session(dir.path());
        crate::session_fixtures::write_transcript_record_suffix(&store_address, 0, &records)
            .unwrap();
        let loaded =
            LoadedTranscript::tail_from_sqlite(store_address.clone(), width, viewport_rows)
                .expect("tail transcript");
        let mut document = TranscriptDocument::from_loaded_transcript(loaded);
        let mut buf = Buffer::new(crate::smelt_edit::BufId(403), Default::default());
        let mut rows = {
            let plan = plan_projection_after_loads(
                &mut document,
                &lua,
                width,
                smelt_view::transcript_buf::ScrollTarget::visible_tail(),
                viewport_rows,
            );
            document.project_planned(&lua, &mut buf, &theme, plan)
        };
        assert_sparse_projection_is_bounded(&mut document, &rows, width, viewport_rows, 0);

        for step in 0..600 {
            if rows.clamped_scroll == 0 {
                break;
            }
            let previous = rows.clamped_scroll;
            let before = materialized_viewport_lines(&buf, &rows, viewport_rows);
            document.set_pending_scroll_intent(TranscriptScrollIntent::UserDelta { rows: -3 });
            let plan = plan_viewport_after_loads(
                &mut document,
                &lua,
                width,
                TranscriptViewportProjectionInput {
                    fallback_scroll_top: previous,
                    follow_tail: false,
                    width_changed: false,
                    previous_width: None,
                },
                viewport_rows,
            );
            let applied = document.project_applied_viewport(&lua, &mut buf, &theme, plan);
            rows = applied.materialized_rows;
            assert_sparse_projection_is_bounded(
                &mut document,
                &rows,
                width,
                viewport_rows,
                step + 1,
            );

            let after = materialized_viewport_lines(&buf, &rows, viewport_rows);
            assert_eq!(
                &after[3..],
                &before[..before.len().saturating_sub(3)],
                "scroll step {step} did not move by three exact content rows: previous={previous}, rows={rows:?}, active={:?}",
                document.active_range(),
            );
            assert!(applied.has_exact_backing(viewport_rows));
            assert!(
                rows.row_base <= rows.clamped_scroll,
                "scroll step {step} resolved before materialized base: {:?}",
                rows
            );
            assert!(
                rows.clamped_scroll
                    .saturating_add(RowIndex::from(viewport_rows))
                    <= rows.row_base.saturating_add(rows.materialized_rows),
                "scroll step {step} viewport is not materialized: {:?}",
                rows
            );
        }
    }

    #[test]
    fn resumed_sparse_skewed_scroll_up_materializes_requested_viewport() {
        let lua = LuaRuntime::new();
        let theme = Theme::default();
        let width = 24;
        let viewport_rows = 12;
        let records = skewed_transcript_records(300);
        let dir = tempfile::tempdir().unwrap();
        let store_address = create_test_session(dir.path());
        crate::session_fixtures::write_transcript_record_suffix(&store_address, 0, &records)
            .unwrap();
        let loaded =
            LoadedTranscript::tail_from_sqlite(store_address.clone(), width, viewport_rows)
                .expect("tail transcript");
        let mut document = TranscriptDocument::from_loaded_transcript(loaded);
        let mut buf = Buffer::new(crate::smelt_edit::BufId(404), Default::default());
        let mut rows = {
            let plan = plan_projection_after_loads(
                &mut document,
                &lua,
                width,
                smelt_view::transcript_buf::ScrollTarget::visible_tail(),
                viewport_rows,
            );
            document
                .project_applied_viewport(&lua, &mut buf, &theme, plan)
                .materialized_rows
        };
        assert_sparse_projection_is_bounded(&mut document, &rows, width, viewport_rows, 0);

        for step in 0..1000 {
            if rows.clamped_scroll == 0 {
                break;
            }
            let previous = rows.clamped_scroll;
            let before = materialized_viewport_lines(&buf, &rows, viewport_rows);
            document.set_pending_scroll_intent(TranscriptScrollIntent::UserDelta { rows: -3 });
            let plan = plan_viewport_after_loads(
                &mut document,
                &lua,
                width,
                TranscriptViewportProjectionInput {
                    fallback_scroll_top: previous,
                    follow_tail: false,
                    width_changed: false,
                    previous_width: None,
                },
                viewport_rows,
            );
            let applied = document.project_applied_viewport(&lua, &mut buf, &theme, plan);
            rows = applied.materialized_rows;
            assert_sparse_projection_is_bounded(
                &mut document,
                &rows,
                width,
                viewport_rows,
                step + 1,
            );

            let after = materialized_viewport_lines(&buf, &rows, viewport_rows);
            assert_eq!(
                after.len(),
                before.len(),
                "scroll step {step} changed visible row count: previous={previous}, rows={rows:?}, active={:?}",
                document.active_range(),
            );
            assert_eq!(
                &after[3..],
                &before[..before.len().saturating_sub(3)],
                "scroll step {step} did not move by three exact tape rows: previous={previous}, rows={rows:?}, active={:?}",
                document.active_range(),
            );
            assert!(
                applied.has_exact_backing(viewport_rows)
                    && buf.lines().iter().any(|line| !line.is_empty()),
                "scroll step {step} materialized only sparse placeholders: rows={rows:?}, active={:?}",
                document.active_range(),
            );
        }
    }

    struct ProjectionHarness<'a> {
        lua: &'a LuaRuntime,
        theme: &'a Theme,
        width: u16,
        viewport_rows: u16,
    }

    fn project_frame_into_window(
        document: &mut TranscriptDocument,
        win: &mut crate::smelt_edit::Window,
        buf: &mut Buffer,
        ctx: ProjectionHarness<'_>,
        follow_tail: bool,
    ) -> crate::smelt_edit::MaterializedRows {
        let cursor_screen_row = win.cursor_screen_row(ctx.viewport_rows);
        let scroll_target = if follow_tail {
            smelt_view::transcript_buf::ScrollTarget::visible_tail()
        } else {
            smelt_view::transcript_buf::ScrollTarget::visible_row(win.scroll_top())
        };
        let plan = plan_projection_after_loads(
            document,
            ctx.lua,
            ctx.width,
            scroll_target,
            ctx.viewport_rows,
        );
        let rows = document.project_planned(ctx.lua, buf, ctx.theme, plan);
        win.apply_materialized_rows(rows);
        win.set_resolved_scroll(rows.clamped_scroll);
        win.ensure_layout(buf, ctx.width);
        win.refresh_document_view_position_from_buffer(buf);
        if let Some(screen_row) = cursor_screen_row {
            win.restore_cursor_screen_row(buf, screen_row);
        }
        rows
    }

    fn project_local_delta_into_window(
        document: &mut TranscriptDocument,
        win: &mut crate::smelt_edit::Window,
        buf: &mut Buffer,
        ctx: ProjectionHarness<'_>,
        fallback_scroll_top: RowIndex,
        delta: isize,
    ) -> crate::smelt_edit::MaterializedRows {
        let cursor_screen_row = win.cursor_screen_row(ctx.viewport_rows);
        document.set_pending_scroll_intent(TranscriptScrollIntent::UserDelta { rows: delta });
        let plan = plan_viewport_after_loads(
            document,
            ctx.lua,
            ctx.width,
            TranscriptViewportProjectionInput {
                fallback_scroll_top,
                follow_tail: false,
                width_changed: false,
                previous_width: None,
            },
            ctx.viewport_rows,
        );
        let rows = document
            .project_applied_viewport(ctx.lua, buf, ctx.theme, plan)
            .materialized_rows;
        win.apply_materialized_rows(rows);
        win.set_resolved_scroll(rows.clamped_scroll);
        win.ensure_layout(buf, ctx.width);
        win.refresh_document_view_position_from_buffer(buf);
        if let Some(screen_row) = cursor_screen_row {
            win.restore_cursor_screen_row(buf, screen_row);
        }
        rows
    }

    fn project_scrollbar_fraction_into_window(
        document: &mut TranscriptDocument,
        win: &mut crate::smelt_edit::Window,
        buf: &mut Buffer,
        ctx: ProjectionHarness<'_>,
        thumb_top: u16,
        max_thumb_top: u16,
    ) -> AppliedTranscriptViewport {
        document.set_pending_scroll_intent(TranscriptScrollIntent::ScrollbarFraction {
            numerator: u64::from(thumb_top),
            denominator: u64::from(max_thumb_top),
        });
        let plan = plan_viewport_after_loads(
            document,
            ctx.lua,
            ctx.width,
            TranscriptViewportProjectionInput {
                fallback_scroll_top: win.scroll_top(),
                follow_tail: false,
                width_changed: false,
                previous_width: None,
            },
            ctx.viewport_rows,
        );
        let applied = document.project_applied_viewport(ctx.lua, buf, ctx.theme, plan);
        win.apply_materialized_rows(applied.materialized_rows);
        win.set_resolved_scroll(applied.materialized_rows.clamped_scroll);
        win.ensure_layout(buf, ctx.width);
        win.refresh_document_view_position_from_buffer(buf);
        applied
    }

    fn transcript_window() -> crate::smelt_edit::Window {
        crate::smelt_edit::Window::new(
            crate::smelt_edit::WinId(1),
            crate::smelt_edit::BufId(1),
            crate::smelt_edit::WindowConfig::default(),
        )
    }

    #[test]
    fn resumed_sparse_window_wheel_scroll_up_keeps_moving() {
        let lua = LuaRuntime::new();
        let theme = Theme::default();
        let width = 24;
        let viewport_rows = 12;
        let records = varied_transcript_records(400);
        let dir = tempfile::tempdir().unwrap();
        let store_address = create_test_session(dir.path());
        crate::session_fixtures::write_transcript_record_suffix(&store_address, 0, &records)
            .unwrap();
        let loaded =
            LoadedTranscript::tail_from_sqlite(store_address.clone(), width, viewport_rows)
                .expect("tail transcript");
        let mut document = TranscriptDocument::from_loaded_transcript(loaded);
        let mut win = transcript_window();
        let mut buf = Buffer::new(crate::smelt_edit::BufId(1), Default::default());
        let ctx = || ProjectionHarness {
            lua: &lua,
            theme: &theme,
            width,
            viewport_rows,
        };
        project_frame_into_window(&mut document, &mut win, &mut buf, ctx(), true);

        for step in 0..200 {
            if win.scroll_top() == 0 {
                break;
            }
            let previous = win.scroll_top();
            let previous_rows = win
                .materialized_rows()
                .expect("materialized transcript rows");
            let before = materialized_viewport_lines(&buf, &previous_rows, viewport_rows);
            let rows = project_local_delta_into_window(
                &mut document,
                &mut win,
                &mut buf,
                ctx(),
                previous,
                -3,
            );
            let after = materialized_viewport_lines(&buf, &rows, viewport_rows);
            assert_eq!(
                &after[3..],
                &before[..before.len().saturating_sub(3)],
                "wheel step {step} did not move by three exact content rows: previous={previous}, resolved={}, rows={rows:?}, active={:?}",
                win.scroll_top(),
                document.active_range(),
            );
            assert_eq!(win.scroll_top(), rows.clamped_scroll);
        }
    }

    #[test]
    fn resumed_sparse_window_wheel_scroll_down_is_monotonic_and_does_not_snap_back() {
        let lua = LuaRuntime::new();
        let theme = Theme::default();
        let width = 24;
        let viewport_rows = 12;
        let records = skewed_transcript_records(300);
        let dir = tempfile::tempdir().unwrap();
        let store_address = create_test_session(dir.path());
        crate::session_fixtures::write_transcript_record_suffix(&store_address, 0, &records)
            .unwrap();
        let loaded =
            LoadedTranscript::tail_from_sqlite(store_address.clone(), width, viewport_rows)
                .expect("tail transcript");
        let mut document = TranscriptDocument::from_loaded_transcript(loaded);
        let mut win = transcript_window();
        let mut buf = Buffer::new(crate::smelt_edit::BufId(2), Default::default());
        let ctx = || ProjectionHarness {
            lua: &lua,
            theme: &theme,
            width,
            viewport_rows,
        };
        project_frame_into_window(&mut document, &mut win, &mut buf, ctx(), true);
        win.pin_scroll(0);
        project_frame_into_window(&mut document, &mut win, &mut buf, ctx(), false);

        let mut steps = 0;
        for step in 0..300 {
            let previous = win.scroll_top();
            win.pan_by_lines(&buf, 3, viewport_rows);
            let requested = win.scroll_top();
            if requested == previous {
                break;
            }
            let rows = project_frame_into_window(&mut document, &mut win, &mut buf, ctx(), false);
            assert!(
                win.scroll_top() > previous,
                "wheel step {step} reversed or stalled: previous={previous}, requested={requested}, resolved={}, rows={rows:?}, active={:?}",
                win.scroll_top(),
                document.active_range(),
            );
            assert_eq!(
                win.scroll_top(),
                requested,
                "wheel step {step} projection did not honor the requested scroll"
            );
            steps += 1;
        }
        assert!(steps > 0, "scroll-down scenario did not move");

        let settled = win.scroll_top();
        let rows = project_frame_into_window(&mut document, &mut win, &mut buf, ctx(), false);
        assert_eq!(
            win.scroll_top(),
            settled,
            "idle projection snapped after scroll-down settled: rows={rows:?}, active={:?}",
            document.active_range(),
        );
    }

    #[test]
    fn resumed_sparse_drag_select_autoscroll_up_keeps_moving() {
        let lua = LuaRuntime::new();
        let theme = Theme::default();
        let width = 24;
        let viewport_rows = 12;
        let records = varied_transcript_records(400);
        let dir = tempfile::tempdir().unwrap();
        let store_address = create_test_session(dir.path());
        crate::session_fixtures::write_transcript_record_suffix(&store_address, 0, &records)
            .unwrap();
        let loaded =
            LoadedTranscript::tail_from_sqlite(store_address.clone(), width, viewport_rows)
                .expect("tail transcript");
        let mut document = TranscriptDocument::from_loaded_transcript(loaded);
        let mut win = transcript_window();
        let mut buf = Buffer::new(crate::smelt_edit::BufId(1), Default::default());
        let ctx = || ProjectionHarness {
            lua: &lua,
            theme: &theme,
            width,
            viewport_rows,
        };
        let mut rows = project_frame_into_window(&mut document, &mut win, &mut buf, ctx(), true);
        let viewport = crate::smelt_edit::WindowViewport::new(
            smelt_term::Rect::new(0, 0, width, viewport_rows),
            width,
            rows.total_rows,
            win.scroll_top(),
            None,
        );
        win.viewport = Some(viewport);
        for (kind, row) in [
            (
                crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
                viewport_rows - 1,
            ),
            (
                crossterm::event::MouseEventKind::Drag(crossterm::event::MouseButton::Left),
                0,
            ),
        ] {
            let event = crossterm::event::MouseEvent {
                kind,
                row,
                column: 0,
                modifiers: crossterm::event::KeyModifiers::NONE,
            };
            win.handle_row_mouse(&buf, event, 1, std::time::Instant::now());
        }

        for step in 0..200 {
            if win.scroll_top() == 0 {
                break;
            }
            let previous = win.scroll_top();
            let before = materialized_viewport_lines(&buf, &rows, viewport_rows);
            assert!(
                win.drag_autoscroll_step(&buf, viewport_rows, -1),
                "drag step {step} did not move before projection"
            );
            let requested = win.scroll_top();
            rows = project_local_delta_into_window(
                &mut document,
                &mut win,
                &mut buf,
                ctx(),
                previous,
                -1,
            );
            let state = win.document_view_state();
            let after = materialized_viewport_lines(&buf, &rows, viewport_rows);
            assert_eq!(
                after.len(),
                before.len(),
                "drag step {step} changed visible row count: previous={previous}, requested={requested}, rows={rows:?}, active={:?}",
                document.active_range(),
            );
            assert_eq!(
                &after[1..],
                &before[..before.len().saturating_sub(1)],
                "drag step {step} did not move by one exact tape row: previous={previous}, requested={requested}, rows={rows:?}, active={:?}",
                document.active_range(),
            );
            assert_eq!(
                state.cursor.row,
                win.scroll_top(),
                "drag step {step} selection end left the row under the pointer"
            );
        }
    }

    #[test]
    fn resumed_sparse_scrollbar_total_matches_full_transcript_truth_for_fixed_rows() {
        let lua = LuaRuntime::new();
        let theme = Theme::default();
        let width = 32;
        let viewport_rows = 12;
        let source = fixed_transcript(240);
        let records = source.history.block_records();
        let mut full_document = TranscriptDocument::from_transcript(source);
        let mut full_buf = Buffer::new(crate::smelt_edit::BufId(2), Default::default());
        let full_rows = {
            let plan = full_document.plan_projection_measured(
                &lua,
                width,
                smelt_view::transcript_buf::ScrollTarget::visible_tail(),
                viewport_rows,
            );
            full_document.project_planned(
                &lua,
                &mut full_buf,
                &theme,
                plan.expect("projection plan"),
            )
        };

        let dir = tempfile::tempdir().unwrap();
        let store_address = create_test_session(dir.path());
        crate::session_fixtures::write_transcript_record_suffix(&store_address, 0, &records)
            .unwrap();
        let loaded =
            LoadedTranscript::tail_from_sqlite(store_address.clone(), width, viewport_rows)
                .expect("tail transcript");
        let mut sparse_document = TranscriptDocument::from_loaded_transcript(loaded);
        let mut sparse_buf = Buffer::new(crate::smelt_edit::BufId(3), Default::default());
        let sparse_rows = {
            let plan = plan_projection_after_loads(
                &mut sparse_document,
                &lua,
                width,
                smelt_view::transcript_buf::ScrollTarget::visible_tail(),
                viewport_rows,
            );
            sparse_document.project_planned(&lua, &mut sparse_buf, &theme, plan)
        };

        assert_eq!(sparse_rows.total_rows, full_rows.total_rows);
        let bar = crate::smelt_edit::ScrollbarState::new(
            width.saturating_sub(1),
            sparse_rows.total_rows,
            viewport_rows,
        )
        .expect("scrollbar");
        assert_eq!(bar.total_rows, full_rows.total_rows);
        assert_eq!(bar.viewport_rows, viewport_rows);
    }

    #[test]
    fn resumed_sparse_scrollbar_extent_tracks_heterogeneous_rendered_truth() {
        let lua = LuaRuntime::new();
        let theme = Theme::default();
        let viewport_rows = 18;
        let source = extent_accuracy_transcript(600);
        let records = source.history.block_records();
        let dir = tempfile::tempdir().unwrap();
        let store_address = create_test_session(dir.path());
        crate::session_fixtures::write_transcript_record_suffix(&store_address, 0, &records)
            .unwrap();
        let store = SqliteTranscriptStore::open_read_only(&store_address).unwrap();

        for width in [24, 47, 80, 137] {
            let mut full_document =
                TranscriptDocument::from_transcript(extent_accuracy_transcript(records.len()));
            let exact_total = full_document.build_rows(&lua, width, &theme).len() as RowIndex;
            let exact_layout = full_document.materialize_exact_loaded_block_layout(&lua, width);

            let loaded =
                LoadedTranscript::tail_from_sqlite(store_address.clone(), width, viewport_rows)
                    .expect("tail transcript");
            let mut sparse_document = TranscriptDocument::from_loaded_transcript(loaded);
            let estimated_total = sparse_document.total_rows(&lua, width);
            let total_error = estimated_total.abs_diff(exact_total);
            assert!(
                total_error.saturating_mul(100) <= exact_total.saturating_mul(10),
                "width {width} extent error exceeded 10%: exact={exact_total}, estimated={estimated_total}, error={total_error}"
            );
            let exact_bar = crate::smelt_edit::ScrollbarState::new(
                width.saturating_sub(1),
                exact_total,
                viewport_rows,
            )
            .expect("exact scrollbar");
            let estimated_bar = crate::smelt_edit::ScrollbarState::new(
                width.saturating_sub(1),
                estimated_total,
                viewport_rows,
            )
            .expect("estimated scrollbar");

            for record_index in [records.len() / 4, records.len() / 2, records.len() * 3 / 4] {
                let mut prefix_document =
                    TranscriptDocument::from_transcript(extent_accuracy_transcript(record_index));
                let exact_prefix =
                    prefix_document.build_rows(&lua, width, &theme).len() as RowIndex;
                let estimated_prefix =
                    store.estimated_record_rows(width, 0..record_index).unwrap() as RowIndex;
                let exact_fraction = exact_prefix.saturating_mul(10_000) / exact_total.max(1);
                let estimated_fraction =
                    estimated_prefix.saturating_mul(10_000) / estimated_total.max(1);
                let fraction_error = exact_fraction.abs_diff(estimated_fraction);
                assert!(
                    fraction_error <= 500,
                    "width {width} prefix fraction error exceeded 5 points at record {record_index}: exact={exact_fraction}, estimated={estimated_fraction}, exact_prefix={exact_prefix}, estimated_prefix={estimated_prefix}"
                );
                let exact_thumb = exact_bar.metrics(exact_prefix).thumb_top;
                let estimated_thumb = estimated_bar.metrics(estimated_prefix).thumb_top;
                assert!(
                    exact_thumb.abs_diff(estimated_thumb) <= 1,
                    "width {width} thumb position differed by more than one cell at record {record_index}: exact={exact_thumb}, estimated={estimated_thumb}"
                );
            }

            for thumb_top in [4, 8, 13] {
                let exact_row = exact_bar.metrics(0).scroll_from_thumb_top(thumb_top);
                let estimated_row = estimated_bar.metrics(0).scroll_from_thumb_top(thumb_top);
                let exact_block_id = exact_layout
                    .iter()
                    .rev()
                    .find(|(_, first_row, _)| *first_row <= exact_row)
                    .map(|(block_id, _, _)| *block_id)
                    .expect("exact block at scrollbar position");
                let exact_record = full_document
                    .record_index_for_block_id(exact_block_id)
                    .expect("exact source record");
                let estimated_record = sparse_document
                    .record_at_row(width, estimated_row)
                    .expect("estimated source record")
                    .0;
                assert!(
                    exact_record.abs_diff(estimated_record) <= records.len() / 20,
                    "width {width} thumb {thumb_top} selected a source position more than 5% away: exact_record={exact_record}, estimated_record={estimated_record}"
                );
            }
        }
    }

    #[test]
    fn resumed_sparse_scrollbar_click_and_drag_requests_do_not_snap_back() {
        let lua = LuaRuntime::new();
        let theme = Theme::default();
        let width = 32;
        let viewport_rows = 12;
        let source = fixed_transcript(240);
        let records = source.history.block_records();
        let mut full_document = TranscriptDocument::from_transcript(source);
        let mut full_buf = Buffer::new(crate::smelt_edit::BufId(2), Default::default());
        let full_rows = {
            let plan = full_document.plan_projection_measured(
                &lua,
                width,
                smelt_view::transcript_buf::ScrollTarget::visible_tail(),
                viewport_rows,
            );
            full_document.project_planned(
                &lua,
                &mut full_buf,
                &theme,
                plan.expect("projection plan"),
            )
        };

        let dir = tempfile::tempdir().unwrap();
        let store_address = create_test_session(dir.path());
        crate::session_fixtures::write_transcript_record_suffix(&store_address, 0, &records)
            .unwrap();
        let loaded =
            LoadedTranscript::tail_from_sqlite(store_address.clone(), width, viewport_rows)
                .expect("tail transcript");
        let mut document = TranscriptDocument::from_loaded_transcript(loaded);
        let mut win = transcript_window();
        let mut buf = Buffer::new(crate::smelt_edit::BufId(1), Default::default());
        let ctx = || ProjectionHarness {
            lua: &lua,
            theme: &theme,
            width,
            viewport_rows,
        };
        let sparse_rows = project_frame_into_window(&mut document, &mut win, &mut buf, ctx(), true);
        assert_eq!(sparse_rows.total_rows, full_rows.total_rows);

        let full_bar = crate::smelt_edit::ScrollbarState::new(
            width.saturating_sub(1),
            full_rows.total_rows,
            viewport_rows,
        )
        .expect("full scrollbar");
        let sparse_bar = crate::smelt_edit::ScrollbarState::new(
            width.saturating_sub(1),
            sparse_rows.total_rows,
            viewport_rows,
        )
        .expect("sparse scrollbar");

        let sparse_metrics = sparse_bar.metrics(0);
        let full_metrics = full_bar.metrics(0);
        let mut previous = None;
        for rel_row in 0..viewport_rows {
            let request =
                sparse_metrics.scroll_from_thumb_top(sparse_metrics.thumb_top_for_click(rel_row));
            let full_request =
                full_metrics.scroll_from_thumb_top(full_metrics.thumb_top_for_click(rel_row));
            assert_eq!(
                request, full_request,
                "click row {rel_row} mapped differently"
            );

            let thumb_top = sparse_metrics.thumb_top_for_click(rel_row);
            let applied = project_scrollbar_fraction_into_window(
                &mut document,
                &mut win,
                &mut buf,
                ctx(),
                thumb_top,
                sparse_metrics.max_thumb_top,
            );
            assert!(applied.has_exact_backing(viewport_rows));
            let resolved_thumb = sparse_bar.metrics(win.scroll_top()).thumb_top;
            assert!(
                resolved_thumb.abs_diff(thumb_top) <= 1,
                "click row {rel_row} projected thumb {resolved_thumb} away from target {thumb_top}: requested={request}, resolved={}",
                win.scroll_top()
            );
            if let Some(previous) = previous {
                assert!(
                    resolved_thumb >= previous,
                    "click row {rel_row} moved backward: previous_thumb={previous}, current_thumb={resolved_thumb}"
                );
            }
            previous = Some(resolved_thumb);
        }

        for thumb_top in 0..=sparse_metrics.max_thumb_top {
            let request = sparse_metrics.scroll_from_thumb_top(thumb_top);
            assert_eq!(
                request,
                full_metrics.scroll_from_thumb_top(thumb_top),
                "thumb row {thumb_top} mapped differently"
            );
            let applied = project_scrollbar_fraction_into_window(
                &mut document,
                &mut win,
                &mut buf,
                ctx(),
                thumb_top,
                sparse_metrics.max_thumb_top,
            );
            assert!(applied.has_exact_backing(viewport_rows));
            let resolved_thumb = sparse_bar.metrics(win.scroll_top()).thumb_top;
            assert!(
                resolved_thumb.abs_diff(thumb_top) <= 1,
                "thumb row {thumb_top} resolved to {resolved_thumb} for scroll {}",
                win.scroll_top()
            );
        }
    }

    #[test]
    fn sparse_previous_navigation_block_preserves_active_record_window() {
        let dir = tempfile::tempdir().unwrap();
        let mut source = Transcript::new();
        for idx in 0..100 {
            if idx == 0 || idx == 50 || idx == 80 {
                source.push(Block::User {
                    text: format!("user {idx}"),
                    image_labels: Vec::new(),
                    command: false,
                    sent_at_ms: None,
                });
            } else {
                source.push(Block::Text {
                    content: format!("assistant {idx}").into(),
                });
            }
        }
        let records = source.history.block_records();
        let store_address = create_test_session(dir.path());
        crate::session_fixtures::write_transcript_record_suffix(&store_address, 0, &records)
            .unwrap();
        let document = TranscriptDocument::from_loaded_transcript(sparse_loaded_transcript(
            &records,
            68..100,
            Some(store_address.clone()),
        ));
        let active_before = document.active_range();
        assert!(!active_history_contains(&document, "user 0"));
        assert!(!active_history_contains(&document, "user 50"));

        let previous = document
            .previous_navigation_block(&["user"])
            .expect("previous user block outside the active window");

        assert_eq!(previous.record_index, 50);
        assert_eq!(previous.block_id, BlockId::new(50));
        assert_eq!(previous.role, "user");
        assert_eq!(previous.first_line, "user 50");

        let next = document
            .next_navigation_block(&["user"])
            .expect("next user block in the active window");

        assert_eq!(next.record_index, 80);
        assert_eq!(next.block_id, BlockId::new(80));
        assert_eq!(next.role, "user");
        assert_eq!(next.first_line, "user 80");
        assert_eq!(document.active_range(), active_before);
        assert!(!active_history_contains(&document, "user 0"));
        assert!(!active_history_contains(&document, "user 50"));
    }

    #[test]
    fn reveal_block_intent_places_target_at_requested_screen_row() {
        let lua = LuaRuntime::new();
        let theme = Theme::default();
        let width = 80;
        let viewport_rows = 6;
        let record_index = 100;
        let top_padding = 2;
        let dir = tempfile::tempdir().unwrap();
        let mut source = Transcript::new();
        for idx in 0..200 {
            if idx == record_index {
                source.push(Block::User {
                    text: format!("user {idx}"),
                    image_labels: Vec::new(),
                    command: false,
                    sent_at_ms: None,
                });
            } else {
                source.push(Block::Text {
                    content: format!("assistant {idx}").into(),
                });
            }
        }
        let records = source.history.block_records();
        let store_address = create_test_session(dir.path());
        crate::session_fixtures::write_transcript_record_suffix(&store_address, 0, &records)
            .unwrap();
        let mut document = TranscriptDocument::from_loaded_transcript(sparse_loaded_transcript(
            &records,
            160..200,
            Some(store_address.clone()),
        ));
        let block_id = BlockId::new(record_index as u64);

        document.set_pending_scroll_intent(TranscriptScrollIntent::RevealBlock {
            record_index,
            block_id,
            screen_padding_top: top_padding,
            cursor: None,
        });
        let plan = plan_viewport_after_loads(
            &mut document,
            &lua,
            width,
            TranscriptViewportProjectionInput {
                fallback_scroll_top: 0,
                follow_tail: false,
                width_changed: false,
                previous_width: None,
            },
            viewport_rows,
        );
        let mut buf = Buffer::new(crate::smelt_edit::BufId(911), Default::default());
        let rows = document.project_planned(&lua, &mut buf, &theme, plan);
        let first_scroll = rows.clamped_scroll;
        let reveal = document
            .record_block_reveal_position(&lua, width, record_index, 0, viewport_rows)
            .expect("revealed block position");
        assert_eq!(reveal.block_id, block_id);
        assert_eq!(
            reveal.target_row.saturating_sub(rows.clamped_scroll),
            top_padding
        );
        assert!(active_history_contains(&document, "user 100"));

        let active_start = document
            .active_range()
            .expect("active reveal window")
            .start
            .get();
        assert!(active_start > 0);
        document.observe_record_rows(width, 0, 125);
        document.set_pending_scroll_intent(TranscriptScrollIntent::RevealBlock {
            record_index,
            block_id,
            screen_padding_top: top_padding,
            cursor: None,
        });
        let plan = plan_viewport_after_loads(
            &mut document,
            &lua,
            width,
            TranscriptViewportProjectionInput {
                fallback_scroll_top: rows.clamped_scroll,
                follow_tail: false,
                width_changed: false,
                previous_width: None,
            },
            viewport_rows,
        );
        let rows = document.project_planned(&lua, &mut buf, &theme, plan);
        assert_ne!(rows.clamped_scroll, first_scroll);
        let reveal = document
            .record_block_reveal_position(&lua, width, record_index, 0, viewport_rows)
            .expect("revealed block position after prefix refinement");
        assert_eq!(
            reveal.target_row.saturating_sub(rows.clamped_scroll),
            top_padding
        );
    }

    #[test]
    fn viewport_anchor_preserves_record_block_across_window_replacement() {
        let lua = LuaRuntime::new();
        let theme = Theme::default();
        let width = 80;
        let viewport_rows = 6;
        let record_index = 50;
        let dir = tempfile::tempdir().unwrap();
        let mut source = Transcript::new();
        for idx in 0..100 {
            if idx == record_index {
                source.push(Block::User {
                    text: format!("user {idx}"),
                    image_labels: Vec::new(),
                    command: false,
                    sent_at_ms: None,
                });
            } else {
                source.push(Block::Text {
                    content: format!("assistant {idx}").into(),
                });
            }
        }
        let records = source.history.block_records();
        let store_address = create_test_session(dir.path());
        crate::session_fixtures::write_transcript_record_suffix(&store_address, 0, &records)
            .unwrap();
        let mut document = TranscriptDocument::from_loaded_transcript(sparse_loaded_transcript(
            &records,
            80..100,
            Some(store_address.clone()),
        ));
        let block_id = BlockId::new(record_index as u64);
        let mut buf = Buffer::new(crate::smelt_edit::BufId(912), Default::default());

        document.set_pending_scroll_intent(TranscriptScrollIntent::RevealBlock {
            record_index,
            block_id,
            screen_padding_top: 0,
            cursor: None,
        });
        let plan = plan_viewport_after_loads(
            &mut document,
            &lua,
            width,
            TranscriptViewportProjectionInput {
                fallback_scroll_top: 0,
                follow_tail: false,
                width_changed: false,
                previous_width: None,
            },
            viewport_rows,
        );
        let rows = document.project_planned(&lua, &mut buf, &theme, plan);
        let anchor = match document.viewport.state.resolved_anchor {
            Some(TranscriptResolvedViewportAnchor {
                top: TranscriptScrollAnchor::Content(anchor),
                ..
            }) => anchor,
            other => panic!("expected content viewport anchor, got {other:?}"),
        };
        assert_eq!(anchor.record_index, record_index);
        assert_eq!(anchor.block_id, block_id);
        assert_eq!(anchor.block_row_offset, 0);
        assert_eq!(anchor.bias, TranscriptAnchorBias::Top);
        assert_eq!(anchor.fallback_row, rows.clamped_scroll);
        let mark = document.mark_position(
            &lua,
            width,
            crate::smelt_edit::DocPosition {
                row: rows.clamped_scroll,
                byte_col: 0,
            },
        );
        let position = mark
            .at
            .expect("position preservation should store its content");
        let position_node_anchor = position
            .anchor
            .expect("position preservation should store a node anchor");
        assert_eq!(position.record, record_index);
        assert_eq!(position_node_anchor.block_id, block_id);

        let tail = smelt_store::TranscriptRecordOffset::new(80)
            ..smelt_store::TranscriptRecordOffset::new(100);
        if !document.activate_record_window(tail.clone(), false) {
            assert!(document.service_pending_window_load_for_test());
        }
        assert_eq!(document.active_range(), Some(tail));
        assert!(!active_history_contains(&document, "user 50"));

        let plan = plan_viewport_after_loads(
            &mut document,
            &lua,
            width,
            TranscriptViewportProjectionInput {
                fallback_scroll_top: rows.clamped_scroll.saturating_add(999),
                follow_tail: false,
                width_changed: false,
                previous_width: None,
            },
            viewport_rows,
        );
        let _rows = document.project_planned(&lua, &mut buf, &theme, plan);
        assert!(active_history_contains(&document, "user 50"));
        let anchor_after = match document.viewport.state.resolved_anchor {
            Some(TranscriptResolvedViewportAnchor {
                top: TranscriptScrollAnchor::Content(anchor),
                ..
            }) => anchor,
            other => panic!("expected preserved content viewport anchor, got {other:?}"),
        };
        assert_eq!(anchor_after.record_index, record_index);
        assert_eq!(anchor_after.block_id, block_id);
        assert_eq!(anchor_after.block_row_offset, anchor.block_row_offset);
    }

    #[test]
    fn node_anchors_follow_child_block_when_group_identity_changes() {
        let lua = LuaRuntime::new();
        let width = 80;
        let mut source = Transcript::new();
        for (index, name) in ["read_file", "grep"].into_iter().enumerate() {
            source.push_tool_call(
                Block::ToolCall {
                    call_id: format!("group-call-{index}"),
                    name: name.into(),
                    summary: format!("{name} complete").into(),
                    args: HashMap::new().into(),
                },
                ToolState {
                    status: ToolStatus::Ok,
                    elapsed: Some(Duration::from_millis(1)),
                    called_at_ms: None,
                    elapsed_active: false,
                    output: Some(Box::new(smelt_transcript::transcript_model::ToolOutput {
                        content: format!("{name} output").into(),
                        is_error: false,
                        metadata: None,
                        content_fields: Vec::new(),
                    })),
                    user_message: None,
                    preview_output: None,
                    in_background: false,
                    background_outcome: None,
                },
            );
        }
        let first_child = source.history.window()[0];
        let mut document = TranscriptDocument::from_transcript(source);
        let original = document
            .node_metadata_at_row(&lua, width, 0)
            .expect("built-in explore group");
        assert!(matches!(
            original.id,
            smelt_view::transcript_scene::RenderNodeId::Group(_)
        ));
        let position = DocPosition {
            row: original.first_row + original.rows - 1,
            byte_col: 0,
        };
        let mark = document.mark_position(&lua, width, position);
        assert_eq!(
            mark.at
                .and_then(|at| at.anchor)
                .expect("stable group anchor")
                .block_id,
            first_child
        );
        let search_anchor = document.search_anchor_at_row(&lua, width, position.row);
        assert!(matches!(
            search_anchor,
            TranscriptSearchAnchor::Content(anchor) if anchor.block_id == first_child
        ));

        lua.lua
            .load(
                r#"
                smelt.transcript.groups.register({
                  name = "replacement_explore",
                  priority = 1000,
                  min = 2,
                  default_view = "collapsed",
                  selector = {
                    kind = "tool",
                    names = { "read_file", "grep" },
                    terminal = true,
                  },
                })
                smelt.transcript.extend_renderer("test.replacement_explore", function(next, node, ctx)
                  if node.kind ~= "group" or node.name ~= "replacement_explore" then
                    return next(node, ctx)
                  end
                  return smelt.layout.vbox({
                    smelt.layout.text("replacement"),
                    smelt.layout.text("details"),
                  })
                end)
                "#,
            )
            .exec()
            .expect("register replacement transcript group");

        let resolved = document.position_of_mark(&lua, width, mark);
        let replacement = document
            .node_metadata_at_row(&lua, width, resolved.row)
            .expect("replacement group at resolved cursor");
        assert!(matches!(
            replacement.id,
            smelt_view::transcript_scene::RenderNodeId::Group(_)
        ));
        assert_ne!(replacement.id, original.id);
        assert!(resolved.row >= replacement.first_row);
        assert!(resolved.row < replacement.first_row + replacement.rows);

        let resolved_search = document
            .row_for_search_anchor(&lua, width, 20, search_anchor, 0, None)
            .expect("search anchor follows replacement group");
        let search_replacement = document
            .node_metadata_at_row(&lua, width, resolved_search)
            .expect("replacement group at resolved search row");
        assert_eq!(search_replacement.id, replacement.id);
    }

    #[test]
    fn sparse_tail_projection_keeps_the_loaded_resume_window_active() {
        let lua = LuaRuntime::new();
        let dir = tempfile::tempdir().unwrap();
        let records = transcript_records(900);
        let store_address = create_test_session(dir.path());
        crate::session_fixtures::write_transcript_record_suffix(&store_address, 0, &records)
            .unwrap();
        let mut document = TranscriptDocument::from_loaded_transcript(sparse_loaded_transcript(
            &records,
            860..900,
            Some(store_address.clone()),
        ));
        let active_before = document.active_range();
        let loaded_before = document.history().window().len();

        for _ in 0..3 {
            plan_projection_after_loads(
                &mut document,
                &lua,
                80,
                smelt_view::transcript_buf::ScrollTarget::visible_tail(),
                10,
            );
        }

        assert_eq!(document.active_range(), active_before);
        assert_eq!(document.history().window().len(), loaded_before);
    }

    #[test]
    fn centered_record_window_contains_every_requested_record() {
        let records = transcript_records(700);
        let mut document = TranscriptDocument::from_loaded_transcript(sparse_loaded_transcript(
            &records,
            0..512,
            None,
        ));

        for center in 0..records.len() {
            let range = document
                .record_window_for(100, 32, WindowTarget::centered(center))
                .expect("a window");
            assert!(
                range.start.get() <= center && center < range.end.get(),
                "record {center} escaped window {:?}",
                range.start.get()..range.end.get()
            );
        }
    }

    #[test]
    fn sparse_row_jump_loads_bounded_record_window() {
        let lua = LuaRuntime::new();
        let dir = tempfile::tempdir().unwrap();
        let records = transcript_records(2000);
        let store_address = create_test_session(dir.path());
        crate::session_fixtures::write_transcript_record_suffix(&store_address, 0, &records)
            .unwrap();
        let mut document = TranscriptDocument::from_loaded_transcript(sparse_loaded_transcript(
            &records,
            1968..2000,
            Some(store_address.clone()),
        ));
        let row = 2000;
        let (target, _) = document.record_at_row(80, row).unwrap();

        let _plan = plan_projection_after_loads(
            &mut document,
            &lua,
            80,
            smelt_view::transcript_buf::ScrollTarget::visible_row(row),
            10,
        );
        let active = document.active_range().unwrap();

        assert!(active.start.get() <= target && target < active.end.get());
        assert!(active.start.get() > 0);
        assert!(active.end.get() < records.len());
        assert!(active_history_contains(
            &document,
            &format!("block {target}")
        ));
        assert!(!active_history_contains(&document, "block 1990"));
        assert_window_rows_bounded(&mut document, 80, 10, "row jump");
    }

    #[test]
    fn sparse_nearby_scroll_reuses_active_record_window() {
        let lua = LuaRuntime::new();
        let records = transcript_records(100);
        let mut document = TranscriptDocument::from_loaded_transcript(sparse_loaded_transcript(
            &records,
            40..48,
            None,
        ));
        let active_before = document.active_range();

        let _plan = document.plan_projection_measured(
            &lua,
            80,
            smelt_view::transcript_buf::ScrollTarget::visible_row(82),
            10,
        );

        assert_eq!(document.active_range(), active_before);
        assert!(active_history_contains(&document, "block 40"));
    }

    #[test]
    fn approximate_row_seek_reanchors_to_loaded_content() {
        let lua = LuaRuntime::new();
        let theme = Theme::default();
        let width = 80;
        let viewport_rows = 10;
        let records = transcript_records(100);
        let dir = tempfile::tempdir().unwrap();
        let store_address = create_test_session(dir.path());
        crate::session_fixtures::write_transcript_record_suffix(&store_address, 0, &records)
            .unwrap();
        let mut document = TranscriptDocument::from_loaded_transcript(sparse_loaded_transcript(
            &records,
            68..100,
            Some(store_address.clone()),
        ));
        let mut buf = Buffer::new(crate::smelt_edit::BufId(416), Default::default());

        document.set_pending_scroll_intent(TranscriptScrollIntent::ApproximateRowSeek(80));
        let plan = plan_viewport_after_loads(
            &mut document,
            &lua,
            width,
            TranscriptViewportProjectionInput {
                fallback_scroll_top: 80,
                follow_tail: false,
                width_changed: false,
                previous_width: None,
            },
            viewport_rows,
        );
        let applied = document.project_applied_viewport(&lua, &mut buf, &theme, plan);

        assert!(applied.has_exact_backing(viewport_rows));
        assert!(active_history_contains(&document, "block 40"));
        let anchor = match document.viewport.state.resolved_anchor {
            Some(TranscriptResolvedViewportAnchor {
                top: TranscriptScrollAnchor::Content(anchor),
                ..
            }) => anchor,
            other => panic!("far seek should re-anchor to loaded content, got {other:?}"),
        };
        assert_eq!(anchor.record_index, 40);
        assert_eq!(anchor.block_id, BlockId::new(40));
        assert_eq!(
            document.viewport.state.mode,
            TranscriptViewportMode::Anchored
        );
    }

    #[test]
    fn sparse_average_rows_stays_stable_when_switching_loaded_windows() {
        let lua = LuaRuntime::new();
        let mut source = Transcript::new();
        for idx in 0..100 {
            let content = if idx >= 68 {
                format!("block {idx} {}", "long text ".repeat(40))
            } else {
                format!("block {idx}")
            };
            source.push(Block::Text {
                content: content.into(),
            });
        }
        let records = source.history.block_records();
        let mut document = TranscriptDocument::from_loaded_transcript(sparse_loaded_transcript(
            &records,
            68..100,
            None,
        ));
        assert!(document.merge_record_window(LoadedRecordWindow {
            start: smelt_store::TranscriptRecordOffset::new(40),
            total_count: records.len(),
            records: records_with_ids(&records[40..48], 40),
            above: None,
        }));
        let average_before = document.approximate_average_record_rows(20);

        let _plan = document.plan_projection_measured(
            &lua,
            20,
            smelt_view::transcript_buf::ScrollTarget::visible_tail(),
            10,
        );

        assert_eq!(document.approximate_average_record_rows(20), average_before);
    }

    #[test]
    fn sparse_tail_target_reactivates_loaded_tail_window() {
        let lua = LuaRuntime::new();
        let dir = tempfile::tempdir().unwrap();
        let records = transcript_records(2000);
        let store_address = create_test_session(dir.path());
        crate::session_fixtures::write_transcript_record_suffix(&store_address, 0, &records)
            .unwrap();
        let mut document = TranscriptDocument::from_loaded_transcript(sparse_loaded_transcript(
            &records,
            1968..2000,
            Some(store_address),
        ));
        assert!(document.merge_record_window(LoadedRecordWindow {
            start: smelt_store::TranscriptRecordOffset::new(40),
            total_count: records.len(),
            records: records_with_ids(&records[40..48], 40),
            above: None,
        }));

        let _plan = plan_projection_after_loads(
            &mut document,
            &lua,
            80,
            smelt_view::transcript_buf::ScrollTarget::visible_tail(),
            10,
        );

        assert!(document.projection_covers_persisted_tail());
        assert!(document.active_range().unwrap().end.get() == records.len());
        let active_first_lines = document
            .content
            .transcript
            .history
            .window()
            .iter()
            .filter_map(|id| document.content.transcript.history.first_line(*id))
            .collect::<Vec<_>>();
        assert!(active_first_lines.iter().any(|line| line == "block 1990"));
        assert!(!active_first_lines.iter().any(|line| line == "block 40"));
    }
}

mod adapters;
pub(crate) use adapters::{ResumePreviewCache, TranscriptDisplayDocument};

/// The complete output of a transcript block, for reading it in full.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TranscriptOutput {
    pub(crate) title: String,
    pub(crate) text: String,
    pub(crate) format: smelt_transcript::transcript_model::OutputFormat,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TranscriptBlockSnapshot {
    pub(crate) record_index: usize,
    pub(crate) block_id: BlockId,
    pub(crate) role: &'static str,
    pub(crate) first_row: crate::smelt_edit::RowIndex,
    pub(crate) rows: crate::smelt_edit::RowIndex,
    pub(crate) first_line: String,
    /// The block is still receiving streamed text.
    pub(crate) streaming: bool,
}

/// A block of the visible projection and where its rows show on screen.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct VisibleTranscriptBlock {
    pub(crate) block: TranscriptBlockSnapshot,
    /// The block's rows inside the transcript text area, or `None` while
    /// they are scrolled out of view.
    pub(crate) screen: Option<BlockOnScreen>,
}

/// The rows of a block that show on screen.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct BlockOnScreen {
    /// The screen cells of the rows that show.
    pub(crate) rect: crate::smelt_edit::Rect,
    /// The block row at the top of `rect`: nonzero when the view cuts off
    /// the start of the block.
    pub(crate) top: crate::smelt_edit::RowIndex,
}

/// The part of rows `[first_row, first_row + rows)` that `text` shows when
/// its top row is absolute row `scroll_top`.
fn rows_on_screen(
    text: crate::smelt_edit::Rect,
    scroll_top: crate::smelt_edit::RowIndex,
    first_row: crate::smelt_edit::RowIndex,
    rows: crate::smelt_edit::RowIndex,
) -> Option<BlockOnScreen> {
    let bottom = scroll_top.saturating_add(crate::smelt_edit::RowIndex::from(text.height));
    let start = first_row.max(scroll_top);
    let end = first_row.saturating_add(rows).min(bottom);
    (start < end && text.width > 0).then(|| BlockOnScreen {
        rect: crate::smelt_edit::Rect::new(
            text.x,
            text.y + (start - scroll_top) as u16,
            text.width,
            (end - start) as u16,
        ),
        top: start - first_row,
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TranscriptNavigationDirection {
    Previous,
    Next,
}

impl TranscriptNavigationDirection {
    pub(crate) fn from_forward(forward: bool) -> Self {
        if forward {
            Self::Next
        } else {
            Self::Previous
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TranscriptNavigationBlock {
    pub(crate) record_index: usize,
    pub(crate) block_id: BlockId,
    pub(crate) role: &'static str,
    pub(crate) first_line: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TranscriptBlockRevealPosition {
    pub(crate) block_id: BlockId,
    pub(crate) target_row: RowIndex,
    pub(crate) row_anchor: smelt_view::transcript_buf::TranscriptRowAnchor,
}

fn transcript_raw_first_line(history: &BlockHistory, id: BlockId) -> String {
    history.first_line(id).unwrap_or_default()
}

fn transcript_history_role(history: &BlockHistory, id: BlockId) -> &'static str {
    history.block_kind(id).unwrap_or_default()
}

/// A position by content: its node while it was loaded, and its record and
/// the row inside it.
#[derive(Clone, Copy)]
struct ContentPosition {
    /// The record of its block. A block that is never saved has none: the
    /// record whose rows hold it stands in.
    record: usize,
    anchor: Option<NodeRowAnchor>,
    row_in_record: RowIndex,
    byte_col: usize,
    /// The position in the text of its block, taken when the width changed:
    /// rows and byte columns of the old width no longer hold it.
    text_offset: Option<BlockTextOffset>,
}

impl ContentPosition {
    fn record_start(record: usize) -> Self {
        Self {
            record,
            anchor: None,
            row_in_record: 0,
            byte_col: 0,
            text_offset: None,
        }
    }
}

/// A position as the view showed it, and the content there.
#[derive(Clone, Copy)]
pub(super) struct PositionMark {
    shown: crate::smelt_edit::DocPosition,
    at: Option<ContentPosition>,
}

#[derive(Clone)]
pub(super) struct TranscriptSearchRangeAnchor {
    anchor: TranscriptSearchAnchor,
    match_ordinal: usize,
    query: String,
    start_byte_col: usize,
    end_byte_col: usize,
    fallback_range: crate::smelt_edit::DocRange,
}

impl TranscriptSearchRangeAnchor {
    pub(super) fn fallback_range(&self) -> crate::smelt_edit::DocRange {
        self.fallback_range
    }

    pub(super) fn query(&self) -> &str {
        &self.query
    }
}

struct TranscriptViewAnchors {
    following_tail: bool,
    pinned_to_tail: bool,
    scroll_top: Option<PositionMark>,
    cursor_screen_row: Option<crate::smelt_edit::RowIndex>,
    marks: ViewMarks,
    search_current: Option<TranscriptSearchRangeAnchor>,
}

mod app_integration;

impl TuiApp {
    #[cfg(test)]
    pub(crate) fn transcript_total_rows(&mut self) -> crate::smelt_edit::RowIndex {
        self.document_snapshot_for_win(crate::app::TRANSCRIPT_WIN)
            .map(|snapshot| snapshot.total_rows)
            .unwrap_or(0)
    }

    pub(crate) fn transcript_rows_and_breaks_range(
        &mut self,
        start: crate::smelt_edit::RowIndex,
        count: crate::smelt_edit::RowIndex,
    ) -> crate::smelt_edit::DisplayRows {
        let _perf = smelt_perf::perf::begin("transcript:materialize_rows_range");
        self.materialize_document_rows(crate::app::TRANSCRIPT_WIN, start, count)
            .unwrap_or_default()
    }

    pub(crate) fn transcript_visible_rows(
        &mut self,
        start: crate::smelt_edit::RowIndex,
        count: crate::smelt_edit::RowIndex,
    ) -> Vec<String> {
        self.transcript_rows_and_breaks_range(start, count)
            .into_text_rows()
    }

    pub(crate) fn transcript_node_at_row(
        &mut self,
        row: crate::smelt_edit::RowIndex,
    ) -> Option<smelt_view::transcript_buf::TranscriptNodeRow> {
        self.apply_pending_transcript_work();
        self.sync_transcript_renderer_generation();
        let width = self.transcript_width() as u16;
        self.conversation
            .transcript_node_metadata_at_row(&self.lua, width, row)
    }

    /// The complete output of the block at display row `row`, or of the block
    /// under the transcript cursor without a row.
    pub(crate) fn transcript_output_at_row(
        &mut self,
        row: Option<crate::smelt_edit::RowIndex>,
    ) -> Option<TranscriptOutput> {
        let row = row.or_else(|| self.transcript_cursor_row())?;
        let smelt_view::transcript_scene::RenderNodeId::Block(id) =
            self.transcript_node_at_row(row)?.id
        else {
            return None;
        };
        let output = self.conversation.transcript_block_output(id)?;
        Some(TranscriptOutput {
            title: output.title,
            text: output.content.snapshot(),
            format: output.format,
        })
    }

    pub(crate) fn fold_transcript_node_at_row(
        &mut self,
        row: crate::smelt_edit::RowIndex,
        action: smelt_view::transcript_buf::FoldAction,
        activation: smelt_view::transcript_buf::FoldActivation,
    ) -> bool {
        self.apply_pending_transcript_work();
        self.sync_transcript_renderer_generation();
        let width = self.transcript_width() as u16;
        let anchors = self.capture_transcript_view_anchors(width);
        let changed = self
            .conversation
            .fold_transcript_node_at_row(&self.lua, width, row, action, activation);
        if changed {
            self.restore_transcript_view_anchors(width, anchors);
        }
        changed
    }

    pub(crate) fn fold_all_transcript_nodes(
        &mut self,
        action: smelt_view::transcript_buf::FoldAction,
    ) -> bool {
        self.apply_pending_transcript_work();
        self.sync_transcript_renderer_generation();
        let width = self.transcript_width() as u16;
        let anchors = self.capture_transcript_view_anchors(width);
        let changed = self
            .conversation
            .fold_all_transcript_nodes(&self.lua, width, action);
        if changed {
            self.restore_transcript_view_anchors(width, anchors);
        }
        changed
    }

    pub(crate) fn fold_transcript_block_kind(
        &mut self,
        kind: &str,
        action: smelt_view::transcript_buf::FoldAction,
    ) -> bool {
        self.apply_pending_transcript_work();
        self.sync_transcript_renderer_generation();
        let width = self.transcript_width() as u16;
        let anchors = self.capture_transcript_view_anchors(width);
        let changed = self
            .conversation
            .fold_transcript_block_kind(&self.lua, width, kind, action);
        if changed {
            self.restore_transcript_view_anchors(width, anchors);
        }
        changed
    }

    pub(crate) fn snap_cpos_to_selectable(&mut self, rows: &[String], cpos: usize) -> usize {
        let buf_id = self.transcript_win().buf;
        let Some(buf) = self.ui.buf(buf_id) else {
            return cpos;
        };
        let mut acc = 0usize;
        for (r, row) in rows.iter().enumerate() {
            let row_end = acc + row.len();
            if cpos <= row_end {
                let col_byte =
                    smelt_buffer::text::snap_grapheme(row, cpos.saturating_sub(acc).min(row.len()));
                let col = smelt_buffer::text::byte_to_cell(row, col_byte);
                let snapped = smelt_buffer::coords::snap_col_to_selectable(buf, r, col);
                if snapped == col {
                    return acc + col_byte;
                }
                return acc + smelt_buffer::text::cell_to_byte(row, snapped);
            }
            acc = row_end + 1;
        }
        cpos
    }

    /// The blocks of the visible projection with their screen rects. Empty
    /// when no projection has run yet.
    pub(crate) fn visible_transcript_blocks(&self) -> Vec<VisibleTranscriptBlock> {
        let win = self.transcript_win();
        let text = win.text_rect();
        let scroll_top = win.scroll_top();
        self.conversation
            .transcript()
            .visible_block_snapshots()
            .into_iter()
            .map(|block| VisibleTranscriptBlock {
                screen: text
                    .and_then(|text| rows_on_screen(text, scroll_top, block.first_row, block.rows)),
                block,
            })
            .collect()
    }

    pub(crate) fn loaded_transcript_block_snapshots(&mut self) -> Vec<TranscriptBlockSnapshot> {
        self.sync_transcript_renderer_generation();
        let width = self.transcript_width() as u16;
        let anchors = self.capture_transcript_view_anchors(width);
        let snapshots = self
            .conversation
            .materialize_transcript_block_snapshots(&self.lua, width);
        self.restore_transcript_view_anchors(width, anchors);
        snapshots
    }

    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn reveal_transcript_record_block(
        &mut self,
        record_index: usize,
        top_padding: crate::smelt_edit::RowIndex,
        cursor: bool,
    ) -> bool {
        let cursor = cursor.then_some(TranscriptRevealCursor::TextStart);
        self.reveal_transcript_block(record_index, None, top_padding, cursor)
    }

    pub(crate) fn reveal_transcript_target_at_top(
        &mut self,
        record_index: usize,
        block_id: BlockId,
        top_padding: crate::smelt_edit::RowIndex,
        move_cursor: bool,
    ) -> bool {
        if !self
            .conversation
            .transcript()
            .record_matches_block_id(record_index, block_id)
        {
            return false;
        }
        let cursor = move_cursor.then_some(TranscriptRevealCursor::TextStart);
        self.reveal_transcript_block(record_index, Some(block_id), top_padding, cursor)
    }

    pub(crate) fn transcript_top_inset(&self) -> crate::smelt_edit::RowIndex {
        self.lua.transcript_top_inset().max(u64::from(
            self.ui.reserved_top_inset(crate::app::TRANSCRIPT_WIN),
        ))
    }

    /// Jump the transcript cursor `count` blocks of the kind bound to
    /// `motion.kind`, revealing the target block below the transcript's top
    /// inset. Returns false when the jump cannot be revealed, so the motion
    /// resolves through the row document instead.
    pub(crate) fn reveal_transcript_block_jump(
        &mut self,
        motion: crate::smelt_edit::BlockMotion,
        count: usize,
        from: DocPosition,
    ) -> bool {
        let Some(roles) = self.lua.transcript_block_roles(motion.kind) else {
            return false;
        };
        let direction = TranscriptNavigationDirection::from_forward(motion.forward);
        let width = self.transcript_width() as u16;
        // A reveal still waiting on a window load has not moved the row cursor
        // yet; the next motion continues from the block it is moving to.
        let from = match self.conversation.transcript().pending_cursor_block() {
            Some(anchor) => TranscriptNavigationOrigin::BlockText(anchor),
            None => TranscriptNavigationOrigin::Position(from),
        };
        let block = self
            .conversation
            .transcript_block_jump(&self.lua, width, from, &roles, direction, count);
        let Some(block) = block else {
            return false;
        };
        let top_inset = self.transcript_top_inset();
        self.reveal_transcript_block(
            block.record_index,
            Some(block.block_id),
            top_inset,
            Some(TranscriptRevealCursor::TextStart),
        )
    }

    fn reveal_transcript_block(
        &mut self,
        record_index: usize,
        expected_block_id: Option<BlockId>,
        top_padding: crate::smelt_edit::RowIndex,
        cursor: Option<TranscriptRevealCursor>,
    ) -> bool {
        self.sync_transcript_renderer_generation();
        let width = self.transcript_width() as u16;
        let viewport_rows = self
            .transcript_win()
            .viewport
            .map(|viewport| viewport.rect.height)
            .unwrap_or(1)
            .max(1);
        let reveal = self.conversation.transcript_record_block_reveal_position(
            &self.lua,
            width,
            record_index,
            0,
            viewport_rows,
        );
        let block_id = match reveal {
            Some(reveal) => {
                if expected_block_id.is_some_and(|expected| expected != reveal.block_id) {
                    return false;
                }
                reveal.block_id
            }
            None => {
                // The window around the record is loading; the reveal lands
                // with it.
                if !self.conversation.transcript_window_load_is_pending() {
                    return false;
                }
                let Some(block_id) = expected_block_id.or_else(|| {
                    self.conversation
                        .transcript()
                        .block_id_at_record(record_index)
                }) else {
                    return false;
                };
                block_id
            }
        };
        let window_scroll_before = self.transcript_scroll_top();
        let intent = TranscriptScrollIntent::RevealBlock {
            record_index,
            block_id,
            screen_padding_top: top_padding,
            cursor,
        };
        if cursor.is_none() {
            let cursor_document_position = self.transcript_win().document_view_state().cursor;
            self.record_transcript_scroll_intent_from_document_command(
                "reveal_block",
                intent,
                window_scroll_before,
                TranscriptProjectionRestore {
                    cursor_document_position: Some(cursor_document_position),
                    ..TranscriptProjectionRestore::default()
                },
                None,
            );
        } else {
            self.record_transcript_scroll_intent("reveal_block", intent, window_scroll_before);
        }
        true
    }

    pub(crate) fn finish_transcript_turn(&mut self) {
        let _perf = smelt_perf::perf::begin("render:finish_turn");
        self.conversation.finalize_tools();
    }

    pub(crate) fn set_agent_blocked_paused(&mut self, paused: bool) {
        let now = self.core.clock.instant_now();
        self.working.set_paused(paused);
        self.conversation.set_active_tools_paused(paused, now);
    }

    pub(crate) fn apply_pending_history_appends_for_request(&mut self) {
        if self.block_read_only_mutation("update read-only session history") {
            return;
        }
        for append in protocol::in_arrival_runs(self.conversation.runtime.pending.take(), |a| {
            a.item.as_note()
        }) {
            self.apply_history_note(&append);
        }
    }

    pub(super) fn apply_history_note(&mut self, append: &protocol::HistoryAppend) {
        let result = self.apply_history_append_to_history(append);
        self.render_history_note(append, result);
    }

    fn render_history_note(
        &mut self,
        append: &protocol::HistoryAppend,
        result: protocol::HistoryAppendResult,
    ) {
        if let Some(block) = append
            .item
            .as_note()
            .and_then(|note| super::history::history_note_to_block(&self.lua, note))
        {
            self.commit_history_append_block(block, append.coalescing_note_kind(), result);
        }
    }

    pub(crate) fn commit_pending_history_append(&mut self, item: &protocol::HistoryItem) {
        let Some(append) = self.conversation.runtime.pending.acknowledge(item) else {
            return;
        };
        if append.coalescing_note_kind() == Some(protocol::HistoryNoteKind::ModeChange) {
            if let Some(mode) = append.mode().and_then(protocol::AgentMode::parse) {
                self.conversation.set_applied_mode(mode);
            }
        }
        let result = if append.coalescing_note_kind().is_some() {
            protocol::HistoryAppendResult::ReplacedLast
        } else {
            protocol::HistoryAppendResult::Pushed
        };
        self.render_history_note(&append, result);
    }

    pub(crate) fn commit_history_append_block(
        &mut self,
        block: Block,
        coalescing_note_kind: Option<protocol::HistoryNoteKind>,
        result: protocol::HistoryAppendResult,
    ) {
        match result {
            protocol::HistoryAppendResult::Unchanged => {}
            protocol::HistoryAppendResult::RemovedLast => {
                self.remove_last_mode_block();
            }
            protocol::HistoryAppendResult::ReplacedLast => {
                if self.rewrite_last_mode_block(block.clone(), coalescing_note_kind) {
                    return;
                }
                self.push_block(block);
            }
            protocol::HistoryAppendResult::Pushed => self.push_block(block),
        }
    }

    fn rewrite_last_mode_block(
        &mut self,
        block: Block,
        coalescing_note_kind: Option<protocol::HistoryNoteKind>,
    ) -> bool {
        if coalescing_note_kind != Some(protocol::HistoryNoteKind::ModeChange) {
            return false;
        }
        let history = self.conversation.transcript().history();
        let Some(id) = history.last_transcript_block_id() else {
            return false;
        };
        if !matches!(history.block(id), Some(Block::Mode { .. })) {
            return false;
        }
        self.conversation.rewrite_block(id, block)
    }

    fn remove_last_mode_block(&mut self) {
        let history = self.conversation.transcript().history();
        let Some(id) = history.last_transcript_block_id() else {
            return;
        };
        if matches!(history.block(id), Some(Block::Mode { .. })) {
            self.conversation.remove_transcript_block(id);
        }
    }

    pub(crate) fn drain_finished_blocks(&mut self) -> Vec<BlockId> {
        self.conversation.drain_finished_transcript_blocks()
    }

    pub(crate) fn invalidate_for_theme(&mut self) {
        self.conversation.invalidate_transcript_theme();
    }

    pub(crate) fn inline_options(&self) -> InlineOptions {
        InlineOptions {
            file_icons: FileIconOptions::new(
                self.core.config.settings.file_icons,
                self.core.config.settings.file_icon_colors,
                self.ui.theme().is_light(),
                Some(self.workspace.cwd_path().to_owned()),
            ),
            math_graphics: self.core.config.settings.math_rendering == "graphics",
        }
    }

    pub(crate) fn sync_inline_options(&mut self) {
        let options = self.inline_options();
        self.conversation.set_transcript_inline_options(options);
    }

    pub(crate) fn sync_transcript_renderer_generation(&mut self) {
        let generation = self.lua.transcript_renderer_generation();
        let inline_options = self.inline_options();
        let render_env_key =
            smelt_view::display_layout::transcript_render_env_key(&self.lua, &inline_options);
        self.conversation
            .invalidate_transcript_renderer(generation, render_env_key);
    }

    /// Install the theme the Lua generation declared, under the session's
    /// appearance picks.
    pub(crate) fn set_generation_theme(&mut self, theme: Theme) {
        self.appearance.set_generation(theme);
        self.refresh_theme();
    }

    /// Replace the session's appearance picks.
    pub(crate) fn set_session_appearance(
        &mut self,
        session: crate::app::appearance::SessionAppearance,
    ) {
        self.appearance.set_session(session);
        self.refresh_theme();
    }

    /// Show the theme composed from the appearance layers to the Lua
    /// generation it belongs to. A loading candidate's shows in its forked
    /// UI, and themed rendering follows once the candidate commits.
    pub(crate) fn refresh_theme(&mut self) {
        self.ui.set_theme(self.appearance.compose());
        self.lua_owner().set_theme_metadata(self.ui.theme());
        if !self.lua_candidate_loading() {
            self.apply_theme_change();
        }
    }

    /// Invalidate rendering themed by the previous theme.
    pub(crate) fn apply_theme_change(&mut self) {
        self.sync_inline_options();
        self.sync_transcript_renderer_generation();
        self.lua.shared().invalidate_win_renderers();
        self.invalidate_for_theme();
    }

    pub(crate) fn clear_transcript(&mut self) {
        self.discard_pending_transcript_work();
        self.conversation.clear_transcript();
        if let Some(win) = self.ui.win_mut(crate::app::TRANSCRIPT_WIN) {
            win.clear_materialized_rows();
            win.resolve_tail_scroll(0);
            win.viewport = None;
        }
    }

    /// Removes the transcript records from `len` on.
    pub(crate) fn truncate_transcript_records(&mut self, len: usize) {
        self.conversation.truncate_transcript_records(len);
        self.conversation.clear_stream_tools();
    }

    /// Per-line selection ranges (line, col_start, col_end) in display-cell units.
    /// No-op when no vim visual or selection anchor is active.
    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn transcript_selection_highlights(
        &mut self,
        scroll_top: crate::smelt_edit::RowIndex,
        row_base: crate::smelt_edit::RowIndex,
        viewport_rows: u16,
    ) -> Vec<(usize, u16, u16)> {
        let win = self.transcript_win();
        if win.has_materialized_rows() {
            let buf_id = win.buf;
            let buf = match self.ui.buf(buf_id) {
                Some(b) => b,
                None => return Vec::new(),
            };
            let now = self.core.clock.instant_now();
            return win
                .row_selection_ranges(buf, viewport_rows, now)
                .into_iter()
                .map(|r| (r.line, r.col_start, r.col_end))
                .collect();
        }
        let vim_visual = win.vim_enabled()
            && matches!(
                win.vim_mode(),
                crate::smelt_edit::VimMode::Visual | crate::smelt_edit::VimMode::VisualLine
            );
        let anchor_set = win.selection_anchor().is_some();
        if !vim_visual && !anchor_set {
            return Vec::new();
        }

        let buf_id = self.transcript_win().buf;
        let buf = match self.ui.buf(buf_id) {
            Some(b) => b,
            None => return Vec::new(),
        };
        let rows = buf.lines();
        if rows.is_empty() {
            return Vec::new();
        }
        let text = buf.text();
        let win = self.transcript_win();
        let endpoint = win.effective_endpoint();
        let active_selection = if win.vim_enabled() {
            match win.vim_mode() {
                crate::smelt_edit::VimMode::Visual | crate::smelt_edit::VimMode::VisualLine => {
                    crate::smelt_edit::vim::visual_range(
                        win.vim_state(),
                        &text,
                        endpoint,
                        win.vim_mode(),
                    )
                }
                _ => win.selection_range_at(endpoint, &text),
            }
        } else {
            win.selection_range_at(endpoint, &text)
        };
        let (s, e) = match active_selection {
            Some(range) => range,
            None => return Vec::new(),
        };
        if s >= e {
            return Vec::new();
        }
        // Route through the shared coord helper so the prompt's per-row
        // selection painting and the transcript's stay one implementation -
        // including the "1-cell fallback span on empty middle rows" rule.
        let first = scroll_top
            .saturating_sub(row_base)
            .min(usize::MAX as crate::smelt_edit::RowIndex) as usize;
        let last = first + viewport_rows as usize;
        smelt_buffer::coords::byte_range_to_row_ranges(buf, s, e)
            .into_iter()
            .filter(|r| r.line >= first && r.line < last)
            .map(|r| (r.line, r.col_start, r.col_end))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{seed_test_transcript_rows, TEST_SESSION_ID};
    use crate::app::search::SearchDirection;
    use crate::app::test_harness::TestApp;
    use crate::smelt_edit::{DocPosition, TextRange};
    use smelt_view::transcript_buf::{FoldAction, FoldActivation};

    #[test]
    fn selection_highlights_subtract_materialized_row_base() {
        let mut harness = TestApp::builder().build();
        let buf_id = harness.tui.transcript_win().buf;
        {
            let buf = harness.tui.ui.buf_mut(buf_id).expect("transcript buffer");
            buf.set_all_lines((30..40).map(|i| format!("line {i}")).collect());
        }

        let (line_idx, start, end, line_count) = {
            let buf = harness.tui.ui.buf(buf_id).expect("transcript buffer");
            let line_idx = buf
                .lines()
                .iter()
                .position(|line| line == "line 39")
                .expect("tail line is materialized");
            let offsets = smelt_buffer::text::line_start_offsets(buf.lines());
            let start = offsets[line_idx];
            (line_idx, start, start + "line 39".len(), buf.lines().len())
        };
        {
            let win = harness.tui.transcript_win_mut();
            win.set_selection_anchor(Some(start));
            win.set_cpos(end);
        }

        let ranges = harness.transcript_selection_highlights(39, 30, 5);
        assert!(
            ranges.iter().any(|(line, _, _)| *line == line_idx),
            "selection range should be expressed in materialized buffer rows"
        );
        assert!(ranges.iter().all(|(line, _, _)| *line < line_count));
    }

    #[test]
    fn grouped_content_anchor_keeps_projection_and_block_offsets_separate() {
        let lua = smelt_core::lua::runtime::LuaRuntime::new();
        let mut transcript = smelt_transcript::content::transcript::Transcript::new();
        for index in 0..2 {
            transcript.push(smelt_core::Block::ToolCall {
                call_id: format!("read-{index}"),
                name: "read_file".into(),
                summary: protocol::StyledLines::from_plain(format!("read_file src/{index}.rs")),
                args: std::collections::HashMap::from([(
                    "file_path".to_string(),
                    serde_json::json!(format!("src/{index}.rs")),
                )])
                .into(),
            });
        }
        let mut document = super::TranscriptDocument::from_transcript(transcript);
        document.prepare_layout(&lua, 80);
        let group = document
            .node_metadata_at_row(&lua, 80, 0)
            .expect("grouped transcript node");
        assert!(matches!(
            group.id,
            smelt_view::transcript_scene::RenderNodeId::Group(_)
        ));
        let row = group.first_row + group.rows - 1;
        let row_anchor = document
            .row_anchor_at_row(&lua, 80, row)
            .expect("group row anchor");
        let content_anchor = document
            .content_anchor_for_row_anchor(row_anchor, row, super::TranscriptAnchorBias::Top)
            .expect("persisted group content anchor");

        assert!(content_anchor.row_anchor.row_offset > 0);
        assert_eq!(content_anchor.block_row_offset, 0);
    }

    #[test]
    fn a_leading_gap_row_anchors_to_its_block() {
        let lua = smelt_core::lua::runtime::LuaRuntime::new();
        let mut transcript = smelt_transcript::content::transcript::Transcript::new();
        transcript.push(smelt_core::Block::Text {
            content: "first".into(),
        });
        transcript.push(smelt_core::Block::Text {
            content: "second".into(),
        });
        let mut document = super::TranscriptDocument::from_transcript(transcript);
        document.prepare_layout(&lua, 80);
        let second = (0..document.total_rows(&lua, 80))
            .filter_map(|row| document.node_metadata_at_row(&lua, 80, row))
            .find(|node| node.first_row > 0)
            .expect("second block node");
        let gap_row = second.first_row;
        let row_anchor = document
            .row_anchor_at_row(&lua, 80, gap_row)
            .expect("gap row anchor");
        let content_anchor = document
            .content_anchor_for_row_anchor(row_anchor, gap_row, super::TranscriptAnchorBias::Top)
            .expect("a gap row has a content anchor");

        assert!(content_anchor.rows_above_text > 0);
        assert_eq!(
            document.row_for_content_anchor_with_offset(&lua, 80, content_anchor, 0),
            Some(gap_row)
        );
    }

    #[test]
    fn marks_stay_on_their_content_when_rows_above_move() {
        use smelt_view::transcript_buf::{FoldAction, FoldActivation};

        let lua = smelt_core::lua::runtime::LuaRuntime::new();
        let width = 80;
        let mut transcript = smelt_transcript::content::transcript::Transcript::new();
        transcript.push(smelt_core::Block::Thinking {
            title: None,
            summary_titles: Vec::new(),
            kind: protocol::ReasoningKind::Raw,
            content: (0..20)
                .map(|i| format!("folded prefix {i}"))
                .collect::<Vec<_>>()
                .join("\n")
                .into(),
        });
        transcript.push(smelt_core::Block::Text {
            content: "selection start\ndrag end".into(),
        });
        let mut document = super::TranscriptDocument::from_transcript(transcript);
        let target_row = |document: &mut super::TranscriptDocument| {
            document
                .materialize_block_snapshots(&lua, width)
                .into_iter()
                .find(|snap| snap.first_line == "selection start")
                .map(|snap| snap.first_row)
                .expect("target block")
        };
        assert!(document.fold_node_at_row(
            &lua,
            width,
            0,
            FoldAction::Open,
            FoldActivation::AnyNodeRow
        ));
        let before = target_row(&mut document);
        let shown = crate::smelt_edit::DocMarks {
            cursor: DocPosition {
                row: before + 1,
                byte_col: "drag".len(),
            },
            selection_anchor: Some(DocPosition {
                row: before,
                byte_col: 0,
            }),
            press: Some(DocPosition {
                row: before,
                byte_col: "sel".len(),
            }),
            unit_range: Some(crate::smelt_edit::DocRange {
                start: DocPosition {
                    row: before,
                    byte_col: 0,
                },
                end: DocPosition {
                    row: before,
                    byte_col: "selection".len(),
                },
            }),
        };
        assert_eq!(document.keep_marks(&lua, width, shown), shown);

        assert!(document.fold_node_at_row(
            &lua,
            width,
            0,
            FoldAction::Close,
            FoldActivation::AnyNodeRow
        ));
        let after = target_row(&mut document);
        assert!(
            after < before,
            "folding the block above moves the target up"
        );

        assert_eq!(
            document.keep_marks(&lua, width, shown),
            crate::smelt_edit::DocMarks {
                cursor: DocPosition {
                    row: after + 1,
                    byte_col: "drag".len(),
                },
                selection_anchor: Some(DocPosition {
                    row: after,
                    byte_col: 0,
                }),
                press: Some(DocPosition {
                    row: after,
                    byte_col: "sel".len(),
                }),
                unit_range: Some(crate::smelt_edit::DocRange {
                    start: DocPosition {
                        row: after,
                        byte_col: 0,
                    },
                    end: DocPosition {
                        row: after,
                        byte_col: "selection".len(),
                    },
                }),
            }
        );
    }

    #[test]
    fn fold_preserves_transcript_document_anchors() {
        let mut app = TestApp::builder().build().tui;
        app.push_block(smelt_core::Block::Thinking {
            title: None,
            summary_titles: Vec::new(),
            kind: protocol::ReasoningKind::Raw,
            content: (0..20)
                .map(|i| format!("folded prefix {i}"))
                .collect::<Vec<_>>()
                .join("\n")
                .into(),
        });
        app.push_block(smelt_core::Block::Text {
            content: "anchor target\nanchor cursor".into(),
        });
        app.push_block(smelt_core::Block::Text {
            content: "after".into(),
        });
        assert!(app.fold_transcript_node_at_row(0, FoldAction::Open, FoldActivation::AnyNodeRow));
        app.render_normal_to(&mut std::io::sink());
        let before = app.loaded_transcript_block_snapshots();
        let target_start = before
            .iter()
            .find(|snap| snap.first_line == "anchor target")
            .map(|snap| snap.first_row)
            .expect("target block before fold");
        app.submit_search(
            app.well_known.transcript,
            SearchDirection::Forward,
            "anchor cursor".into(),
        );
        let before_match = app
            .overlays
            .search_session()
            .and_then(|session| session.current_range())
            .expect("current search match before fold");
        assert!(matches!(
            before_match,
            TextRange::Rows(range) if range.start.row == target_start.saturating_add(1)
        ));
        {
            let win = app.transcript_win_mut();
            win.pin_scroll(target_start);
            let mut state = win.document_view_state();
            state.cursor = DocPosition {
                row: target_start.saturating_add(1),
                byte_col: "anchor ".len(),
            };
            state.selection_anchor = Some(DocPosition {
                row: target_start,
                byte_col: "anchor ".len(),
            });
            win.set_document_view_state(state);
        }

        assert!(app.fold_transcript_node_at_row(0, FoldAction::Close, FoldActivation::AnyNodeRow));
        let after = app.loaded_transcript_block_snapshots();
        let new_target_start = after
            .iter()
            .find(|snap| snap.first_line == "anchor target")
            .map(|snap| snap.first_row)
            .expect("target block after fold");
        let win = app.transcript_win();
        let state = win.document_view_state();

        assert!(new_target_start < target_start);
        assert_eq!(
            state.cursor,
            DocPosition {
                row: new_target_start.saturating_add(1),
                byte_col: "anchor ".len(),
            }
        );
        assert_eq!(
            state.selection_anchor,
            Some(DocPosition {
                row: new_target_start,
                byte_col: "anchor ".len(),
            })
        );
        let after_match = app
            .overlays
            .search_session()
            .and_then(|session| session.current_range())
            .expect("current search match after fold");
        assert!(matches!(after_match, TextRange::Rows(_)));
    }

    #[test]
    fn fold_preserves_transcript_tail_follow() {
        let mut app = TestApp::builder().build().tui;
        for i in 0..40 {
            app.push_block(smelt_core::Block::Text {
                content: format!("tail line {i}").into(),
            });
        }
        app.transcript_win_mut().follow_tail();
        app.render_normal_to(&mut std::io::sink());
        assert!(app.transcript_win().is_following_tail());

        assert!(app.fold_all_transcript_nodes(FoldAction::Close));

        assert!(app.transcript_win().is_following_tail());
    }

    fn test_record_record(idx: u64) -> smelt_store::StoredTranscriptBlock {
        let block = smelt_core::Block::Text {
            content: format!("block {idx}").into(),
        };
        let record = smelt_core::TranscriptBlockRecord {
            content_hash: block.content_hash(),
            block,
            origin: Some(smelt_core::BlockOrigin::History(idx as usize)),
            tool_state: None,
            tool_render_revision: 0,
        };
        smelt_transcript::transcript_model::transcript_block_row_with_block_idx(
            idx as usize,
            idx,
            &record,
        )
        .unwrap()
    }

    #[test]
    fn transcript_document_loads_record_window_from_store() {
        let dir = tempfile::tempdir().unwrap();
        let records = (0..4).map(test_record_record).collect::<Vec<_>>();
        let store_address = seed_test_transcript_rows(dir.path(), records);
        let reader = smelt_store::Store::new(dir.path())
            .reader(TEST_SESSION_ID)
            .unwrap();
        let tail = reader
            .transcript_record_slice_with_total((3..4).into(), 4)
            .unwrap();

        let loaded =
            super::LoadedTranscript::from_record_slice(tail, store_address).expect("loaded tail");
        let mut document = super::TranscriptDocument::from_loaded_transcript(loaded);

        let window = document
            .load_record_window((1..3).into())
            .expect("loaded middle window");
        assert_eq!(window.start.get(), 1);
        assert_eq!(window.end().get(), 3);
        assert_eq!(window.total_count, 4);
        assert_eq!(window.records.len(), 2);
    }

    #[test]
    fn installing_a_record_window_replaces_the_window() {
        let dir = tempfile::tempdir().unwrap();
        let records = (0..6).map(test_record_record).collect::<Vec<_>>();
        let store_address = seed_test_transcript_rows(dir.path(), records);
        let reader = smelt_store::Store::new(dir.path())
            .reader(TEST_SESSION_ID)
            .unwrap();
        let tail = reader
            .transcript_record_slice_with_total((4..6).into(), 6)
            .unwrap();

        let loaded =
            super::LoadedTranscript::from_record_slice(tail, store_address).expect("loaded tail");
        let mut document = super::TranscriptDocument::from_loaded_transcript(loaded);
        assert_eq!(document.record_total_count(), Some(6));
        assert_eq!(document.active_record_range_key(), Some((4, 6)));

        let middle = document
            .load_record_window((1..3).into())
            .expect("loaded middle window");
        assert!(document.merge_record_window(middle));

        assert_eq!(document.record_total_count(), Some(6));
        assert_eq!(document.active_record_range_key(), Some((1, 3)));
        assert_eq!(
            document.history().window(),
            vec![
                smelt_transcript::transcript_model::BlockId::new(1),
                smelt_transcript::transcript_model::BlockId::new(2),
            ]
        );
        let origins = document
            .history()
            .window()
            .iter()
            .map(|id| document.history().block_origin(*id))
            .collect::<Vec<_>>();
        assert_eq!(
            origins,
            vec![
                Some(smelt_core::BlockOrigin::History(1)),
                Some(smelt_core::BlockOrigin::History(2)),
            ]
        );
    }

    #[test]
    fn transcript_truncation_updates_sparse_record_extent_immediately() {
        let slice = smelt_store::TranscriptRecordSlice::new(
            smelt_store::TranscriptRecordOffset::new(34),
            100,
            (34..37).map(test_record_record).collect(),
        );
        let dir = tempfile::tempdir().unwrap();
        let loaded = super::LoadedTranscript::from_record_slice(
            slice,
            super::TranscriptStoreAddress::new(
                smelt_store::Store::new(dir.path()),
                TEST_SESSION_ID.into(),
            ),
        )
        .expect("loaded sparse window");
        let mut document = super::TranscriptDocument::from_loaded_transcript(loaded);

        document.truncate_records(100);
        assert_eq!(document.record_total_count(), Some(100));

        document.truncate_records(35);
        assert_eq!(document.record_total_count(), Some(35));
        assert_eq!(document.active_record_range_key(), Some((34, 35)));
    }

    #[test]
    fn truncating_the_whole_window_truncates_the_stored_records_at_its_start() {
        let slice = smelt_store::TranscriptRecordSlice::new(
            smelt_store::TranscriptRecordOffset::new(34),
            100,
            (34..37).map(test_record_record).collect(),
        );
        let dir = tempfile::tempdir().unwrap();
        let loaded = super::LoadedTranscript::from_record_slice(
            slice,
            super::TranscriptStoreAddress::new(
                smelt_store::Store::new(dir.path()),
                TEST_SESSION_ID.into(),
            ),
        )
        .expect("loaded sparse window");
        let mut document = super::TranscriptDocument::from_loaded_transcript(loaded);

        document.truncate_records(34);

        assert_eq!(document.record_total_count(), Some(34));
        assert!(document.history().window().is_empty());
        let changes = document.history_mut().capture_records(None);
        assert_eq!(
            changes.shifts,
            vec![smelt_transcript::transcript_model::RecordShift::Truncate { len: 34 }]
        );
        assert!(changes.puts.is_empty());
    }

    #[test]
    fn blocks_appended_past_a_middle_window_are_the_transcript_end() {
        let slice = smelt_store::TranscriptRecordSlice::new(
            smelt_store::TranscriptRecordOffset::new(34),
            100,
            (34..37).map(test_record_record).collect(),
        );
        let dir = tempfile::tempdir().unwrap();
        let loaded = super::LoadedTranscript::from_record_slice(
            slice,
            super::TranscriptStoreAddress::new(
                smelt_store::Store::new(dir.path()),
                TEST_SESSION_ID.into(),
            ),
        )
        .expect("loaded sparse window");
        let mut document = super::TranscriptDocument::from_loaded_transcript(loaded);
        let window = document.history().window().to_vec();

        let first = document
            .push(smelt_core::Block::Text {
                content: "first appended".into(),
            })
            .expect("appended block");
        let second = document
            .push(smelt_core::Block::Text {
                content: "second appended".into(),
            })
            .expect("appended block");

        let history = document.history();
        assert_eq!(history.window(), window.as_slice());
        assert_eq!(history.last_transcript_block_id(), Some(second));
        assert_eq!(history.record_index(first), Some(100));
        assert_eq!(history.block_after(first), Some(second));
        assert!(history.is_before(*window.last().unwrap(), first));

        document.truncate_records(101);

        let history = document.history();
        assert_eq!(document.record_total_count(), Some(101));
        assert_eq!(history.last_transcript_block_id(), Some(first));
        assert!(!history.contains(second));
        assert_eq!(history.window(), window.as_slice());
    }

    #[test]
    fn truncating_an_unsaved_tail_writes_only_the_kept_blocks() {
        let slice = smelt_store::TranscriptRecordSlice::new(
            smelt_store::TranscriptRecordOffset::new(98),
            100,
            (98..100).map(test_record_record).collect(),
        );
        let dir = tempfile::tempdir().unwrap();
        let loaded = super::LoadedTranscript::from_record_slice(
            slice,
            super::TranscriptStoreAddress::new(
                smelt_store::Store::new(dir.path()),
                TEST_SESSION_ID.into(),
            ),
        )
        .expect("loaded sparse tail");
        let mut document = super::TranscriptDocument::from_loaded_transcript(loaded);
        document.push(smelt_core::Block::Text {
            content: "retained dirty tail".into(),
        });
        document.push(smelt_core::Block::Text {
            content: "truncated dirty tail".into(),
        });

        document.truncate_records(101);

        assert_eq!(document.record_total_count(), Some(101));
        assert_eq!(document.active_record_range_key(), Some((98, 101)));
        let changes = document.history_mut().capture_records(None);
        assert!(changes.shifts.is_empty());
        assert_eq!(
            changes.puts.iter().map(|(idx, _)| *idx).collect::<Vec<_>>(),
            [100]
        );
    }

    #[test]
    fn approximate_row_seek_uses_sparse_extent_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let mut records = (0..300).map(test_record_record).collect::<Vec<_>>();
        records[0].estimated_text_bytes = 1_000;
        let store_address = seed_test_transcript_rows(dir.path(), records);
        let reader = smelt_store::Store::new(dir.path())
            .reader(TEST_SESSION_ID)
            .unwrap();
        let tail = reader
            .transcript_record_slice_with_total((298..300).into(), 300)
            .unwrap();

        let loaded =
            super::LoadedTranscript::from_record_slice(tail, store_address).expect("loaded tail");
        let mut document = super::TranscriptDocument::from_loaded_transcript(loaded);

        let record = document
            .record_at_approximate_row(20, 60)
            .expect("an estimated record");
        let range = document
            .record_window_for(20, 10, super::WindowTarget::Holding(record))
            .expect("record range");

        // Record 0 estimates 52 rows at width 20 and every later record 2, so
        // row 60 falls in record 5.
        assert!(
            range.start.get() <= 5 && 5 < range.end.get(),
            "seek should center near the record whose cumulative estimate contains the row: {range:?}"
        );
        assert_eq!(
            document.record_at_row(20, 60).map(|(record, _)| record),
            Some(5),
            "seek must not use loaded tail average rows per record"
        );
    }

    #[test]
    fn observed_loaded_rows_do_not_change_the_scrollbar_total() {
        let dir = tempfile::tempdir().unwrap();
        let records = (0..16).map(test_record_record).collect::<Vec<_>>();
        let store_address = seed_test_transcript_rows(dir.path(), records);
        let reader = smelt_store::Store::new(dir.path())
            .reader(TEST_SESSION_ID)
            .unwrap();
        let tail = reader
            .transcript_record_slice_with_total((12..16).into(), 16)
            .unwrap();

        let loaded =
            super::LoadedTranscript::from_record_slice(tail, store_address).expect("loaded tail");
        let mut document = super::TranscriptDocument::from_loaded_transcript(loaded);
        let before = document.scrollbar_total_rows(10, 1_000);

        let active_start = document.active_range().unwrap().start.get();
        document.observe_record_rows(10, active_start, 1_000);
        let after = document.scrollbar_total_rows(10, 1_000);

        assert_eq!(before, after);
    }
}
