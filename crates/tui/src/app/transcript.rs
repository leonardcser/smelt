//! Transcript block history, streaming state, projection, and cursor glyph cache.

use crate::app::transcript_scroll::{
    signed_row_delta, TranscriptRevealCursor, TranscriptScrollIntent, TranscriptViewportAnchor,
};
use crate::app::transcript_seek::{Goal, Side, TranscriptSeek};
use crate::app::TuiApp;
use smelt_edit::{
    add_signed_row, Buffer, DisplayDocument, DisplayRows, DisplaySnapshot, DocPosition, DocRange,
    DocumentCommand, JumpPosition, MaterializedRows, RowIndex, Theme, VerticalScroll, Window,
};
use smelt_transcript::content::file_icons::FileIconOptions;
use smelt_transcript::content::highlight::InlineOptions;
use smelt_view::transcript_buf::{BlockTextOffset, ScrollTarget, TranscriptRowAnchor};

use smelt_core::lua::runtime::LuaRuntime;
use smelt_transcript::transcript_model::{
    search_text_may_show, transcript_search_text, BlockHistory, BlockId, Status,
};
use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::sync::Arc;

mod document;
#[cfg(any(test, feature = "harness"))]
pub(crate) mod scroll_trace;
mod viewport;
use document::ViewMarks;
pub(crate) use document::{PositionMark, TranscriptDocument};
use viewport::{TranscriptResolvedViewportAnchor, TranscriptScrollAnchor, ViewportState};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TranscriptContentAnchor {
    block_id: BlockId,
    /// Durable offset within `block_id`; grouped rows use the representative block's start.
    block_row_offset: RowIndex,
    /// Rows above the text of `block_id`, in its leading gap; 0 in the text.
    rows_above_text: RowIndex,
    /// Text position of `block_row_offset`, taken at the first reflow so later
    /// reflows place the same text instead of the same row index.
    text_position: Option<smelt_view::transcript_buf::BlockRowPosition>,
    /// Exact projected position while its render node remains present.
    row_anchor: TranscriptRowAnchor,
    fallback_row: RowIndex,
}

/// A row of a projected node and the block that represents the node, which
/// find the row again while the node stays projected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NodeRowAnchor {
    block_id: BlockId,
    node_index: usize,
    row_anchor: TranscriptRowAnchor,
}

impl NodeRowAnchor {
    pub(crate) fn block_id(&self) -> BlockId {
        self.block_id
    }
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
    pub(crate) block_id: BlockId,
    pub(crate) row_offset: RowIndex,
}

impl From<TranscriptContentAnchor> for TranscriptSemanticAnchor {
    fn from(anchor: TranscriptContentAnchor) -> Self {
        Self {
            block_id: anchor.block_id,
            row_offset: anchor.block_row_offset,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TranscriptLocalScroll {
    pub(crate) base_scroll: RowIndex,
    pub(crate) next_scroll: RowIndex,
    pub(crate) rows: isize,
    pub(crate) cursor_row: RowIndex,
    pub(crate) cursor_screen_row: u16,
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
pub(crate) struct TranscriptSearchMatch {
    pub(crate) range: DocRange,
    pub(crate) anchor: NodeRowAnchor,
    /// Which match in its node this is, which a reflow keeps.
    ordinal: usize,
}

/// A position in the transcript by the content there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TranscriptPosition {
    pub(crate) at: NodeRowAnchor,
    pub(crate) byte_col: usize,
}

impl JumpPosition for TranscriptPosition {
    fn shares_row(&self, other: &Self) -> bool {
        self.at.row_anchor == other.at.row_anchor
    }
}

/// Where a search in the transcript goes on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TranscriptSearchStart {
    /// From a position on, or before it when it goes backward.
    Position(TranscriptPosition),
    /// With all of a block.
    Block(BlockId),
}

impl TranscriptSearchStart {
    pub(crate) fn block_id(&self) -> BlockId {
        match self {
            Self::Position(position) => position.at.block_id,
            Self::Block(block_id) => *block_id,
        }
    }
}

/// What a search came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TranscriptSearchStep {
    Found(TranscriptSearchMatch),
    /// The entries on a side of the known ones come next.
    Unknown {
        side: Side,
        /// Where the search goes on once they are known.
        start: TranscriptPosition,
        /// The block that it ends with.
        until: BlockId,
    },
    Missing,
}

/// The text of the blocks that a search went through, so that the next one
/// lays out only blocks that may hold what it looks for.
#[derive(Debug, Default)]
pub(crate) struct TranscriptSearchTexts {
    generation: u64,
    /// `None` for a block that only rendering tells the text of.
    blocks: HashMap<BlockId, Option<Box<str>>>,
}

impl TranscriptSearchTexts {
    fn may_hold(&mut self, history: &BlockHistory, id: BlockId, needle: &str) -> bool {
        if self.generation != history.generation() {
            self.blocks.clear();
            self.generation = history.generation();
        }
        let Some(block) = history.block(id) else {
            return false;
        };
        let text = self.blocks.entry(id).or_insert_with(|| {
            transcript_search_text(block, history.tool_state(id)).map(String::into_boxed_str)
        });
        text.as_ref()
            .is_none_or(|text| search_text_may_show(text, needle))
    }
}

#[cfg(test)]
mod document_tests;

mod adapters;
pub(crate) use adapters::TranscriptDisplayDocument;

/// An image that the transcript shows.
pub(crate) enum TranscriptImage {
    /// The transcript holds its contents.
    Shown(smelt_view::picture::Image),
    /// Image `image` of the message at `history_index`. Only the history of the
    /// session has its contents, which another process may run.
    Sent {
        label: String,
        history_index: usize,
        image: usize,
    },
}

/// The complete output of a transcript block, for reading it in full.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TranscriptOutput {
    pub(crate) title: String,
    pub(crate) text: String,
    pub(crate) format: smelt_transcript::transcript_model::OutputFormat,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TranscriptBlockSnapshot {
    pub(crate) block_id: BlockId,
    pub(crate) role: &'static str,
    pub(crate) first_row: smelt_edit::RowIndex,
    pub(crate) rows: smelt_edit::RowIndex,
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
    pub(crate) rect: smelt_edit::Rect,
    /// The block row at the top of `rect`: nonzero when the view cuts off
    /// the start of the block.
    pub(crate) top: smelt_edit::RowIndex,
}

/// The part of rows `[first_row, first_row + rows)` that `text` shows when
/// its top row is absolute row `scroll_top`.
fn rows_on_screen(
    text: smelt_edit::Rect,
    scroll_top: smelt_edit::RowIndex,
    first_row: smelt_edit::RowIndex,
    rows: smelt_edit::RowIndex,
) -> Option<BlockOnScreen> {
    let bottom = scroll_top.saturating_add(smelt_edit::RowIndex::from(text.height));
    let start = first_row.max(scroll_top);
    let end = first_row.saturating_add(rows).min(bottom);
    (start < end && text.width > 0).then(|| BlockOnScreen {
        rect: smelt_edit::Rect::new(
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
    pub(crate) block_id: BlockId,
    pub(crate) role: &'static str,
    pub(crate) first_line: String,
}

/// The match that a search is at.
#[derive(Clone)]
pub(crate) struct TranscriptSearchCurrent {
    pub(crate) matched: TranscriptSearchMatch,
    pub(crate) query: String,
}

/// What stays where it is on screen when transcript rows change.
#[derive(Clone, Copy)]
enum TranscriptViewHold {
    /// The end of the transcript.
    Tail,
    /// The content under the cursor.
    Cursor { screen_row: smelt_edit::RowIndex },
    /// The content at the top of the viewport.
    Top(PositionMark),
}

pub(in crate::app) struct TranscriptViewAnchors {
    hold: TranscriptViewHold,
    marks: ViewMarks,
    search_current: Option<TranscriptSearchCurrent>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TranscriptRowsKey {
    generation: u64,
    width: u16,
    theme: u64,
    renderer_generation: u64,
    render_env_key: u64,
    start: RowIndex,
    count: RowIndex,
}

/// Rows read by position, newest last, so polling an unchanged range from Lua
/// does not render it again.
#[derive(Default)]
pub(crate) struct TranscriptRowsCache {
    entries: VecDeque<(TranscriptRowsKey, DisplayRows)>,
}

impl TranscriptRowsCache {
    const LIMIT: usize = 16;

    fn get(&mut self, key: &TranscriptRowsKey) -> Option<DisplayRows> {
        let index = self.entries.iter().position(|(entry, _)| entry == key)?;
        let entry = self.entries.remove(index)?;
        let rows = entry.1.clone();
        self.entries.push_back(entry);
        Some(rows)
    }

    fn insert(&mut self, key: TranscriptRowsKey, rows: DisplayRows) {
        if self.entries.len() == Self::LIMIT {
            self.entries.pop_front();
        }
        self.entries.push_back((key, rows));
    }
}

mod app_integration;

impl TuiApp {
    #[cfg(test)]
    pub(crate) fn transcript_total_rows(&mut self) -> smelt_edit::RowIndex {
        self.document_snapshot_for_win(crate::app::TRANSCRIPT_WIN)
            .map(|snapshot| snapshot.total_rows)
            .unwrap_or(0)
    }

    pub(crate) fn transcript_rows_and_breaks_range(
        &mut self,
        start: smelt_edit::RowIndex,
        count: smelt_edit::RowIndex,
    ) -> smelt_edit::DisplayRows {
        let _perf = smelt_perf::perf::begin("transcript:materialize_rows_range");
        self.sync_transcript_renderer_generation();
        let width = self.transcript_width() as u16;
        let key = TranscriptRowsKey {
            generation: self.transcript.projection_generation(),
            width,
            theme: self.ui.theme().revision(),
            renderer_generation: self.lua.transcript_renderer_generation(),
            render_env_key: smelt_view::display_layout::transcript_render_env_key(
                &self.lua,
                &self.inline_options(),
            ),
            start,
            count,
        };
        if let Some(rows) = self.transcript.rows.get(&key) {
            return rows;
        }
        let theme = self.ui.theme().clone();
        let rows = self
            .transcript
            .with_display_document(&self.lua, width, &theme, |document| {
                document.materialize(start..start.saturating_add(count))
            });
        self.transcript.rows.insert(key, rows.clone());
        rows
    }

    pub(crate) fn transcript_visible_rows(
        &mut self,
        start: smelt_edit::RowIndex,
        count: smelt_edit::RowIndex,
    ) -> Vec<String> {
        self.transcript_rows_and_breaks_range(start, count)
            .into_text_rows()
    }

    #[cfg(test)]
    pub(crate) fn transcript_node_at_row(
        &mut self,
        row: smelt_edit::RowIndex,
    ) -> Option<smelt_view::transcript_buf::TranscriptNodeRow> {
        self.sync_transcript_renderer_generation();
        let width = self.transcript_width() as u16;
        self.transcript.node_at_row(&self.lua, width, row)
    }

    /// The block at display row `row`, or under the transcript cursor
    /// without a row.
    fn transcript_block_at_row(
        &mut self,
        row: Option<smelt_edit::RowIndex>,
    ) -> Option<smelt_transcript::transcript_model::BlockId> {
        let row = row.or_else(|| self.transcript_cursor_row())?;
        self.sync_transcript_renderer_generation();
        let width = self.transcript_width() as u16;
        self.transcript.block_at_row(&self.lua, width, row)
    }

    /// The image under the transcript cursor: the one behind a label, or the
    /// one a tool call shows or read when its text leaves nothing to unfold.
    pub(crate) fn transcript_image_at_cursor(&mut self) -> Option<TranscriptImage> {
        let win = self.transcript_win();
        let pos = win.viewer_doc_cursor(self.ui.buf(win.buf)?)?;
        let id = self.transcript_block_at_row(Some(pos.row))?;
        let tool_image = |transcript: &super::transcript_pane::TranscriptPane| {
            let image = transcript.tool_image(id)?;
            Some(TranscriptImage::Shown(image))
        };
        match self.document_span_action_at(crate::app::TRANSCRIPT_WIN, pos) {
            Some(smelt_core::buffer::SpanAction::ViewImage(label)) => self
                .transcript
                .message_image(id, label)
                .or_else(|| tool_image(&self.transcript)),
            _ => {
                let state = self.transcript.history().tool_state(id)?;
                let text = &state.output.as_ref()?.content;
                (text.read().logical_line_count() <= 1).then(|| tool_image(&self.transcript))?
            }
        }
    }

    /// The complete output of the block at `row` or under the cursor.
    pub(crate) fn transcript_output_at_row(
        &mut self,
        row: Option<smelt_edit::RowIndex>,
    ) -> Option<TranscriptOutput> {
        let id = self.transcript_block_at_row(row)?;
        let output = self.transcript.history().block_output(id)?;
        Some(TranscriptOutput {
            title: output.title,
            text: output.content.snapshot(),
            format: output.format,
        })
    }

    pub(crate) fn fold_transcript_node_at_row(
        &mut self,
        row: smelt_edit::RowIndex,
        action: smelt_view::transcript_buf::FoldAction,
        activation: smelt_view::transcript_buf::FoldActivation,
    ) -> bool {
        self.fold_transcript_with(|transcript, lua, width| {
            transcript.fold_node_at_row(lua, width, row, action, activation)
        })
    }

    pub(crate) fn fold_all_transcript_nodes(
        &mut self,
        action: smelt_view::transcript_buf::FoldAction,
    ) -> bool {
        self.fold_transcript_with(|transcript, lua, width| transcript.fold_all(lua, width, action))
    }

    pub(crate) fn fold_transcript_block_kind(
        &mut self,
        kind: &str,
        action: smelt_view::transcript_buf::FoldAction,
    ) -> bool {
        self.fold_transcript_with(|transcript, lua, width| {
            transcript.fold_block_kind(lua, width, kind, action)
        })
    }

    /// Applies `fold` and keeps the view steady. While the transcript is
    /// focused, the content under the cursor holds its screen row, also at
    /// the tail; otherwise a view at the tail stays there.
    fn fold_transcript_with(
        &mut self,
        fold: impl FnOnce(&mut TranscriptDocument, &LuaRuntime, u16) -> bool,
    ) -> bool {
        self.sync_transcript_renderer_generation();
        let width = self.transcript_width() as u16;
        let keep_tail = self.focused_pane() != Some(crate::app::AppFocus::Content);
        let anchors = self.capture_transcript_view_anchors(width, keep_tail);
        let hold = anchors.hold;
        let changed = fold(&mut self.transcript, &self.lua, width);
        if changed {
            let scroll_before = self.transcript_scroll_top();
            self.restore_transcript_view_anchors(width, anchors);
            if let TranscriptViewHold::Cursor { screen_row } = hold {
                self.project_held_transcript_cursor(width, screen_row, scroll_before);
            }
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
        self.transcript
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
        let anchors = self.capture_transcript_view_anchors(width, true);
        let snapshots = self
            .transcript
            .materialize_block_snapshots(&self.lua, width);
        self.restore_transcript_view_anchors(width, anchors);
        snapshots
    }

    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn reveal_transcript_record_block(
        &mut self,
        record_index: usize,
        top_padding: smelt_edit::RowIndex,
        cursor: bool,
    ) -> bool {
        let block = self.transcript.history().block_at_record(record_index);
        block.is_some_and(|block| self.reveal_transcript_block(block, top_padding, cursor))
    }

    pub(crate) fn transcript_top_inset(&self) -> smelt_edit::RowIndex {
        self.lua.shared().transcript_top_inset().max(u64::from(
            self.ui.reserved_top_inset(crate::app::TRANSCRIPT_WIN),
        ))
    }

    /// Jump the transcript cursor `count` blocks of the kind bound to
    /// `motion.kind`, revealing the target block below the transcript's top
    /// inset. Returns false when the jump cannot be revealed, so the motion
    /// resolves through the row document instead.
    pub(crate) fn reveal_transcript_block_jump(
        &mut self,
        motion: smelt_edit::BlockMotion,
        count: usize,
    ) -> bool {
        let Some(roles) = self.lua.shared().transcript_block_roles(motion.kind) else {
            return false;
        };
        let Some(from) = self.transcript_block_motion_origin() else {
            return false;
        };
        let direction = TranscriptNavigationDirection::from_forward(motion.forward);
        let width = self.transcript_width() as u16;
        let block = self
            .transcript
            .block_jump(&self.lua, width, from, &roles, direction, count);
        let top_inset = self.transcript_top_inset();
        block.is_some_and(|block| self.reveal_transcript_block(block.block_id, top_inset, true))
    }

    /// Puts block `block_id` at the top of the view, below `top_padding` rows. One
    /// that this UI does not have goes there once it arrives. Returns false when
    /// the transcript has no such block, as far as is known, or it can't be read.
    pub(crate) fn reveal_transcript_block(
        &mut self,
        block_id: BlockId,
        top_padding: smelt_edit::RowIndex,
        move_cursor: bool,
    ) -> bool {
        self.show_transcript_block(block_id, top_padding, move_cursor, !move_cursor)
    }

    /// The same. With `keep_cursor` the cursor stays at its position, else at its
    /// place on the screen unless it moves to the block.
    pub(super) fn show_transcript_block(
        &mut self,
        block_id: BlockId,
        top_padding: smelt_edit::RowIndex,
        move_cursor: bool,
        keep_cursor: bool,
    ) -> bool {
        if !self.transcript.history().contains(block_id) {
            let way = self.way_to_entry(block_id);
            if let Some(needs) = way {
                let goal = Goal::Block {
                    block_id,
                    top_padding,
                    move_cursor,
                };
                self.seek_in_transcript(TranscriptSeek::new(needs, goal));
            }
            return way.is_some();
        }
        let window_scroll_before = self.transcript_scroll_top();
        let intent = TranscriptScrollIntent::RevealBlock {
            block_id,
            screen_padding_top: top_padding,
            cursor: move_cursor.then_some(TranscriptRevealCursor::TextStart),
        };
        let mut restore = TranscriptProjectionRestore::default();
        if keep_cursor {
            restore.cursor_document_position =
                Some(self.transcript_win().document_view_state().cursor);
        }
        self.record_transcript_scroll_intent_for_projection(
            "reveal_block",
            intent,
            window_scroll_before,
            restore,
            None,
        );
        true
    }

    pub(crate) fn invalidate_for_theme(&mut self) {
        self.transcript.invalidate_theme();
    }

    pub(crate) fn inline_options(&self) -> InlineOptions {
        InlineOptions {
            file_icons: FileIconOptions::new(
                self.core.config.settings.file_icons,
                self.core.config.settings.file_icon_colors,
                self.ui.theme().is_light(),
                Some(self.lifecycle.workspace.cwd_path().to_owned()),
            ),
            math_graphics: self.core.config.settings.math_rendering == "graphics",
        }
    }

    pub(crate) fn sync_inline_options(&mut self) {
        let options = self.inline_options();
        self.transcript.set_inline_options(options);
    }

    pub(crate) fn sync_transcript_renderer_generation(&mut self) {
        let generation = self.lua.transcript_renderer_generation();
        let inline_options = self.inline_options();
        let render_env_key =
            smelt_view::display_layout::transcript_render_env_key(&self.lua, &inline_options);
        self.transcript
            .invalidate_renderer(generation, render_env_key);
    }

    /// Candidates render into a forked UI. Invalidate the transcript only on commit.
    pub(crate) fn show_theme(&mut self, theme: std::sync::Arc<Theme>) {
        self.ui.set_theme(theme);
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

    /// Per-line selection ranges (line, col_start, col_end) in display-cell units.
    /// No-op when no vim visual or selection anchor is active.
    #[cfg(any(test, feature = "harness"))]
    pub(crate) fn transcript_selection_highlights(
        &mut self,
        scroll_top: smelt_edit::RowIndex,
        row_base: smelt_edit::RowIndex,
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
                .doc_ranges_to_row_ranges(buf, viewport_rows, win.row_selection_range(buf, now))
                .into_iter()
                .map(|r| (r.line, r.col_start, r.col_end))
                .collect();
        }
        let vim_visual = win.vim_enabled()
            && matches!(
                win.vim_mode(),
                smelt_edit::VimMode::Visual | smelt_edit::VimMode::VisualLine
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
                smelt_edit::VimMode::Visual | smelt_edit::VimMode::VisualLine => {
                    smelt_edit::vim::visual_range(win.vim_state(), &text, endpoint, win.vim_mode())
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
            .min(usize::MAX as smelt_edit::RowIndex) as usize;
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
    use crate::app::search::SearchDirection;
    use crate::app::test_harness::TestApp;
    use smelt_edit::DocPosition;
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
            let start = buf.byte_at_display_byte_pos(line_idx, 0);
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
        let mut document = super::TranscriptDocument::from(transcript.history);
        document.prepare_layout(&lua, 80);
        let group = document
            .node_at_row(&lua, 80, 0)
            .expect("grouped transcript node");
        assert!(matches!(
            group.id,
            smelt_view::transcript_scene::RenderNodeId::Group(_)
        ));
        let row = group.first_row + group.rows - 1;
        let content_anchor = document
            .content_anchor_at_row(&lua, 80, row)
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
        let mut document = super::TranscriptDocument::from(transcript.history);
        document.prepare_layout(&lua, 80);
        let second = (0..document.total_rows(&lua, 80))
            .filter_map(|row| document.node_at_row(&lua, 80, row))
            .find(|node| node.first_row > 0)
            .expect("second block node");
        let gap_row = second.first_row;
        let content_anchor = document
            .content_anchor_at_row(&lua, 80, gap_row)
            .expect("a gap row has a content anchor");

        assert!(content_anchor.rows_above_text > 0);
        assert_eq!(
            document.row_for_content_anchor(&lua, 80, content_anchor),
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
        let mut document = super::TranscriptDocument::from(transcript.history);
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
        let last_visual = |row| {
            Some((
                DocPosition {
                    row: row + 1,
                    byte_col: 3,
                },
                DocPosition { row, byte_col: 2 },
            ))
        };
        let shown = smelt_edit::DocMarks {
            last_visual: last_visual(before),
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
            unit_range: Some(smelt_edit::DocRange {
                start: DocPosition {
                    row: before,
                    byte_col: 0,
                },
                end: DocPosition {
                    row: before,
                    byte_col: "selection".len(),
                },
            }),
            view_top: Some(before),
        };
        assert_eq!(document.keep_marks(&lua, width, shown, true), shown);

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
            document.keep_marks(&lua, width, shown, true),
            smelt_edit::DocMarks {
                view_top: Some(after),
                last_visual: last_visual(after),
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
                unit_range: Some(smelt_edit::DocRange {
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
        let mut app = TestApp::builder().build();
        let app = &mut app.tui;
        app.transcript.push(smelt_core::Block::Thinking {
            title: None,
            summary_titles: Vec::new(),
            kind: protocol::ReasoningKind::Raw,
            content: (0..20)
                .map(|i| format!("folded prefix {i}"))
                .collect::<Vec<_>>()
                .join("\n")
                .into(),
        });
        app.transcript.push(smelt_core::Block::Text {
            content: "anchor target\nanchor cursor".into(),
        });
        app.transcript.push(smelt_core::Block::Text {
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
        app.search_from_cursor(
            crate::app::TRANSCRIPT_WIN,
            SearchDirection::Forward,
            "anchor cursor".into(),
        );
        let before_match = app
            .overlays
            .search_session()
            .and_then(|session| session.current_range())
            .expect("current search match before fold");
        assert_eq!(before_match.start.row, target_start.saturating_add(1));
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
        assert!(
            app.overlays
                .search_session()
                .and_then(|session| session.current_range())
                .is_some(),
            "current search match after fold"
        );
    }

    #[test]
    fn fold_preserves_transcript_tail_follow() {
        let mut app = TestApp::builder().build();
        let app = &mut app.tui;
        for i in 0..40 {
            app.transcript.push(smelt_core::Block::Text {
                content: format!("tail line {i}").into(),
            });
        }
        app.transcript_win_mut().follow_tail();
        app.render_normal_to(&mut std::io::sink());
        assert!(app.transcript_win().is_following_tail());

        assert!(app.fold_all_transcript_nodes(FoldAction::Close));

        assert!(app.transcript_win().is_following_tail());
    }
}
