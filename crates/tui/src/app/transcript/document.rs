//! The UI's copy of a transcript and its layout. Every entry that it knows is
//! in memory. The projection estimates the rows of the ones not laid out yet,
//! so rows move while more of them get measured: what has to stay in place is
//! kept by its content.

use super::*;
use smelt_edit::{BlockMarkdown, CopyOutput, DocMarks};
use smelt_view::transcript_buf::{FoldAction, FoldActivation, FoldAtRow, TranscriptNodeRow};

/// The view's active marks, the saved endpoints for `gv` and the first row on
/// screen.
#[derive(Clone, Copy)]
pub(super) struct Marks<T>([Option<T>; 8]);

/// The view's marks, each with its content.
pub(super) type ViewMarks = Marks<PositionMark>;

impl<T> Default for Marks<T> {
    fn default() -> Self {
        Self(std::array::from_fn(|_| None))
    }
}

impl<T> Marks<T> {
    fn clear_cursor(&mut self) {
        self.0[0] = None;
    }

    fn map<U>(self, mut f: impl FnMut(T) -> U) -> Marks<U> {
        Marks(self.0.map(|mark| mark.map(&mut f)))
    }
}

impl Marks<DocPosition> {
    fn of(marks: DocMarks) -> Self {
        Self([
            Some(marks.cursor),
            marks.selection_anchor,
            marks.press,
            marks.unit_range.map(|range| range.start),
            marks.unit_range.map(|range| range.end),
            marks.last_visual.map(|(anchor, _)| anchor),
            marks.last_visual.map(|(_, cursor)| cursor),
            marks.view_top.map(|row| DocPosition { row, byte_col: 0 }),
        ])
    }

    /// The marks, with `cursor` where they hold none.
    fn into_doc(self, cursor: DocPosition) -> DocMarks {
        let [own_cursor, selection_anchor, press, unit_start, unit_end, last_anchor, last_cursor, view_top] =
            self.0;
        DocMarks {
            cursor: own_cursor.unwrap_or(cursor),
            last_visual: last_anchor.zip(last_cursor),
            selection_anchor,
            press,
            unit_range: unit_start
                .zip(unit_end)
                .map(|(start, end)| DocRange { start, end }),
            view_top: view_top.map(|top| top.row),
        }
    }
}

/// A position by content.
#[derive(Clone, Copy)]
struct ContentPosition {
    /// The row of the node that shows it.
    at: NodeRowAnchor,
    byte_col: usize,
    /// The position in the text of its block, taken when the width changed:
    /// rows and byte columns of the old width no longer hold it.
    text_offset: Option<BlockTextOffset>,
}

/// A position as the view showed it, and the content there.
#[derive(Clone, Copy)]
pub(crate) struct PositionMark {
    shown: DocPosition,
    at: Option<ContentPosition>,
}

#[derive(Default)]
pub(crate) struct TranscriptDocument {
    pub(super) history: BlockHistory,
    pub(super) projection: smelt_view::transcript_buf::TranscriptProjection,
    /// The view's marks, by content.
    pub(super) marks: ViewMarks,
    pub(super) view: ViewportState,
    /// The transcript goes on after the last entry here, so the end of these is
    /// not its tail.
    pub(super) lacks_end: bool,
    /// Width and rows of the viewport the last projection planned for.
    pub(super) size: Option<(u16, u16)>,
    #[cfg(any(test, feature = "harness"))]
    pub(super) trace: Option<scroll_trace::TranscriptScrollTrace>,
    #[cfg(test)]
    pub(super) projection_count: usize,
}

impl From<BlockHistory> for TranscriptDocument {
    fn from(history: BlockHistory) -> Self {
        Self {
            history,
            ..Self::default()
        }
    }
}

impl TranscriptDocument {
    pub(crate) fn next_refresh_at(&self) -> Option<std::time::Instant> {
        self.projection.next_refresh_at()
    }

    pub(crate) fn history(&self) -> &BlockHistory {
        &self.history
    }

    pub(crate) fn history_mut(&mut self) -> &mut BlockHistory {
        &mut self.history
    }

    /// Drops every entry and where the view was.
    pub(crate) fn clear(&mut self) {
        let mut empty = Self::default();
        empty.set_inline_options(self.projection.inline_options().clone());
        #[cfg(any(test, feature = "harness"))]
        {
            empty.trace = self.trace.take();
        }
        *self = empty;
    }

    /// Drops where the view was, for entries that take the place of all others.
    pub(crate) fn forget_view(&mut self) {
        self.marks = ViewMarks::default();
        self.view = ViewportState::default();
    }

    pub(crate) fn set_lacks_end(&mut self, lacks_end: bool) {
        self.lacks_end = lacks_end;
    }

    pub(crate) fn lacks_end(&self) -> bool {
        self.lacks_end
    }

    pub(crate) fn first_block(&self) -> Option<BlockId> {
        self.history.resident_records().next().map(|(_, id)| id)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.history.is_empty()
    }

    pub(crate) fn projection_generation(&self) -> u64 {
        self.projection.projection_generation()
    }

    pub(crate) fn invalidate_renderer_if_changed(&mut self, generation: u64, render_env_key: u64) {
        self.projection
            .invalidate_renderer_if_changed(generation, render_env_key);
    }

    pub(crate) fn set_inline_options(&mut self, options: InlineOptions) {
        self.projection.set_inline_options(options);
    }

    pub(crate) fn invalidate_theme(&mut self) {
        self.projection.invalidate_theme();
    }

    pub(crate) fn build_rows(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        theme: &Theme,
    ) -> Arc<Vec<String>> {
        self.projection
            .build_rows(lua, &mut self.history, width, theme)
    }

    /// Total transcript rows, which the scrollbar spans.
    pub(crate) fn total_rows(&mut self, lua: &LuaRuntime, width: u16) -> RowIndex {
        self.projection
            .estimated_total_rows(lua, &mut self.history, width)
    }

    pub(crate) fn prepare_layout(&mut self, lua: &LuaRuntime, width: u16) {
        self.projection
            .prepare_layout(lua, &mut self.history, width);
    }

    // Blocks and rows.

    fn block_snapshots(
        &self,
        layout: impl Iterator<Item = (BlockId, RowIndex, RowIndex)>,
    ) -> Vec<TranscriptBlockSnapshot> {
        let history = &self.history;
        layout
            .filter_map(|(block_id, first_row, rows)| {
                Some(TranscriptBlockSnapshot {
                    block_id,
                    role: history.block_kind(block_id)?,
                    first_row,
                    rows,
                    first_line: history.first_line(block_id).unwrap_or_default(),
                    streaming: history.status(block_id) == Some(Status::Streaming),
                })
            })
            .collect()
    }

    /// The blocks the presented frame laid out, with their first row and how
    /// many they take, in that frame's rows, which the transcript window
    /// scrolls by.
    pub(crate) fn visible_block_layout(
        &self,
    ) -> impl Iterator<Item = (BlockId, RowIndex, RowIndex)> + '_ {
        self.projection.visible_block_layout()
    }

    pub(crate) fn visible_block_snapshots(&self) -> Vec<TranscriptBlockSnapshot> {
        self.block_snapshots(self.visible_block_layout())
    }

    /// Every block, laid out exactly.
    pub(crate) fn materialize_block_snapshots(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
    ) -> Vec<TranscriptBlockSnapshot> {
        let layout = self
            .projection
            .materialize_block_layout(lua, &mut self.history, width);
        self.block_snapshots(layout.into_iter())
    }

    pub(crate) fn display_rows(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        theme: &Theme,
        range: Range<RowIndex>,
    ) -> DisplayRows {
        let end = range.end.min(self.total_rows(lua, width));
        if range.start >= end {
            return DisplayRows::empty();
        }
        self.projection.display_rows_for_range(
            lua,
            &mut self.history,
            width,
            theme,
            range.start..end,
        )
    }

    pub(crate) fn copy_range(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        theme: &Theme,
        mut range: DocRange,
        markdown: BlockMarkdown,
    ) -> CopyOutput {
        range.end.row = range.end.row.min(self.total_rows(lua, width));
        if range.start >= range.end {
            return CopyOutput::default();
        }
        self.projection
            .copy_range(lua, &mut self.history, width, theme, range, markdown)
    }

    pub(crate) fn node_at_row(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        row: RowIndex,
    ) -> Option<TranscriptNodeRow> {
        self.projection
            .node_metadata_at_row(lua, &mut self.history, width, row)
    }

    /// The block that row `row` shows, on its own or inside a group.
    pub(crate) fn block_at_row(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        row: RowIndex,
    ) -> Option<BlockId> {
        self.projection
            .block_at_row(lua, &mut self.history, width, row)
    }

    /// The rows of the node that shows block `id`, below its gap.
    pub(crate) fn measured_block_rows(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        id: BlockId,
    ) -> Option<Range<RowIndex>> {
        self.projection
            .measured_block_rows(lua, &mut self.history, width, id)
    }

    /// Where the text of `block_id` starts: a row inside the block, past any
    /// padding or header chrome that opens it, and a byte column.
    pub(super) fn block_text_start(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        block_id: BlockId,
    ) -> Option<DocPosition> {
        self.projection
            .block_text_start(lua, &mut self.history, width, block_id)
    }

    pub(crate) fn fold_node_at_row(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        row: RowIndex,
        action: FoldAction,
        activation: FoldActivation,
    ) -> bool {
        let at = FoldAtRow {
            row,
            action,
            activation,
        };
        row < self.total_rows(lua, width)
            && self
                .projection
                .fold_node_at_row(lua, &mut self.history, width, at)
    }

    pub(crate) fn fold_node(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        id: smelt_view::transcript_scene::RenderNodeId,
        action: smelt_view::transcript_buf::FoldAction,
    ) -> bool {
        self.prepare_layout(lua, width);
        self.projection.fold_node(&self.history, id, action)
    }

    pub(crate) fn fold_all(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        action: smelt_view::transcript_buf::FoldAction,
    ) -> bool {
        let _perf = smelt_perf::perf::begin("transcript:fold_all");
        self.prepare_layout(lua, width);
        self.projection.fold_all(&self.history, action)
    }

    pub(crate) fn fold_block_kind(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        kind: &str,
        action: smelt_view::transcript_buf::FoldAction,
    ) -> bool {
        self.prepare_layout(lua, width);
        self.projection.fold_block_kind(&self.history, kind, action)
    }

    // Rows by content.

    pub(super) fn row_anchor_at_row(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        row: RowIndex,
    ) -> Option<TranscriptRowAnchor> {
        if let Some(anchor) = self.projection.materialized_row_anchor(row) {
            return Some(anchor);
        }
        if row >= self.total_rows(lua, width) {
            return None;
        }
        self.projection
            .row_anchor_at_row(lua, &mut self.history, width, row)
    }

    pub(super) fn row_for_anchor(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        anchor: TranscriptRowAnchor,
    ) -> Option<RowIndex> {
        self.projection
            .row_for_anchor(lua, &mut self.history, width, anchor)
    }

    pub(crate) fn node_row_at_row(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        row: RowIndex,
    ) -> Option<NodeRowAnchor> {
        if row >= self.total_rows(lua, width) {
            return None;
        }
        let node = self.node_at_row(lua, width, row)?;
        Some(NodeRowAnchor {
            block_id: self
                .projection
                .representative_block_id_for_node_index(node.index)?,
            node_index: node.index,
            row_anchor: TranscriptRowAnchor {
                id: node.id,
                row_offset: node.row_offset,
            },
        })
    }

    pub(crate) fn row_for_node_row(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        at: NodeRowAnchor,
    ) -> Option<RowIndex> {
        if let Some(row) = self.row_for_anchor(lua, width, at.row_anchor) {
            return Some(row);
        }
        self.row_in_block_node(lua, width, at.block_id, at.row_anchor.row_offset)
    }

    /// The row `row_offset` rows into the node that shows `block_id`.
    fn row_in_block_node(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        block_id: BlockId,
        row_offset: RowIndex,
    ) -> Option<RowIndex> {
        let anchor = self.projection.row_anchor_for_block_node_row(
            lua,
            &mut self.history,
            width,
            block_id,
            row_offset,
        )?;
        self.row_for_anchor(lua, width, anchor)
    }

    /// Row `row_offset` rows into `block_id`, measuring only that block.
    pub(super) fn block_target_row(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        block_id: BlockId,
        row_offset: RowIndex,
    ) -> Option<(RowIndex, TranscriptRowAnchor)> {
        let (anchor, row) = self.projection.exact_block_row_target(
            lua,
            &mut self.history,
            width,
            block_id,
            row_offset,
        )?;
        Some((row, anchor))
    }

    pub(super) fn content_anchor_at_row(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        row: RowIndex,
    ) -> Option<TranscriptContentAnchor> {
        let row_anchor = self.row_anchor_at_row(lua, width, row)?;
        self.content_anchor_for_row_anchor(row_anchor, row)
    }

    fn content_anchor_for_row_anchor(
        &self,
        row_anchor: TranscriptRowAnchor,
        fallback_row: RowIndex,
    ) -> Option<TranscriptContentAnchor> {
        let (block_id, position) = if let Some(block_id) = row_anchor.id.as_block_id() {
            let position = self
                .projection
                .block_text_position_for_anchor(&self.history, row_anchor)?;
            (block_id, position)
        } else {
            let block_id = self
                .projection
                .representative_block_id_for_row_anchor(row_anchor)?;
            let position = smelt_view::transcript_buf::BlockTextPosition {
                row: 0,
                rows_above_text: 0,
            };
            (block_id, position)
        };
        Some(TranscriptContentAnchor {
            block_id,
            block_row_offset: position.row,
            rows_above_text: position.rows_above_text,
            text_position: None,
            row_anchor,
            fallback_row,
        })
    }

    pub(super) fn row_for_content_anchor(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        anchor: TranscriptContentAnchor,
    ) -> Option<RowIndex> {
        if anchor.row_anchor.id.as_block_id().is_none() {
            if let Some(row) = self.row_for_anchor(lua, width, anchor.row_anchor) {
                return Some(row);
            }
        }
        let row_anchor = self.block_row_anchor_for_content_anchor(lua, width, anchor)?;
        self.row_for_anchor(lua, width, row_anchor)
    }

    /// The block-node row of `anchor` by its block: its text row, moved up
    /// into the leading gap when it sits there.
    pub(super) fn block_row_anchor_for_content_anchor(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        anchor: TranscriptContentAnchor,
    ) -> Option<TranscriptRowAnchor> {
        let mut row_anchor = self.projection.row_anchor_for_block(
            lua,
            &mut self.history,
            width,
            anchor.block_id,
            anchor.block_row_offset,
        )?;
        row_anchor.row_offset = row_anchor.row_offset.saturating_sub(anchor.rows_above_text);
        Some(row_anchor)
    }

    // Search.

    /// `position` by the content there.
    pub(crate) fn content_at(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        position: DocPosition,
    ) -> Option<TranscriptPosition> {
        Some(TranscriptPosition {
            at: self.node_row_at_row(lua, width, position.row)?,
            byte_col: position.byte_col,
        })
    }

    /// The matches for `query` in node `index`, in order.
    fn node_matches(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        theme: &Theme,
        index: usize,
        query: &str,
    ) -> Vec<TranscriptSearchMatch> {
        let node = self
            .projection
            .measured_node(lua, &mut self.history, width, index);
        let block_id = self
            .projection
            .representative_block_id_for_node_index(index);
        let Some((node, block_id)) = node.zip(block_id) else {
            return Vec::new();
        };
        let end = node.first_row.saturating_add(node.rows);
        let display = self.display_rows(lua, width, theme, node.first_row..end);
        let rows = (node.first_row..).zip(&display.rows);
        rows.flat_map(|(row, display)| {
            smelt_edit::display_row_matches(display, row, query).map(move |range| (row, range))
        })
        .enumerate()
        .map(|(ordinal, (row, range))| TranscriptSearchMatch {
            range,
            anchor: NodeRowAnchor {
                block_id,
                node_index: index,
                row_anchor: TranscriptRowAnchor {
                    id: node.id,
                    row_offset: row - node.first_row,
                },
            },
            ordinal,
        })
        .collect()
    }

    /// The next match for `query` from `start` on, around the ends of the
    /// transcript, until the block `until` or where it starts. `more` tells
    /// whether entries on a side are not known.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn search_step(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        theme: &Theme,
        query: &str,
        texts: &mut TranscriptSearchTexts,
        start: TranscriptSearchStart,
        until: Option<BlockId>,
        forward: bool,
        more: impl Fn(Side) -> bool,
    ) -> TranscriptSearchStep {
        use TranscriptSearchStep::{Found, Missing, Unknown};

        let _perf = smelt_perf::perf::begin("search:transcript:step");
        let needle = smelt_edit::SearchPattern::parse(query).needle;
        let row = match start {
            TranscriptSearchStart::Position(start) => self.row_for_node_row(lua, width, start.at),
            TranscriptSearchStart::Block(id) => self.row_in_block_node(lua, width, id, 0),
        };
        let Some(first) = row.and_then(|row| self.node_at_row(lua, width, row)) else {
            return Missing;
        };
        // A part of the first node, which comes again in the end, or all of it.
        let part = match start {
            TranscriptSearchStart::Position(start) => Some((first.row_offset, start.byte_col)),
            TranscriptSearchStart::Block(_) => None,
        };
        let nodes = self.projection.nodes().len();
        let until = until.or_else(|| {
            let mut blocks = self.projection.nodes()[first.index].block_ids();
            match forward {
                true => blocks.last(),
                false => blocks.next(),
            }
        });
        let Some(until) = until else {
            return Missing;
        };
        let mut index = first.index;
        for step in 0..=nodes {
            let part = part.filter(|_| step == 0);
            let may_show = {
                let mut blocks = self.projection.nodes()[index].block_ids();
                blocks.any(|id| texts.may_hold(&self.history, id, needle))
            };
            if may_show {
                let matches = self.node_matches(lua, width, theme, index, query);
                let ahead = |matched: &TranscriptSearchMatch| {
                    let at = (
                        matched.anchor.row_anchor.row_offset,
                        matched.range.start.byte_col,
                    );
                    part.is_none_or(|from| if forward { at >= from } else { at < from })
                };
                let mut matches = matches.into_iter().filter(ahead);
                let found = if forward {
                    matches.next()
                } else {
                    matches.next_back()
                };
                if let Some(found) = found {
                    return Found(found);
                }
            }
            let mut blocks = self.projection.nodes()[index].block_ids();
            if part.is_none() && blocks.any(|id| id == until) {
                return Missing;
            }
            let known_end = if forward {
                index + 1 == nodes
            } else {
                index == 0
            };
            // Past an end the search goes on at the other one.
            let sides = match forward {
                true => [Side::After, Side::Before],
                false => [Side::Before, Side::After],
            };
            let unknown = sides.into_iter().find(|side| known_end && more(*side));
            if let Some(side) = unknown {
                // More entries can join the last node, so it is searched again.
                let from = match (step, start) {
                    (0, TranscriptSearchStart::Position(start)) => Some(start),
                    _ => self.search_edge(index, !forward),
                };
                return from.map_or(Missing, |start| Unknown { side, start, until });
            }
            index = match (forward, known_end) {
                (true, true) => 0,
                (true, false) => index + 1,
                (false, true) => nodes - 1,
                (false, false) => index - 1,
            };
        }
        Missing
    }

    /// The end of node `index`, or its start.
    fn search_edge(&self, index: usize, end: bool) -> Option<TranscriptPosition> {
        let edge = if end { RowIndex::MAX } else { 0 };
        Some(TranscriptPosition {
            at: NodeRowAnchor {
                block_id: self
                    .projection
                    .representative_block_id_for_node_index(index)?,
                node_index: index,
                row_anchor: TranscriptRowAnchor {
                    id: self.projection.nodes()[index].id(),
                    row_offset: edge,
                },
            },
            byte_col: edge as usize,
        })
    }

    /// Where the match that `current` was is now.
    pub(crate) fn current_search_match(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        theme: &Theme,
        current: &TranscriptSearchCurrent,
    ) -> Option<TranscriptSearchMatch> {
        let matched = current.matched;
        let row = self.row_for_node_row(lua, width, matched.anchor)?;
        let index = self.node_at_row(lua, width, row)?.index;
        self.node_matches(lua, width, theme, index, &current.query)
            .into_iter()
            .find(|found| found.ordinal == matched.ordinal)
    }

    // Navigation by blocks.

    pub(crate) fn current_navigation_anchor(&self) -> Option<TranscriptSemanticAnchor> {
        if let Some(anchor) = self.view.navigation_anchor {
            return Some(anchor);
        }
        if let Some(TranscriptResolvedViewportAnchor {
            top: TranscriptScrollAnchor::Content(anchor),
            ..
        }) = self.view.resolved_anchor
        {
            return Some(anchor.into());
        }
        let first = self.history.blocks().first();
        first.map(|&block_id| TranscriptSemanticAnchor {
            block_id,
            row_offset: 0,
        })
    }

    /// The navigation entry of block `block_id`, unless it has nothing to show.
    fn navigation_entry(&self, block_id: BlockId) -> Option<TranscriptNavigationBlock> {
        let first_line = self.history.first_line(block_id).unwrap_or_default();
        (!first_line.is_empty()).then(|| TranscriptNavigationBlock {
            block_id,
            role: self.history.block_kind(block_id).unwrap_or_default(),
            first_line,
        })
    }

    fn has_role(&self, block_id: BlockId, roles: &[&str]) -> bool {
        let role = self.history.block_kind(block_id).unwrap_or_default();
        roles.contains(&role)
    }

    /// The navigation entry of block `block_id` when it has any of `roles`.
    fn navigation_entry_with_role(
        &self,
        block_id: BlockId,
        roles: &[&str],
    ) -> Option<TranscriptNavigationBlock> {
        let entry = self.has_role(block_id, roles);
        entry.then(|| self.navigation_entry(block_id)).flatten()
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
        let entry = |block_id: &BlockId| self.navigation_entry_with_role(*block_id, roles);
        let at = self.history.position(anchor.block_id)?;
        let blocks = self.history.blocks();
        match direction {
            TranscriptNavigationDirection::Next => blocks[at + 1..].iter().find_map(entry),
            TranscriptNavigationDirection::Previous => {
                let end = at + usize::from(anchor.row_offset > 0);
                blocks[..end].iter().rev().find_map(entry)
            }
        }
    }

    /// The block that [`Self::navigation_block`] finds above the viewport.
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

    /// The block `count` block motions among blocks with any of `roles` land on
    /// from `from`. Each block is landed on at the start of its text. The block holding `from` counts as the previous one when `from`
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
            if let Some(block) = self.navigation_entry_with_role(anchor.block_id, roles) {
                target = Some(block);
                count -= 1;
            }
        }
        for _ in 0..count {
            let block = self.navigation_block(anchor, roles, direction)?;
            anchor = TranscriptSemanticAnchor {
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
        let row_anchor = match self.view.presented_rows.anchor_at(from.row) {
            Some(anchor) => {
                self.projection
                    .prepare_row_index(lua, &mut self.history, width);
                anchor
            }
            None => self.row_anchor_at_row(lua, width, from.row)?,
        };
        if let Some(anchor) = self.content_anchor_for_row_anchor(row_anchor, from.row) {
            let within = DocPosition {
                row: anchor.block_row_offset,
                byte_col: from.byte_col,
            };
            return Some((anchor.into(), Some(within)));
        }
        let block_id = row_anchor.id.as_block_id()?;
        let anchor = TranscriptSemanticAnchor {
            block_id,
            row_offset: 0,
        };
        Some((anchor, None))
    }

    /// Where the text of the block [`Self::block_jump`] lands on starts.
    pub(crate) fn block_landing(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        from: DocPosition,
        roles: &[&str],
        direction: TranscriptNavigationDirection,
        count: usize,
    ) -> Option<DocPosition> {
        let from = TranscriptNavigationOrigin::Position(from);
        let block = self.block_jump(lua, width, from, roles, direction, count)?;
        let (start, _) = self.block_target_row(lua, width, block.block_id, 0)?;
        let text = self
            .block_text_start(lua, width, block.block_id)
            .unwrap_or_default();
        Some(DocPosition {
            row: start.saturating_add(text.row),
            byte_col: text.byte_col,
        })
    }

    // Marks.

    /// Keeps `marks` on their content, and returns where they are now: rows
    /// measured above a mark move it. Without `keep_cursor` the cursor stays
    /// where it is.
    pub(crate) fn keep_marks(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        marks: DocMarks,
        keep_cursor: bool,
    ) -> DocMarks {
        if self.begin_width_change(width) {
            return marks;
        }
        let mut shown = Marks::of(marks);
        if !keep_cursor {
            shown.clear_cursor();
        }
        let kept = self.marks;
        // Taking a mark measures its block, which moves the rows below, so the
        // lowest go first.
        let mut placed: ViewMarks = Marks::default();
        let mut lowest_first: Vec<_> = shown
            .0
            .into_iter()
            .enumerate()
            .filter_map(|(i, shown)| Some((shown?, i)))
            .collect();
        lowest_first.sort_unstable_by_key(|(shown, _)| std::cmp::Reverse(shown.row));
        for (shown, i) in lowest_first {
            let kept = kept.0[i].filter(|kept| kept.shown == shown);
            placed.0[i] = Some(kept.unwrap_or_else(|| self.mark_position(lua, width, shown)));
        }
        self.measure_marks(lua, width, placed);
        for mark in placed.0.iter_mut().flatten() {
            let position = self.position_of_mark(lua, width, *mark);
            let moved = self.mark_position(lua, width, position);
            *mark = PositionMark {
                shown: moved.shown,
                at: moved.at.or(mark.at),
            };
        }
        self.marks = placed;
        placed.map(|mark| mark.shown).into_doc(marks.cursor)
    }

    /// Measures the blocks that hold `marks`. Resolving a mark does so, which
    /// moves the marks below it.
    pub(super) fn measure_marks(&mut self, lua: &LuaRuntime, width: u16, marks: ViewMarks) {
        for mark in marks.0.into_iter().flatten() {
            self.position_of_mark(lua, width, mark);
        }
    }

    /// `position` with the content there, to find it again once rows move.
    pub(crate) fn mark_position(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        position: DocPosition,
    ) -> PositionMark {
        let at = self
            .node_row_at_row(lua, width, position.row)
            .map(|at| ContentPosition {
                at,
                byte_col: position.byte_col,
                text_offset: None,
            });
        PositionMark {
            shown: position,
            at,
        }
    }

    /// Where the content of `mark` is now; where it was shown when it has
    /// none any more.
    pub(crate) fn position_of_mark(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        mark: PositionMark,
    ) -> DocPosition {
        let Some(at) = mark.at else {
            return mark.shown;
        };
        if let Some(position) = self.reflowed_position(lua, width, at) {
            return position;
        }
        DocPosition {
            row: self
                .measured_row(lua, width, at.at)
                .unwrap_or(mark.shown.row),
            byte_col: at.byte_col,
        }
    }

    /// The row of `at` now. A block is measured first: a height estimate
    /// would clamp rows inside it.
    pub(crate) fn measured_row(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        at: NodeRowAnchor,
    ) -> Option<RowIndex> {
        match at.row_anchor.id.as_block_id() {
            Some(block_id) => self
                .projection
                .row_anchor_for_block_node_row_exact(
                    lua,
                    &mut self.history,
                    width,
                    block_id,
                    at.row_anchor.row_offset,
                )
                .and_then(|exact| self.row_for_anchor(lua, width, exact)),
            None => self.row_for_node_row(lua, width, at),
        }
    }

    /// `marks` with the content at each, to find them again once rows move.
    pub(super) fn mark_view(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        marks: smelt_edit::DocMarks,
    ) -> ViewMarks {
        Marks::of(marks).map(|position| self.mark_position(lua, width, position))
    }

    /// Where the content of `marks` is now.
    pub(super) fn position_of_view_marks(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        marks: ViewMarks,
    ) -> smelt_edit::DocMarks {
        self.measure_marks(lua, width, marks);
        marks
            .map(|mark| self.position_of_mark(lua, width, mark))
            .into_doc(smelt_edit::DocPosition::default())
    }

    /// The text offset of `position` in its block at `width`, the width of
    /// the active layout.
    fn block_text_offset_of(
        &self,
        width: u16,
        position: ContentPosition,
    ) -> Option<BlockTextOffset> {
        let anchor = position.at.row_anchor;
        let block_id = anchor.id.as_block_id()?;
        let text = self
            .projection
            .block_text_position_for_anchor(&self.history, anchor)?;
        if text.rows_above_text > 0 {
            return None;
        }
        let at = DocPosition {
            row: text.row,
            byte_col: position.byte_col,
        };
        self.projection.block_text_offset(width, block_id, at)
    }

    /// Where `position` is at `width` by its text offset.
    fn reflowed_position(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        position: ContentPosition,
    ) -> Option<DocPosition> {
        let offset = position.text_offset?;
        let block_id = position.at.row_anchor.id.as_block_id()?;
        let history = &mut self.history;
        let projection = &mut self.projection;
        let text =
            projection.block_position_for_text_offset(lua, history, width, block_id, offset)?;
        let anchor = projection.row_anchor_for_block(lua, history, width, block_id, text.row)?;
        Some(DocPosition {
            row: projection.row_for_anchor(lua, history, width, anchor)?,
            byte_col: text.byte_col,
        })
    }

    /// Starts a projection at `width`. Once the width changed since the last
    /// one, takes the text positions of the marks and the viewport anchor
    /// from the layout at the previous width, before anything measures
    /// `width`. Returns whether the width changed: the marks then wait for
    /// the projection at `width` to place them.
    pub(super) fn begin_width_change(&mut self, width: u16) -> bool {
        let Some((previous, _)) = self.size.filter(|(previous, _)| *previous != width) else {
            return false;
        };
        let mut marks = self.marks;
        let marked = marks.0.iter_mut().flatten();
        for at in marked.filter_map(|mark| mark.at.as_mut()) {
            if at.text_offset.is_none() {
                at.text_offset = self.block_text_offset_of(previous, *at);
            }
        }
        self.marks = marks;
        self.keep_viewport_text(previous);
        true
    }
}

#[cfg(any(test, feature = "harness"))]
impl TranscriptDocument {
    /// Appends `block` at the end of the transcript and returns its id.
    pub(crate) fn push(
        &mut self,
        block: smelt_transcript::transcript_model::Block,
    ) -> Option<BlockId> {
        let mut transcript = smelt_transcript::content::transcript::Transcript::from_block_history(
            std::mem::take(&mut self.history),
        );
        let id = transcript.push(block);
        self.history = transcript.history;
        id
    }
}

#[cfg(test)]
impl TranscriptDocument {
    pub(crate) fn projection_count(&self) -> usize {
        self.projection_count
    }

    pub(crate) fn reset_projection_counters(&mut self) {
        self.projection.reset_counters();
    }

    pub(crate) fn projection_counters(
        &self,
    ) -> smelt_view::transcript_buf::TranscriptProjectionCounters {
        self.projection.counters()
    }

    pub(crate) fn inline_options(&self) -> &InlineOptions {
        self.projection.inline_options()
    }
}
