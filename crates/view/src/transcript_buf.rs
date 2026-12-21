use super::display_layout::{
    render_block_into, LayoutCache, MeasureCtx, RenderCtx, TranscriptRenderEnv,
};
use crate::estimate_text_rows;
use crate::transcript_scene::{
    NodeLayoutKey, RenderNode, RenderNodeId, TranscriptDefaultViewPolicy,
    TranscriptPresentationState, TranscriptScene, TRANSCRIPT_APPEND_HEADROOM,
};
#[cfg(test)]
use smelt_buffer::buffer::{LineDecoration, Span};
use smelt_buffer::buffer::{RenderedBufferRebuild, RenderedRowMetadata};
use smelt_buffer::copy::{copy_byte_range, BlockMarkdown, CopyRangeAccumulator};
use smelt_edit::Theme;
use smelt_edit::{
    add_signed_row, clamp_scroll, row_to_usize, BufCreateOpts, BufId, Buffer, CopyOutput,
    DisplayRow, DisplayRows, DocPosition, DocRange, MaterializedRows, RowBreak, RowIndex,
};
use smelt_transcript::content::highlight::InlineOptions;
use smelt_transcript::transcript_model::{BlockHistory, BlockId, BlockText, LayoutKey, ViewState};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

mod row_position;
pub use row_position::BlockRowPosition;

const COPY_CHUNK_NODES: usize = 64;

pub struct TranscriptProjection {
    transcript_scene: TranscriptScene,
    row_hints: RowHints,
    default_view_policy: TranscriptDefaultViewPolicy,
    presentation: TranscriptPresentationState,
    layout_cache: LayoutCache,
    pending_changed_blocks: HashSet<BlockId>,
    active_width: u16,
    visible: VisibleProjectionState,
    measurements: MeasurementIndexStore,
    projection_generation: u64,
    renderer_generation: Option<u64>,
    render_env_key: u64,
    inline_options: InlineOptions,
    display_layout_budget: usize,
    full_rows_budget: usize,
    #[cfg(any(test, feature = "harness"))]
    counters: TranscriptProjectionCounters,
}

/// Rows the caller already knows for unmeasured persisted blocks at one width,
/// preferred over the blocks' stored estimates. A block's hint holds only
/// for the view state it was given in.
#[derive(Default)]
struct RowHints {
    width: u16,
    rows: HashMap<BlockId, RowIndex>,
    /// Presentation generation the hints hold for.
    presentation_generation: u64,
}

impl RowHints {
    fn estimated_rows(&self, id: BlockId, width: u16) -> Option<RowIndex> {
        self.rows.get(&id).filter(|_| self.width == width).copied()
    }
}

#[derive(Clone, Copy)]
struct ProjectedRowIdentity {
    exact: ProjectionAnchor,
    content: Option<ProjectionAnchor>,
}

impl ProjectedRowIdentity {
    fn node_anchor(&self) -> Option<TranscriptRowAnchor> {
        match self.exact {
            ProjectionAnchor::Node { id, row_offset } => {
                Some(TranscriptRowAnchor { id, row_offset })
            }
            ProjectionAnchor::RenderedBlockRow { .. } => None,
        }
    }
}

#[derive(Default)]
struct VisibleProjectionState {
    materialized: Option<MaterializedProjection>,
    /// Block layout from the last visible `project()`. Surfaced to Lua via `visible_blocks`.
    block_layout: Vec<LayoutEntry>,
    /// Absolute row represented by local row 0 in the backing buffer.
    row_base: RowIndex,
    /// Total rows in the logical transcript represented by the visible projection.
    total_rows: RowIndex,
    /// Exact and content-aware identities for each backing buffer line.
    row_identities: Vec<ProjectedRowIdentity>,
    /// Cached `build_rows` result for full-text consumers (Lua API, vim navigation).
    full_rows: Option<CachedRows>,
}

struct MeasurementIndexStore {
    active: TranscriptHeightIndex,
    entries: VecDeque<DisplayRowIndexEntry>,
    retained_bytes: usize,
    budget: usize,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TranscriptRenderMemorySnapshot {
    pub layout_bytes: usize,
    pub pinned_layout_bytes: usize,
    pub height_index_bytes: usize,
    pub height_index_cache_bytes: usize,
    pub visible_rows_bytes: usize,
    pub full_rows_bytes: usize,
    pub oversize_debt_bytes: usize,
}

impl Default for MeasurementIndexStore {
    fn default() -> Self {
        Self {
            active: TranscriptHeightIndex::default(),
            entries: VecDeque::new(),
            retained_bytes: 0,
            budget: 2 * 1024 * 1024,
        }
    }
}

#[cfg(any(test, feature = "harness"))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TranscriptProjectionCounters {
    pub full_row_builds: usize,
    pub full_layout_materializations: usize,
    pub layout_cache: usize,
    pub exact_height_measured_blocks: usize,
    pub projection_planning_passes: usize,
    pub range_materialized_blocks: usize,
    pub max_range_materialized_blocks: usize,
    pub range_materialized_rows: usize,
    pub max_range_materialized_rows: usize,
}

#[cfg(any(test, feature = "harness"))]
thread_local! {
    static FULL_LAYOUT_BUFFER_RENDERS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(any(test, feature = "harness"))]
pub(super) fn record_full_layout_buffer_render() {
    FULL_LAYOUT_BUFFER_RENDERS.with(|count| count.set(count.get().saturating_add(1)));
}

#[cfg(test)]
fn reset_full_layout_buffer_renders() {
    FULL_LAYOUT_BUFFER_RENDERS.with(|count| count.set(0));
}

#[cfg(test)]
fn full_layout_buffer_renders() -> usize {
    FULL_LAYOUT_BUFFER_RENDERS.with(|count| count.get())
}

struct CachedRows {
    rows: Arc<Vec<String>>,
    generation: u64,
    renderer_generation: u64,
    render_env_key: u64,
    presentation_generation: u64,
    width: u16,
}

fn cached_rows_retained_bytes(rows: &Arc<Vec<String>>) -> usize {
    rows.capacity()
        .saturating_mul(std::mem::size_of::<String>())
        .saturating_add(rows.iter().map(String::capacity).sum::<usize>())
}

#[derive(Clone, Copy)]
struct RowIndexKey {
    width: u16,
    renderer_generation: u64,
    render_env_key: u64,
    presentation_generation: u64,
    base_key: LayoutKey,
}

#[derive(Clone)]
struct DisplayRowIndexEntry {
    width: u16,
    renderer_generation: u64,
    render_env_key: u64,
    nodes: Vec<DisplayRowIndexNode>,
}

#[derive(Clone)]
struct DisplayRowIndexNode {
    id: RenderNodeId,
    key: NodeLayoutKey,
    exact_height: u64,
}

impl DisplayRowIndexEntry {
    fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(
            self.nodes
                .capacity()
                .saturating_mul(std::mem::size_of::<DisplayRowIndexNode>()),
        )
    }
}

impl RowIndexKey {
    fn new(
        width: u16,
        renderer_generation: u64,
        render_env_key: u64,
        presentation_generation: u64,
    ) -> Self {
        Self {
            width,
            renderer_generation,
            render_env_key,
            presentation_generation,
            base_key: base_layout_key(width),
        }
    }
}

#[derive(Default)]
struct TranscriptHeightIndex {
    nodes: Vec<TranscriptHeightNode>,
    prefix_rows: Vec<RowIndex>,
    prefix_dirty_from: Option<usize>,
    generation: u64,
    renderer_generation: u64,
    render_env_key: u64,
    presentation_generation: u64,
    width: u16,
}

struct TranscriptHeightNode {
    id: RenderNodeId,
    key: NodeLayoutKey,
    estimated_height: RowIndex,
    exact_height: Option<RowIndex>,
}

impl TranscriptHeightNode {
    fn measured_or_estimated_height(&self) -> RowIndex {
        self.exact_height.unwrap_or(self.estimated_height)
    }
}

impl TranscriptHeightIndex {
    fn is_current(&self, plan: &TranscriptScene, key: RowIndexKey) -> bool {
        self.generation == plan.revision
            && self.renderer_generation == key.renderer_generation
            && self.render_env_key == key.render_env_key
            && self.presentation_generation == key.presentation_generation
            && self.width == key.width
            && self.nodes.len() == plan.len()
    }

    fn rebuild_if_stale(
        &mut self,
        history: &BlockHistory,
        hints: &RowHints,
        plan: &TranscriptScene,
        policy: &TranscriptDefaultViewPolicy,
        presentation: &TranscriptPresentationState,
        key: RowIndexKey,
    ) {
        let gen = plan.revision;
        if self.generation == gen
            && self.renderer_generation == key.renderer_generation
            && self.render_env_key == key.render_env_key
            && self.presentation_generation == key.presentation_generation
            && self.width == key.width
        {
            return;
        }

        let keep_measurements = self.renderer_generation == key.renderer_generation
            && self.render_env_key == key.render_env_key
            && self.width == key.width;
        let old_nodes = if keep_measurements {
            std::mem::take(&mut self.nodes)
        } else {
            Vec::new()
        };
        self.nodes.clear();
        self.nodes
            .reserve(plan.len().saturating_add(TRANSCRIPT_APPEND_HEADROOM));
        for index in 0..plan.len() {
            let Some(id) = plan.node_id(index) else {
                continue;
            };
            let Some(node_key) = plan.node_key(policy, history, presentation, index, key.base_key)
            else {
                continue;
            };
            let old_same_index = old_nodes.get(index).filter(|node| node.id == id);
            let estimated_height = old_same_index
                .map(TranscriptHeightNode::measured_or_estimated_height)
                .or_else(|| {
                    old_nodes
                        .iter()
                        .find(|node| node.id == id)
                        .map(TranscriptHeightNode::measured_or_estimated_height)
                })
                .unwrap_or_else(|| estimate_node_height(history, hints, plan, index, node_key));
            let same_previous = index == 0
                || old_nodes
                    .get(index.saturating_sub(1))
                    .zip(self.nodes.get(index.saturating_sub(1)))
                    .is_some_and(|(old, new)| old.id == new.id && old.key == new.key);
            let exact_height = old_same_index
                .filter(|node| node.key == node_key && same_previous)
                .and_then(|node| node.exact_height);
            self.nodes.push(TranscriptHeightNode {
                id,
                key: node_key,
                estimated_height,
                exact_height,
            });
        }
        self.generation = gen;
        self.renderer_generation = key.renderer_generation;
        self.render_env_key = key.render_env_key;
        self.presentation_generation = key.presentation_generation;
        self.width = key.width;
        self.rebuild_prefix_rows();
    }

    fn set_exact_height(&mut self, index: usize, rows: RowIndex) -> bool {
        let Some(node) = self.nodes.get_mut(index) else {
            return false;
        };
        if node.exact_height == Some(rows) {
            return false;
        }
        node.exact_height = Some(rows);
        self.mark_prefix_dirty_from(index);
        true
    }

    fn invalidate_for_width(&mut self, width: u16) {
        if self.width == width {
            return;
        }
        self.width = width;
        if self.nodes.is_empty() {
            self.prefix_dirty_from = None;
            return;
        }
        for node in &mut self.nodes {
            node.estimated_height = node.measured_or_estimated_height();
            node.exact_height = None;
            node.key.width = width;
        }
        self.mark_prefix_dirty_from(0);
    }

    /// Reuse an unchanged index, or keep the scene's stable prefix and
    /// rebuild only the nodes after it.
    fn try_reuse_or_extend(
        &mut self,
        history: &BlockHistory,
        hints: &RowHints,
        plan: &TranscriptScene,
        policy: &TranscriptDefaultViewPolicy,
        presentation: &TranscriptPresentationState,
        key: RowIndexKey,
    ) -> bool {
        let old_len = self.nodes.len();
        if self.renderer_generation != key.renderer_generation
            || self.render_env_key != key.render_env_key
        {
            return false;
        }
        if old_len == plan.len()
            && self.generation == plan.revision
            && self.renderer_generation == key.renderer_generation
            && self.render_env_key == key.render_env_key
            && self.presentation_generation == key.presentation_generation
            && self.width == key.width
        {
            return true;
        }
        if old_len == plan.len()
            && self.generation == plan.revision
            && self.renderer_generation == key.renderer_generation
            && self.render_env_key == key.render_env_key
            && self.presentation_generation == key.presentation_generation
        {
            self.invalidate_for_width(key.width);
            return true;
        }
        if self.width == key.width && self.presentation_generation == key.presentation_generation {
            if let Some((prefix_len, prefix_revision)) = plan.stable_prefix() {
                if old_len >= prefix_len && self.generation == prefix_revision {
                    self.nodes.truncate(prefix_len);
                    for index in prefix_len..plan.len() {
                        let Some(id) = plan.node_id(index) else {
                            return false;
                        };
                        let Some(node_key) =
                            plan.node_key(policy, history, presentation, index, key.base_key)
                        else {
                            return false;
                        };
                        self.nodes.push(TranscriptHeightNode {
                            id,
                            key: node_key,
                            estimated_height: estimate_node_height(
                                history, hints, plan, index, node_key,
                            ),
                            exact_height: None,
                        });
                    }
                    self.generation = plan.revision;
                    self.renderer_generation = key.renderer_generation;
                    self.render_env_key = key.render_env_key;
                    self.presentation_generation = key.presentation_generation;
                    self.mark_prefix_dirty_from(prefix_len);
                    return true;
                }
            }
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_changed_blocks(
        &mut self,
        history: &BlockHistory,
        hints: &RowHints,
        plan: &TranscriptScene,
        policy: &TranscriptDefaultViewPolicy,
        presentation: &TranscriptPresentationState,
        key: RowIndexKey,
        block_ids: &HashSet<BlockId>,
    ) -> bool {
        if self.renderer_generation != key.renderer_generation
            || self.render_env_key != key.render_env_key
            || self.presentation_generation != key.presentation_generation
            || self.width != key.width
            || self.nodes.len() != plan.len()
        {
            return false;
        }

        let mut changed_indices = Vec::with_capacity(block_ids.len());
        for id in block_ids {
            let Some(index) = plan.index_for_block(*id) else {
                return false;
            };
            changed_indices.push(index);
        }
        if !self.reset_nodes(
            history,
            hints,
            plan,
            policy,
            presentation,
            key,
            changed_indices,
        ) {
            return false;
        }
        self.generation = plan.revision;
        true
    }

    /// Brings a current index up to a newer presentation generation by
    /// re-estimating only the nodes whose view state changed.
    fn apply_presentation_changes(
        &mut self,
        history: &BlockHistory,
        hints: &RowHints,
        plan: &TranscriptScene,
        policy: &TranscriptDefaultViewPolicy,
        presentation: &TranscriptPresentationState,
        key: RowIndexKey,
    ) -> bool {
        if self.presentation_generation == key.presentation_generation {
            return true;
        }
        if self.generation != plan.revision
            || self.renderer_generation != key.renderer_generation
            || self.render_env_key != key.render_env_key
            || self.width != key.width
            || self.nodes.len() != plan.len()
        {
            return false;
        }
        let Some(changed) = presentation.changed_since(self.presentation_generation) else {
            return false;
        };
        let mut changed_indices = Vec::new();
        for id in changed {
            let Some(index) = plan.index_of(id) else {
                return false;
            };
            changed_indices.push(index);
        }
        if !self.reset_nodes(
            history,
            hints,
            plan,
            policy,
            presentation,
            key,
            changed_indices,
        ) {
            return false;
        }
        self.presentation_generation = key.presentation_generation;
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn reset_nodes(
        &mut self,
        history: &BlockHistory,
        hints: &RowHints,
        plan: &TranscriptScene,
        policy: &TranscriptDefaultViewPolicy,
        presentation: &TranscriptPresentationState,
        key: RowIndexKey,
        mut changed_indices: Vec<usize>,
    ) -> bool {
        changed_indices.sort_unstable();
        changed_indices.dedup();
        let mut dirty_from = None;
        for index in changed_indices {
            let Some(node_key) = plan.node_key(policy, history, presentation, index, key.base_key)
            else {
                return false;
            };
            let estimated_height = estimate_node_height(history, hints, plan, index, node_key);
            let Some(node) = self.nodes.get_mut(index) else {
                return false;
            };
            if Some(node.id) != plan.node_id(index) {
                return false;
            }
            node.key = node_key;
            node.estimated_height = estimated_height;
            node.exact_height = None;

            let next_index = index.saturating_add(1);
            if let Some(next) = self.nodes.get_mut(next_index) {
                next.estimated_height =
                    estimate_node_height(history, hints, plan, next_index, next.key);
                next.exact_height = None;
            }
            dirty_from = Some(dirty_from.map_or(index, |dirty: usize| dirty.min(index)));
        }
        if let Some(index) = dirty_from {
            self.mark_prefix_dirty_from(index);
        }
        true
    }

    fn is_exact_for(&self, plan: &TranscriptScene, key: RowIndexKey) -> bool {
        self.is_current(plan, key) && self.nodes.iter().all(|node| node.exact_height.is_some())
    }

    fn refresh_prefix_rows(&mut self) {
        let Some(start) = self.prefix_dirty_from else {
            return;
        };
        self.rebuild_prefix_rows_from(start);
    }

    fn prefix_row(&self, index: usize) -> RowIndex {
        self.prefix_rows.get(index).copied().unwrap_or(0)
    }

    fn total_rows(&self) -> RowIndex {
        self.prefix_rows.last().copied().unwrap_or(0)
    }

    /// The node holding `row` and the row's offset inside it. Measuring
    /// nodes moves rows, but not this anchor.
    fn node_anchor_at_row(&self, row: RowIndex) -> Option<(usize, RowIndex)> {
        let index = self.node_index_at_row(row)?;
        Some((index, row.saturating_sub(self.prefix_row(index))))
    }

    fn row_at_node_anchor(&self, (index, row_offset): (usize, RowIndex)) -> RowIndex {
        let rows = self
            .nodes
            .get(index)
            .map_or(1, |node| node.measured_or_estimated_height().max(1));
        self.prefix_row(index)
            .saturating_add(row_offset.min(rows.saturating_sub(1)))
    }

    fn scroll_anchor_at_row(&self, row: RowIndex) -> Option<ProjectionAnchor> {
        let index = self.node_index_before_or_at_row(row)?;
        let node = self.nodes.get(index)?;
        let first_row = self.prefix_row(index);
        let rows = node.measured_or_estimated_height().max(1);
        Some(ProjectionAnchor::Node {
            id: node.id,
            row_offset: row.saturating_sub(first_row).min(rows.saturating_sub(1)),
        })
    }

    fn row_for_node_anchor(&self, id: RenderNodeId, row_offset: RowIndex) -> Option<RowIndex> {
        let index = self.nodes.iter().position(|node| node.id == id)?;
        let node = self.nodes.get(index)?;
        let rows = node.measured_or_estimated_height().max(1);
        Some(
            self.prefix_row(index)
                .saturating_add(row_offset.min(rows.saturating_sub(1))),
        )
    }

    fn search_layout_hash(&self, projection_generation: u64) -> u64 {
        smelt_transcript::hash::hash_serializable(&(
            projection_generation,
            self.generation,
            self.renderer_generation,
            self.render_env_key,
            self.presentation_generation,
            self.width,
            self.nodes.len(),
            self.total_rows(),
        ))
    }

    fn start_index_for_row(&self, row: RowIndex) -> usize {
        let idx = self.prefix_rows.partition_point(|prefix| *prefix <= row);
        idx.saturating_sub(1).min(self.nodes.len())
    }

    fn node_index_at_row(&self, row: RowIndex) -> Option<usize> {
        if self.nodes.is_empty() || row >= self.total_rows() {
            return None;
        }
        Some(
            self.start_index_for_row(row)
                .min(self.nodes.len().saturating_sub(1)),
        )
    }

    fn block_index(&self, id: BlockId) -> Option<usize> {
        self.nodes
            .iter()
            .position(|node| node.id.as_block_id() == Some(id))
    }

    fn node_index(&self, id: RenderNodeId) -> Option<usize> {
        self.nodes.iter().position(|node| node.id == id)
    }

    fn node_index_before_or_at_row(&self, row: RowIndex) -> Option<usize> {
        if self.nodes.is_empty() {
            return None;
        }
        if row >= self.total_rows() {
            return Some(self.nodes.len().saturating_sub(1));
        }
        self.node_index_at_row(row)
    }

    fn end_index_for_row_end(&self, row_end: RowIndex) -> usize {
        self.prefix_rows
            .partition_point(|prefix| *prefix < row_end)
            .min(self.nodes.len())
    }

    fn node_range_for_rows(&self, rows: std::ops::Range<RowIndex>) -> std::ops::Range<usize> {
        if rows.start >= rows.end {
            return 0..0;
        }
        let first = self.start_index_for_row(rows.start);
        let end = self.end_index_for_row_end(rows.end).max(first);
        first..end
    }

    fn hydrate_from_cache(
        &mut self,
        history: &BlockHistory,
        plan: &TranscriptScene,
        policy: &TranscriptDefaultViewPolicy,
        presentation: &TranscriptPresentationState,
        entry: &DisplayRowIndexEntry,
        key: RowIndexKey,
    ) -> bool {
        if entry.renderer_generation != key.renderer_generation
            || entry.render_env_key != key.render_env_key
            || entry.width != key.width
        {
            return false;
        }
        if entry.nodes.len() != plan.len() {
            return false;
        }
        let mut nodes = Vec::with_capacity(entry.nodes.len());
        for (index, cached) in entry.nodes.iter().enumerate() {
            let Some(id) = plan.node_id(index) else {
                return false;
            };
            if cached.id != id {
                return false;
            }
            let Some(node_key) = plan.node_key(policy, history, presentation, index, key.base_key)
            else {
                return false;
            };
            if cached.key != node_key {
                return false;
            }
            nodes.push(TranscriptHeightNode {
                id,
                key: node_key,
                estimated_height: cached.exact_height,
                exact_height: Some(cached.exact_height),
            });
        }
        self.nodes = nodes;
        self.generation = plan.revision;
        self.renderer_generation = key.renderer_generation;
        self.render_env_key = key.render_env_key;
        self.presentation_generation = key.presentation_generation;
        self.width = key.width;
        self.rebuild_prefix_rows();
        true
    }

    fn cache_entry(&self) -> Option<DisplayRowIndexEntry> {
        if self.nodes.is_empty() || self.nodes.iter().any(|node| node.exact_height.is_none()) {
            return None;
        }
        Some(DisplayRowIndexEntry {
            width: self.width,
            renderer_generation: self.renderer_generation,
            render_env_key: self.render_env_key,
            nodes: self
                .nodes
                .iter()
                .map(|node| DisplayRowIndexNode {
                    id: node.id,
                    key: node.key,
                    exact_height: node.exact_height.unwrap_or(node.estimated_height),
                })
                .collect(),
        })
    }

    fn rebuild_prefix_rows(&mut self) {
        self.prefix_rows.clear();
        self.prefix_rows.reserve(
            self.nodes
                .len()
                .saturating_add(1)
                .saturating_add(TRANSCRIPT_APPEND_HEADROOM),
        );
        self.prefix_rows.push(0);
        let mut total: RowIndex = 0;
        for node in &self.nodes {
            total = total.saturating_add(node.exact_height.unwrap_or(node.estimated_height));
            self.prefix_rows.push(total);
        }
        self.prefix_dirty_from = None;
    }

    fn rebuild_prefix_rows_from(&mut self, start: usize) {
        if start == 0 || self.prefix_rows.len() <= start {
            self.rebuild_prefix_rows();
            return;
        }
        self.prefix_rows.truncate(start + 1);
        let mut total = self.prefix_rows[start];
        for node in self.nodes.iter().skip(start) {
            total = total.saturating_add(node.exact_height.unwrap_or(node.estimated_height));
            self.prefix_rows.push(total);
        }
        self.prefix_dirty_from = None;
    }

    fn mark_prefix_dirty_from(&mut self, index: usize) {
        self.prefix_dirty_from = Some(
            self.prefix_dirty_from
                .map_or(index, |existing| existing.min(index)),
        );
    }
}

impl TranscriptHeightIndex {
    fn retained_bytes(&self) -> usize {
        self.nodes
            .capacity()
            .saturating_mul(std::mem::size_of::<TranscriptHeightNode>())
            .saturating_add(
                self.prefix_rows
                    .capacity()
                    .saturating_mul(std::mem::size_of::<RowIndex>()),
            )
    }
}

impl MeasurementIndexStore {
    fn clear(&mut self) {
        self.active = TranscriptHeightIndex::default();
        self.entries.clear();
        self.retained_bytes = 0;
    }

    fn invalidate_nodes(&mut self, ids: &HashSet<RenderNodeId>, scene: &TranscriptScene) {
        let mut first_dirty = None;
        for id in ids {
            let Some(index) = scene.index_of(*id) else {
                continue;
            };
            let Some(node) = self
                .active
                .nodes
                .get_mut(index)
                .filter(|node| node.id == *id)
            else {
                continue;
            };
            node.exact_height = None;
            first_dirty = Some(first_dirty.map_or(index, |current: usize| current.min(index)));
        }
        if let Some(index) = first_dirty {
            self.active.mark_prefix_dirty_from(index);
        }

        // Every retained entry is a complete index for another width. A timed
        // node refresh invalidates that node at every width, so no entry remains
        // reusable. Clearing the bounded entry set avoids scanning every node.
        self.entries.clear();
        self.retained_bytes = 0;
    }

    fn set_budget(&mut self, budget: usize) {
        self.budget = budget;
        self.enforce_budget();
    }

    fn retained_bytes(&self) -> usize {
        self.retained_bytes
    }

    fn enforce_budget(&mut self) {
        while self.retained_bytes > self.budget && !self.entries.is_empty() {
            if let Some(entry) = self.entries.pop_front() {
                self.retained_bytes = self.retained_bytes.saturating_sub(entry.retained_bytes());
            }
        }
        smelt_perf::perf::record_value(
            "transcript:height_index_cache:retained_bytes",
            self.retained_bytes as u64,
        );
    }

    fn remember_active(&mut self) {
        if let Some(entry) = self.active.cache_entry() {
            self.retained_bytes =
                upsert_row_index_entry(&mut self.entries, entry, self.retained_bytes);
            self.enforce_budget();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProjectionAnchor {
    Node {
        id: RenderNodeId,
        row_offset: RowIndex,
    },
    RenderedBlockRow {
        id: BlockId,
        row_offset: RowIndex,
    },
}

impl ProjectionAnchor {
    fn rendered_block_row(id: BlockId, row_offset: RowIndex) -> Self {
        Self::RenderedBlockRow { id, row_offset }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct StableRowAnchor(ProjectionAnchor);

impl StableRowAnchor {
    pub fn block_id(self) -> Option<BlockId> {
        match self.0 {
            ProjectionAnchor::Node { id, .. } => id.as_block_id(),
            ProjectionAnchor::RenderedBlockRow { id, .. } => Some(id),
        }
    }
}

impl From<TranscriptRowAnchor> for StableRowAnchor {
    fn from(anchor: TranscriptRowAnchor) -> Self {
        Self(ProjectionAnchor::Node {
            id: anchor.id,
            row_offset: anchor.row_offset,
        })
    }
}

#[derive(Clone, Copy)]
struct ResolvedProjectionTarget {
    requested: ScrollTarget,
    anchor: Option<ProjectionAnchor>,
}

#[derive(Clone, Copy)]
struct LayoutEntry {
    id: BlockId,
    /// First absolute row of the block, after its leading gap.
    start: RowIndex,
    rows: RowIndex,
}

#[derive(Clone, Debug)]
pub struct TranscriptSearchLayout {
    pub generation: u64,
    pub entries: Vec<TranscriptSearchLayoutEntry>,
}

#[derive(Clone, Debug)]
pub struct TranscriptSearchLayoutEntry {
    pub block_ids: Vec<BlockId>,
    pub first_row: RowIndex,
    pub rows: RowIndex,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ProjectKey {
    generation: u64,
    width: u16,
    renderer_generation: u64,
    render_env_key: u64,
    presentation_generation: u64,
    row_generation: u64,
    mode: ProjectionMode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProjectionMode {
    Visible { viewport_rows: u16 },
}

#[derive(Clone, Copy)]
struct MaterializedProjection {
    key: ProjectKey,
    buf_id: BufId,
    changedtick: u64,
}

pub struct ProjectionPlan {
    key: ProjectKey,
    target: ResolvedProjectionTarget,
    scroll_top: RowIndex,
    total_rows: RowIndex,
    viewport_rows: u16,
    row_window: std::ops::Range<RowIndex>,
    node_range: std::ops::Range<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExactRowTapeHandle {
    key: ProjectKey,
    rows: MaterializedRows,
}

#[derive(Clone, Copy)]
pub struct ExactRowTapeState {
    pub rows: MaterializedRows,
    pub top_anchor: Option<StableRowAnchor>,
}

#[derive(Clone, Copy)]
pub struct ExactRowTapeProjection {
    key: ProjectKey,
    rows: MaterializedRows,
    top_anchor: Option<StableRowAnchor>,
}

impl ExactRowTapeProjection {
    pub fn rows(self) -> MaterializedRows {
        self.rows
    }

    pub fn top_anchor(self) -> Option<StableRowAnchor> {
        self.top_anchor
    }
}

struct ProjectionRequest {
    key: ProjectKey,
    target: ResolvedProjectionTarget,
    viewport_rows: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FoldAction {
    Toggle,
    Peek,
    Open,
    Close,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FoldActivation {
    AnyNodeRow,
    ExplicitTargetOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FoldAtRow {
    pub row: RowIndex,
    pub action: FoldAction,
    pub activation: FoldActivation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TranscriptNodeRow {
    pub id: RenderNodeId,
    pub index: usize,
    pub first_row: RowIndex,
    pub rows: RowIndex,
    pub row_offset: RowIndex,
    pub view_state: ViewState,
    pub explicit_fold_target: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TranscriptRowAnchor {
    pub id: RenderNodeId,
    pub row_offset: RowIndex,
}

/// A position in the text of a block that holds across widths: the
/// visible characters before it, then either the visible character it sits
/// on or the spaces it sits after. Wrapping moves and drops spaces and
/// chrome, never visible characters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockTextOffset {
    /// Visible (non-whitespace) selectable characters before the position.
    pub visible: usize,
    /// Where the position sits past those characters.
    pub at: TextOffsetBias,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextOffsetBias {
    /// On the next visible character, on the same row.
    OnVisible,
    /// After this many spaces that follow the last visible character on its
    /// row.
    AfterSpaces(usize),
}

/// A selectable character of a block, at its row and byte column.
#[derive(Clone, Copy)]
struct BlockTextChar {
    row: RowIndex,
    byte_col: usize,
    len: usize,
    visible: bool,
}

/// The selectable characters of the first `rows` rows of `buf`, in order.
fn block_text_chars(buf: &Buffer, rows: usize) -> Vec<BlockTextChar> {
    let mut chars = Vec::new();
    for row in 0..rows {
        let (line, ranges) = selectable_byte_ranges(buf, row);
        for range in ranges {
            let start = range.start;
            for (offset, ch) in smelt_buffer::text::slice(line, range).char_indices() {
                chars.push(BlockTextChar {
                    row: row as RowIndex,
                    byte_col: start + offset,
                    len: ch.len_utf8(),
                    visible: !ch.is_whitespace(),
                });
            }
        }
    }
    chars
}

fn block_text_offset_in(
    chars: &[BlockTextChar],
    position: smelt_edit::DocPosition,
) -> BlockTextOffset {
    let next =
        chars.partition_point(|ch| (ch.row, ch.byte_col) < (position.row, position.byte_col));
    let before = &chars[..next];
    let visible = before.iter().filter(|ch| ch.visible).count();
    let on_visible = chars
        .get(next)
        .is_some_and(|ch| ch.visible && ch.row == position.row);
    let at = if on_visible {
        TextOffsetBias::OnVisible
    } else {
        TextOffsetBias::AfterSpaces(before.iter().rev().take_while(|ch| !ch.visible).count())
    };
    BlockTextOffset { visible, at }
}

fn block_position_for_text_offset_in(
    chars: &[BlockTextChar],
    offset: BlockTextOffset,
) -> smelt_edit::DocPosition {
    let start = |ch: &BlockTextChar| smelt_edit::DocPosition {
        row: ch.row,
        byte_col: ch.byte_col,
    };
    let end = |ch: &BlockTextChar| smelt_edit::DocPosition {
        row: ch.row,
        byte_col: ch.byte_col + ch.len,
    };
    let mut visible = chars.iter().enumerate().filter(|(_, ch)| ch.visible);
    match offset.at {
        TextOffsetBias::OnVisible => visible
            .nth(offset.visible)
            .map(|(_, ch)| start(ch))
            .or_else(|| chars.last().map(end))
            .unwrap_or_default(),
        TextOffsetBias::AfterSpaces(spaces) => {
            let (from, position) = match offset.visible.checked_sub(1) {
                None => (0, chars.first().map(start).unwrap_or_default()),
                Some(last) => match visible.nth(last) {
                    Some((index, ch)) => (index + 1, end(ch)),
                    None => return chars.last().map(end).unwrap_or_default(),
                },
            };
            let row = position.row;
            chars[from..]
                .iter()
                .take_while(|ch| !ch.visible && ch.row == row)
                .take(spaces)
                .last()
                .map_or(position, end)
        }
    }
}

/// A row of a block node, by its block: `row` rows into the block's text,
/// or `rows_above_text` rows above it in the block's leading gap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockTextPosition {
    pub row: RowIndex,
    pub rows_above_text: RowIndex,
}

impl TranscriptNodeRow {
    pub fn can_activate(self, activation: FoldActivation) -> bool {
        match activation {
            FoldActivation::AnyNodeRow => true,
            FoldActivation::ExplicitTargetOnly => self.explicit_fold_target,
        }
    }
}

fn is_explicit_fold_target(view_state: ViewState, row_offset: RowIndex, rows: RowIndex) -> bool {
    match view_state {
        ViewState::Collapsed | ViewState::Peek => true,
        ViewState::TrimmedHead { .. } => row_offset.saturating_add(1) == rows,
        ViewState::TrimmedTail { .. } => row_offset == 0,
        ViewState::Expanded => false,
    }
}

fn layout_view_state(
    _id: RenderNodeId,
    _view_state: ViewState,
    _history: &BlockHistory,
) -> ViewState {
    ViewState::Expanded
}

impl ProjectionPlan {
    pub fn node_range(&self) -> std::ops::Range<usize> {
        self.node_range.clone()
    }

    pub fn total_rows(&self) -> RowIndex {
        self.total_rows
    }

    fn row_window(&self) -> std::ops::Range<RowIndex> {
        self.row_window.clone()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ScrollAnchor {
    ExactRow(RowIndex),
    StableRowDelta {
        row: RowIndex,
        anchor: Option<StableRowAnchor>,
        delta: isize,
    },
    Tail,
}

impl ScrollAnchor {
    fn as_scroll_top(self) -> RowIndex {
        match self {
            Self::ExactRow(row) => row,
            Self::StableRowDelta { row, delta, .. } => add_signed_row(row, delta),
            Self::Tail => RowIndex::MAX,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ScrollTarget {
    /// Materialize only the visible window around the anchor.
    Visible(ScrollAnchor),
}

impl ScrollTarget {
    pub fn visible_row(row: RowIndex) -> Self {
        Self::Visible(ScrollAnchor::ExactRow(row))
    }

    pub fn visible_stable_row_delta(
        row: RowIndex,
        anchor: Option<TranscriptRowAnchor>,
        delta: isize,
    ) -> Self {
        Self::visible_stable_anchor_delta(row, anchor.map(StableRowAnchor::from), delta)
    }

    pub fn visible_stable_anchor_delta(
        row: RowIndex,
        anchor: Option<StableRowAnchor>,
        delta: isize,
    ) -> Self {
        Self::Visible(ScrollAnchor::StableRowDelta { row, anchor, delta })
    }

    pub fn visible_tail() -> Self {
        Self::Visible(ScrollAnchor::Tail)
    }

    fn anchor(self) -> ScrollAnchor {
        match self {
            Self::Visible(anchor) => anchor,
        }
    }

    fn as_scroll_top(self) -> RowIndex {
        self.anchor().as_scroll_top()
    }

    fn mode(self, viewport_rows: u16) -> ProjectionMode {
        match self {
            Self::Visible(_) => ProjectionMode::Visible { viewport_rows },
        }
    }
}

struct ProjectRows<'a> {
    texts: &'a mut Vec<String>,
    text_cursor: usize,
    metadata: &'a mut RenderedRowMetadata,
    layout: &'a mut Vec<LayoutEntry>,
    row_identities: &'a mut Vec<ProjectedRowIdentity>,
}

impl ProjectRows<'_> {
    fn push_text(&mut self, text: &str) {
        if let Some(row) = self.texts.get_mut(self.text_cursor) {
            row.clear();
            row.push_str(text);
        } else {
            self.texts.push(text.to_string());
        }
        self.text_cursor = self.text_cursor.saturating_add(1);
    }

    fn text_len(&self) -> usize {
        self.text_cursor
    }

    fn finish_texts(&mut self) {
        self.texts.truncate(self.text_cursor);
    }
}

struct MaterializedTranscriptRange {
    row_base: RowIndex,
    total_rows: RowIndex,
    rebuild: RenderedBufferRebuild,
    layout: Vec<LayoutEntry>,
    row_identities: Vec<ProjectedRowIdentity>,
}

fn base_layout_key(width: u16) -> LayoutKey {
    LayoutKey {
        view_state: ViewState::Expanded,
        width,
        content_hash: 0,
        sidecar_hash: 0,
    }
}

fn estimate_text_rows_with_prefix(prefix: &str, text: &str, width: u16) -> RowIndex {
    let width = usize::from(width.max(1));
    let prefix_cells = if prefix.is_ascii() {
        prefix.len()
    } else {
        smelt_buffer::text::byte_to_cell(prefix, prefix.len())
    };
    let mut rows = 0;
    let mut first = true;
    for line in text.lines() {
        let mut cells = if line.is_ascii() {
            line.len()
        } else {
            smelt_buffer::text::byte_to_cell(line, line.len())
        };
        if first {
            cells = cells.saturating_add(prefix_cells);
            first = false;
        }
        rows += cells.max(1).div_ceil(width) as RowIndex;
    }
    rows.max(1)
}

fn estimate_content_rows(
    content: &smelt_transcript::transcript_content::TranscriptContent,
    width: u16,
) -> RowIndex {
    let content = content.read();
    if content.is_empty() {
        return 0;
    }
    let width = usize::from(width.max(1));
    let wrapped_rows = content.display_cells().max(1).div_ceil(width) as RowIndex;
    wrapped_rows.max(content.logical_line_count() as RowIndex)
}

fn estimate_block_text_rows(history: &BlockHistory, id: BlockId, width: u16) -> RowIndex {
    let tool_output = history
        .tool_state(id)
        .and_then(|state| state.output.as_ref())
        .map(|output| &output.content);
    if let Some(content) = tool_output {
        return estimate_content_rows(content, width);
    }
    match history.row_estimate_text(id) {
        Some(BlockText::Plain(text)) => estimate_text_rows(text, width),
        Some(BlockText::Content(content)) => estimate_content_rows(content, width),
        Some(BlockText::Prefixed { prefix, text }) => {
            estimate_text_rows_with_prefix(prefix, text, width)
        }
        Some(BlockText::Thinking {
            title,
            summary_titles,
            content,
        }) => {
            let content_rows = estimate_content_rows(content, width);
            let title_rows = if summary_titles.is_empty() {
                title.map_or(0, |title| estimate_text_rows(title, width))
            } else {
                summary_titles.iter().fold(0 as RowIndex, |rows, title| {
                    rows.saturating_add(estimate_text_rows(title, width))
                })
            };
            content_rows.saturating_add(title_rows).max(1)
        }
        Some(BlockText::Exec { command, output }) => {
            let command_rows = estimate_text_rows_with_prefix("$ ", command, width);
            command_rows.saturating_add(estimate_content_rows(output, width))
        }
        None => 1,
    }
}

/// Estimated rows of a node before it is measured. Persisted blocks use their
/// row hint or stored estimate, so a node estimates the same rows whether it is
/// loaded or only known to the store.
fn estimate_node_height(
    history: &BlockHistory,
    hints: &RowHints,
    plan: &TranscriptScene,
    index: usize,
    key: NodeLayoutKey,
) -> RowIndex {
    let stored_rows = |id: BlockId| hints.estimated_rows(id, key.width);
    let stored = match plan.node(index) {
        Some(RenderNode::Block { id, .. }) => stored_rows(*id),
        Some(RenderNode::Group(group)) => group.child_ids().map(stored_rows).sum(),
        None => None,
    };
    if let Some(rows) = stored {
        // Estimates count one separator row; the node's real gap replaces it.
        let rows = rows.saturating_sub(1);
        let gap = plan.rendered_node_gap(history, index, rows as usize) as RowIndex;
        return gap.saturating_add(rows).max(1);
    }
    let rows = match plan.node(index) {
        Some(RenderNode::Block { id, .. }) => estimate_block_text_rows(history, *id, key.width),
        Some(RenderNode::Group(group)) => group
            .child_ids()
            .map(|id| estimate_block_text_rows(history, id, key.width))
            .sum::<RowIndex>()
            .max(1),
        None => 1,
    };
    let rows = key.view_state.measured_height(rows as u64) as RowIndex;
    let gap = plan.rendered_node_gap(history, index, rows as usize) as RowIndex;
    gap.saturating_add(rows).max(1)
}

fn subtract_byte_range(ranges: &mut Vec<std::ops::Range<usize>>, remove: std::ops::Range<usize>) {
    if remove.start >= remove.end {
        return;
    }
    let mut out = Vec::with_capacity(ranges.len() + 1);
    for range in ranges.drain(..) {
        if remove.end <= range.start || remove.start >= range.end {
            out.push(range);
            continue;
        }
        if range.start < remove.start {
            out.push(range.start..remove.start);
        }
        if remove.end < range.end {
            out.push(remove.end..range.end);
        }
    }
    *ranges = out;
}

/// Row `row` of `buf` and the byte ranges of it that are selectable text.
fn selectable_byte_ranges(buf: &Buffer, row: usize) -> (&str, Vec<std::ops::Range<usize>>) {
    let Some(line) = buf.get_line(row) else {
        return ("", Vec::new());
    };
    let mut ranges: Vec<std::ops::Range<usize>> = std::iter::once(0..line.len()).collect();
    for span in buf
        .highlights_at(row)
        .into_iter()
        .filter(|span| !span.meta.selectable)
    {
        let start = smelt_buffer::text::cell_to_byte(line, span.col_start as usize);
        let end = smelt_buffer::text::cell_to_byte(line, span.col_end as usize);
        subtract_byte_range(&mut ranges, start..end);
    }
    (line, ranges)
}

fn upsert_row_index_entry(
    entries: &mut VecDeque<DisplayRowIndexEntry>,
    entry: DisplayRowIndexEntry,
    retained_bytes: usize,
) -> usize {
    let entry_bytes = entry.retained_bytes();
    if let Some(existing) = entries.iter_mut().find(|existing| {
        existing.width == entry.width
            && existing.renderer_generation == entry.renderer_generation
            && existing.render_env_key == entry.render_env_key
    }) {
        let old_bytes = existing.retained_bytes();
        *existing = entry;
        retained_bytes
            .saturating_sub(old_bytes)
            .saturating_add(entry_bytes)
    } else {
        entries.push_back(entry);
        retained_bytes.saturating_add(entry_bytes)
    }
}

#[allow(clippy::too_many_arguments)]
fn render_cached_layout_to_buffer(
    layout_cache: &LayoutCache,
    id: RenderNodeId,
    key: NodeLayoutKey,
    renderer_generation: u64,
    render_env_key: u64,
    theme: &Theme,
    history: &BlockHistory,
    inline_options: &InlineOptions,
) -> Option<(Buffer, usize)> {
    let layout = layout_cache.get(id, key, renderer_generation, render_env_key)?;
    #[cfg(any(test, feature = "harness"))]
    record_full_layout_buffer_render();
    let mut buf = Buffer::new(BufId(0), BufCreateOpts::default());
    let outcome = {
        let _perf = smelt_perf::perf::begin("transcript:layout_cache:render_full_to_buffer");
        render_block_into(
            &mut buf,
            layout,
            RenderCtx {
                width: key.width,
                view_state: layout_view_state(id, key.view_state, history),
                theme,
                history: Some(history),
                inline_options: inline_options.clone(),
            },
        )
    };
    Some((buf, outcome.line_count))
}

impl Default for TranscriptProjection {
    fn default() -> Self {
        Self::new()
    }
}

impl TranscriptProjection {
    pub fn new() -> Self {
        Self {
            transcript_scene: TranscriptScene::empty(),
            row_hints: RowHints::default(),
            default_view_policy: TranscriptDefaultViewPolicy::default(),
            presentation: TranscriptPresentationState::default(),
            layout_cache: LayoutCache::new(),
            pending_changed_blocks: HashSet::new(),
            active_width: 0,
            visible: VisibleProjectionState::default(),
            measurements: MeasurementIndexStore::default(),
            projection_generation: 0,
            renderer_generation: None,
            render_env_key: 0,
            inline_options: InlineOptions::default(),
            display_layout_budget: 12 * 1024 * 1024,
            full_rows_budget: 2 * 1024 * 1024,
            #[cfg(any(test, feature = "harness"))]
            counters: TranscriptProjectionCounters::default(),
        }
    }

    fn refresh_transcript_scene(
        &mut self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        history: &BlockHistory,
    ) {
        let policy = TranscriptDefaultViewPolicy::from_lua(lua);
        let policy_changed = policy != self.default_view_policy;
        if policy_changed {
            self.default_view_policy = policy;
            self.reset_layout_cache();
            self.measurements.clear();
            self.clear_visible_state();
            self.visible.full_rows = None;
            self.projection_generation = self.projection_generation.wrapping_add(1);
        }
        let group_generation = lua.transcript_group_generation();
        if policy_changed
            || self.transcript_scene.history_generation != history.generation()
            || self.transcript_scene.group_generation != group_generation
        {
            let groups: Vec<_> = lua
                .transcript_group_specs()
                .into_iter()
                .filter(|spec| self.default_view_policy.group_enabled(&spec.name))
                .collect();
            let refresh = self.transcript_scene.refresh_for_history_with_groups(
                history,
                &groups,
                group_generation,
            );
            if refresh.structure_changed {
                self.pending_changed_blocks.clear();
            } else {
                for (block_id, appends) in &refresh.appended_ranges {
                    let Some(index) = self.transcript_scene.index_for_block(*block_id) else {
                        continue;
                    };
                    let Some(render_id) = (match self.transcript_scene.node(index) {
                        Some(RenderNode::Block { id, .. }) if id == block_id => {
                            Some(RenderNodeId::Block(*block_id))
                        }
                        Some(RenderNode::Group(group)) => Some(RenderNodeId::Group(group.id)),
                        _ => None,
                    }) else {
                        continue;
                    };
                    for append in appends {
                        let Some(content) = history.content_by_id(append.content_id) else {
                            continue;
                        };
                        self.layout_cache.apply_content_append(
                            render_id,
                            content,
                            std::slice::from_ref(&append.byte_range),
                        );
                    }
                }
                self.pending_changed_blocks.extend(refresh.changed_blocks);
            }
            if refresh.prune_required {
                let scene = &self.transcript_scene;
                self.layout_cache.retain_nodes(|id| scene.contains_id(id));
                self.presentation.prune(|id| scene.contains_id(id));
            }
        }
    }

    pub fn inline_options(&self) -> &InlineOptions {
        &self.inline_options
    }

    fn reset_layout_cache(&mut self) {
        self.layout_cache = LayoutCache::new();
        self.layout_cache.set_budget(self.display_layout_budget);
    }

    pub fn set_memory_budget(&mut self, bytes: usize) {
        let auxiliary = bytes / 4;
        self.display_layout_budget = bytes.saturating_sub(auxiliary);
        self.layout_cache.set_budget(self.display_layout_budget);
        self.measurements.set_budget(auxiliary / 2);
        self.full_rows_budget = auxiliary.saturating_sub(auxiliary / 2);
        if self
            .visible
            .full_rows
            .as_ref()
            .is_some_and(|cached| cached_rows_retained_bytes(&cached.rows) > self.full_rows_budget)
        {
            self.visible.full_rows = None;
        }
    }

    pub fn memory_snapshot(&self) -> TranscriptRenderMemorySnapshot {
        let display = self.layout_cache.memory_snapshot();
        let height_index_bytes = self.measurements.active.retained_bytes();
        let height_index_cache_bytes = self.measurements.retained_bytes();
        let visible_rows_bytes = self
            .visible
            .block_layout
            .capacity()
            .saturating_mul(std::mem::size_of::<LayoutEntry>())
            .saturating_add(
                self.visible
                    .row_identities
                    .capacity()
                    .saturating_mul(std::mem::size_of::<ProjectedRowIdentity>()),
            );
        let full_rows_bytes = self
            .visible
            .full_rows
            .as_ref()
            .map_or(0, |cached| cached_rows_retained_bytes(&cached.rows));
        let retained_budgeted = display
            .layout_bytes
            .saturating_add(height_index_bytes)
            .saturating_add(height_index_cache_bytes)
            .saturating_add(visible_rows_bytes)
            .saturating_add(full_rows_bytes);
        let budget = self
            .display_layout_budget
            .saturating_add(self.measurements.budget)
            .saturating_add(self.full_rows_budget);
        TranscriptRenderMemorySnapshot {
            layout_bytes: display.layout_bytes,
            pinned_layout_bytes: display.pinned_layout_bytes,
            height_index_bytes,
            height_index_cache_bytes,
            visible_rows_bytes,
            full_rows_bytes,
            oversize_debt_bytes: retained_budgeted
                .saturating_sub(budget)
                .max(display.oversize_debt_bytes),
        }
    }

    /// Returns whether the options changed and the layout was reset.
    pub fn set_inline_options(&mut self, options: InlineOptions) -> bool {
        if self.inline_options == options {
            return false;
        }
        self.inline_options = options;
        self.reset_layout_cache();
        self.measurements.clear();
        self.clear_visible_state();
        self.visible.full_rows = None;
        self.projection_generation = self.projection_generation.wrapping_add(1);
        true
    }

    pub fn projection_generation(&self) -> u64 {
        self.projection_generation
    }

    /// Generation of the per-node view state.
    pub fn presentation_generation(&self) -> u64 {
        self.presentation.generation()
    }

    /// Blocks of the nodes whose view state changed after `generation`, or
    /// `None` when the changes are not known node by node.
    pub fn view_changed_blocks_since(&self, generation: u64) -> Option<Vec<BlockId>> {
        let mut blocks = Vec::new();
        for id in self.presentation.changed_since(generation)? {
            let index = self.transcript_scene.index_of(id)?;
            self.transcript_scene
                .push_block_ids_for_node(index, &mut blocks);
        }
        Some(blocks)
    }

    /// Borrow the scene's blocks rather than copying a list per measured node.
    /// Keep unmeasured nodes in order so the caller can trim window edges.
    pub fn node_heights(
        &self,
    ) -> (
        u16,
        impl DoubleEndedIterator<Item = (&RenderNode, Option<RowIndex>)>,
    ) {
        let active = &self.measurements.active;
        let scene = &self.transcript_scene;
        (
            active.width,
            active.nodes.iter().filter_map(move |node| {
                Some((scene.node(scene.index_of(node.id)?)?, node.exact_height))
            }),
        )
    }

    /// Estimate unmeasured persisted blocks at `width` with `rows`, and
    /// re-estimate the unmeasured nodes that already exist.
    pub fn set_row_hints(
        &mut self,
        history: &BlockHistory,
        width: u16,
        rows: HashMap<BlockId, RowIndex>,
    ) {
        self.row_hints = RowHints {
            width,
            rows,
            presentation_generation: self.presentation.generation(),
        };
        let index = &mut self.measurements.active;
        let mut first_changed = None;
        for (position, node) in index.nodes.iter_mut().enumerate() {
            if node.exact_height.is_some() {
                continue;
            }
            let Some(scene_index) = self.transcript_scene.index_of(node.id) else {
                continue;
            };
            let estimated = estimate_node_height(
                history,
                &self.row_hints,
                &self.transcript_scene,
                scene_index,
                node.key,
            );
            if estimated != node.estimated_height {
                node.estimated_height = estimated;
                first_changed.get_or_insert(position);
            }
        }
        if let Some(position) = first_changed {
            index.mark_prefix_dirty_from(position);
        }
    }

    /// Renderer generation and render environment key the active heights were measured with.
    pub fn measured_renderer(&self) -> (u64, u64) {
        let active = &self.measurements.active;
        (active.renderer_generation, active.render_env_key)
    }

    pub fn height_suffix_is_exact(&self, anchor: TranscriptRowAnchor) -> bool {
        self.measurements
            .active
            .node_index(anchor.id)
            .is_some_and(|index| {
                self.measurements.active.nodes[index..]
                    .iter()
                    .all(|node| node.exact_height.is_some())
            })
    }

    pub fn invalidate_renderer_if_changed(&mut self, generation: u64, render_env_key: u64) -> bool {
        if self.renderer_generation == Some(generation) && self.render_env_key == render_env_key {
            return false;
        }
        let initialized = self.renderer_generation.is_some();
        self.renderer_generation = Some(generation);
        self.render_env_key = render_env_key;
        if !initialized {
            return false;
        }
        self.reset_layout_cache();
        self.measurements.clear();
        self.clear_visible_state();
        self.visible.full_rows = None;
        self.projection_generation = self.projection_generation.wrapping_add(1);
        true
    }

    /// Snapshot of the visibly laid-out blocks: `(BlockId, first_row, rows)`.
    /// Used by Lua's `smelt.transcript.visible_blocks()` to map block indices
    /// back to display rows without forcing full transcript materialization.
    pub fn visible_block_layout(&self) -> impl Iterator<Item = (BlockId, RowIndex, RowIndex)> + '_ {
        self.visible
            .block_layout
            .iter()
            .map(|e| (e.id, e.start, e.rows))
    }

    pub fn next_refresh_at(&self) -> Option<std::time::Instant> {
        self.layout_cache.next_refresh_at()
    }

    fn expire_due_refreshes(&mut self, now: std::time::Instant) {
        let due = self.layout_cache.expire_due_refreshes(now);
        if due.is_empty() {
            return;
        }
        let due = due.into_iter().collect::<HashSet<_>>();
        self.measurements
            .invalidate_nodes(&due, &self.transcript_scene);
        self.clear_visible_state();
        self.visible.full_rows = None;
        self.projection_generation = self.projection_generation.wrapping_add(1);
    }

    #[cfg(any(test, feature = "harness"))]
    pub fn layout_cache_len(&self) -> usize {
        self.layout_cache.len()
    }

    #[cfg(any(test, feature = "harness"))]
    pub fn counters(&self) -> TranscriptProjectionCounters {
        self.counters
    }

    #[cfg(any(test, feature = "harness"))]
    pub fn reset_counters(&mut self) {
        self.counters = TranscriptProjectionCounters::default();
    }

    fn record_compiled(&mut self, compiled: usize) {
        if compiled > 0 {
            self.projection_generation = self.projection_generation.wrapping_add(1);
        }
        #[cfg(any(test, feature = "harness"))]
        {
            self.counters.layout_cache += compiled;
        }
        let _ = compiled;
    }

    /// Recompiles a measured node whose layout the render cache evicted,
    /// keeping its measured key so row coordinates stay valid. The node stays
    /// pinned until the caller restores the returned pins after rendering it.
    fn recompile_evicted_node(
        &mut self,
        env: TranscriptRenderEnv<'_>,
        history: &BlockHistory,
        index: usize,
    ) -> Option<HashSet<RenderNodeId>> {
        let row = self.measurements.active.nodes.get(index)?;
        let (id, key) = (row.id, row.key);
        if self
            .layout_cache
            .has_layout(id, key, env.renderer_generation, env.render_env_key)
        {
            return None;
        }
        let node = self.transcript_scene.node(index)?;
        let caller_pins = self.layout_cache.pinned_nodes();
        self.layout_cache
            .set_pinned_nodes(caller_pins.iter().copied().chain([id]));
        let compiled = self.layout_cache.ensure_nodes(
            env,
            history,
            &self.default_view_policy,
            [(index, node, key)],
        );
        self.record_compiled(compiled);
        Some(caller_pins)
    }

    fn refresh_measurement_node_key(&mut self, history: &BlockHistory, index: usize) {
        let Some(node_key) = self.transcript_scene.node_key(
            &self.default_view_policy,
            history,
            &self.presentation,
            index,
            base_layout_key(self.measurements.active.width),
        ) else {
            return;
        };
        let Some(node) = self.measurements.active.nodes.get_mut(index) else {
            return;
        };
        if node.key == node_key {
            return;
        }
        node.key = node_key;
        node.estimated_height = estimate_node_height(
            history,
            &self.row_hints,
            &self.transcript_scene,
            index,
            node_key,
        );
        node.exact_height = None;
        self.measurements.active.mark_prefix_dirty_from(index);
    }

    fn pin_display_node_range(&mut self, range: std::ops::Range<usize>) {
        let ids = range.filter_map(|index| self.transcript_scene.node(index).map(RenderNode::id));
        self.layout_cache.set_pinned_nodes(ids);
    }

    fn ensure_node_indices(
        &mut self,
        env: TranscriptRenderEnv<'_>,
        history: &BlockHistory,
        indices: impl Iterator<Item = usize> + Clone,
    ) {
        for index in indices.clone() {
            self.refresh_measurement_node_key(history, index);
        }
        self.measurements.active.refresh_prefix_rows();
        let nodes = indices.filter_map(|index| {
            let row = self.measurements.active.nodes.get(index)?;
            let node = self.transcript_scene.node(index)?;
            Some((index, node, row.key))
        });
        let compiled =
            self.layout_cache
                .ensure_nodes(env, history, &self.default_view_policy, nodes);
        self.record_compiled(compiled);
    }

    fn clear_visible_state(&mut self) {
        self.visible.materialized = None;
        self.visible.block_layout.clear();
        self.visible.row_base = 0;
        self.visible.row_identities.clear();
        self.visible.total_rows = 0;
    }

    pub fn invalidate_source_sequence(&mut self) {
        self.transcript_scene = TranscriptScene::empty();
        self.measurements.clear();
        self.clear_visible_state();
        self.visible.full_rows = None;
        self.projection_generation = self.projection_generation.wrapping_add(1);
    }

    fn invalidate_presentation_projection(&mut self) {
        match self.view_changed_blocks_since(self.row_hints.presentation_generation) {
            Some(blocks) => {
                for block in blocks {
                    self.row_hints.rows.remove(&block);
                }
            }
            None => self.row_hints.rows.clear(),
        }
        self.row_hints.presentation_generation = self.presentation.generation();
        self.clear_visible_state();
        self.visible.full_rows = None;
        self.projection_generation = self.projection_generation.wrapping_add(1);
    }

    fn clear_width_dependent_state(&mut self) {
        self.measurements.remember_active();
        self.clear_visible_state();
        self.visible.full_rows = None;
        self.projection_generation = self.projection_generation.wrapping_add(1);
    }

    fn gc_if_stale(
        &mut self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        history: &BlockHistory,
        width: u16,
    ) {
        self.refresh_transcript_scene(lua, history);
        if width != self.active_width {
            // Width changes invalidate row indexes and materialized rows, but
            // display layouts are width-independent and stay reusable.
            self.active_width = width;
            self.clear_width_dependent_state();
        }
    }

    /// Clear rendered visible state so the next projection repaints with the current theme.
    /// Display layouts and exact measurements are theme-independent.
    pub fn invalidate_theme(&mut self) {
        self.clear_visible_state();
    }

    fn target_has_projection(&self, key: ProjectKey, buf: &Buffer) -> bool {
        self.visible.materialized.is_some_and(|m| {
            m.key == key && m.buf_id == buf.id() && m.changedtick == buf.changedtick()
        })
    }

    fn last_project_key(&self) -> Option<ProjectKey> {
        self.visible.materialized.map(|m| m.key)
    }

    fn mark_projected_into(&mut self, key: ProjectKey, buf: &Buffer) {
        self.visible.materialized = Some(MaterializedProjection {
            key,
            buf_id: buf.id(),
            changedtick: buf.changedtick(),
        });
    }

    fn try_hydrate_row_index(
        active: &mut TranscriptHeightIndex,
        entries: &VecDeque<DisplayRowIndexEntry>,
        history: &BlockHistory,
        plan: &TranscriptScene,
        policy: &TranscriptDefaultViewPolicy,
        presentation: &TranscriptPresentationState,
        key: RowIndexKey,
    ) -> bool {
        if active.is_current(plan, key) {
            return true;
        }
        let Some(entry) = entries.iter().find(|entry| {
            entry.width == key.width
                && entry.renderer_generation == key.renderer_generation
                && entry.render_env_key == key.render_env_key
        }) else {
            smelt_perf::perf::record_value("transcript:row_index_cache:miss", 1);
            return false;
        };
        let hydrated = active.hydrate_from_cache(history, plan, policy, presentation, entry, key);
        smelt_perf::perf::record_value(
            if hydrated {
                "transcript:row_index_cache:hydrated"
            } else {
                "transcript:row_index_cache:hydrate_reject"
            },
            1,
        );
        hydrated
    }

    /// Brings the scene and estimated row index up to date at `width`,
    /// without measuring nodes.
    pub fn prepare_row_index(
        &mut self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        history: &mut BlockHistory,
        width: u16,
    ) {
        let env = TranscriptRenderEnv::with_inline_options(lua, self.inline_options.clone());
        self.prepare_row_index_with_env(env, history, width);
    }

    pub fn rebuild_row_index(
        &mut self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        history: &mut BlockHistory,
        width: u16,
    ) {
        let env = TranscriptRenderEnv::with_inline_options(lua, self.inline_options.clone());
        self.rebuild_row_index_with_env(env, history, width);
    }

    fn prepare_row_index_with_env(
        &mut self,
        env: TranscriptRenderEnv<'_>,
        history: &mut BlockHistory,
        width: u16,
    ) -> RowIndexKey {
        let _perf = smelt_perf::perf::begin("transcript:prepare_row_index");
        smelt_perf::perf::record_value(
            "transcript:prepare_row_index:blocks",
            history.window().len() as u64,
        );
        smelt_perf::perf::record_value(
            "transcript:prepare_row_index:generation",
            history.generation(),
        );
        let renderer_generation = env.renderer_generation;
        let render_env_key = env.render_env_key;
        self.invalidate_renderer_if_changed(renderer_generation, render_env_key);
        self.gc_if_stale(env.lua, history, width);
        self.expire_due_refreshes(env.refresh_now);
        let row_key = RowIndexKey::new(
            width,
            renderer_generation,
            render_env_key,
            self.presentation.generation(),
        );
        if self.update_active_index(history, row_key) {
            self.measurements.active.refresh_prefix_rows();
        }
        row_key
    }

    /// Updates the active height index for `row_key`, patching changed nodes
    /// when possible. Returns whether the existing index was reused.
    fn update_active_index(&mut self, history: &BlockHistory, row_key: RowIndexKey) -> bool {
        let plan = &self.transcript_scene;
        let active = &mut self.measurements.active;
        let presentation_current = active.apply_presentation_changes(
            history,
            &self.row_hints,
            plan,
            &self.default_view_policy,
            &self.presentation,
            row_key,
        );
        let changed_blocks = std::mem::take(&mut self.pending_changed_blocks);
        let patched_index = presentation_current
            && !changed_blocks.is_empty()
            && active.apply_changed_blocks(
                history,
                &self.row_hints,
                plan,
                &self.default_view_policy,
                &self.presentation,
                row_key,
                &changed_blocks,
            );
        let hydrated_index = !patched_index
            && Self::try_hydrate_row_index(
                active,
                &self.measurements.entries,
                history,
                plan,
                &self.default_view_policy,
                &self.presentation,
                row_key,
            );
        let reused_index = patched_index
            || hydrated_index
            || active.try_reuse_or_extend(
                history,
                &self.row_hints,
                plan,
                &self.default_view_policy,
                &self.presentation,
                row_key,
            );
        smelt_perf::perf::record_value(
            "transcript:prepare_row_index:reused_index",
            u64::from(reused_index),
        );
        if !reused_index {
            let _perf = smelt_perf::perf::begin("transcript:prepare_row_index:rebuild_index");
            active.rebuild_if_stale(
                history,
                &self.row_hints,
                plan,
                &self.default_view_policy,
                &self.presentation,
                row_key,
            );
        }
        reused_index
    }

    fn collect_missing_node_indices(&self, indices: impl IntoIterator<Item = usize>) -> Vec<usize> {
        indices
            .into_iter()
            .filter(|&index| {
                self.measurements
                    .active
                    .nodes
                    .get(index)
                    .is_some_and(|node| node.exact_height.is_none())
            })
            .collect()
    }

    fn missing_node_indices(&self) -> Vec<usize> {
        let _perf = smelt_perf::perf::begin("transcript:row_index:collect_missing");
        self.collect_missing_node_indices(0..self.measurements.active.nodes.len())
    }

    fn measure_node_indices(
        &mut self,
        history: &BlockHistory,
        renderer_generation: u64,
        render_env_key: u64,
        indices: Vec<usize>,
    ) -> bool {
        if indices.is_empty() {
            return false;
        }
        smelt_perf::perf::record_value(
            "transcript:row_index:exactify_missing",
            indices.len() as u64,
        );
        let mut changed = false;
        for index in indices {
            changed |= self.measure_cached_layout_height(
                history,
                index,
                renderer_generation,
                render_env_key,
            );
        }
        if changed {
            self.measurements.active.refresh_prefix_rows();
        }
        changed
    }

    fn exactify_node_indices(
        &mut self,
        env: TranscriptRenderEnv<'_>,
        history: &BlockHistory,
        indices: impl IntoIterator<Item = usize>,
    ) -> bool {
        let renderer_generation = env.renderer_generation;
        let render_env_key = env.render_env_key;
        let missing = self.collect_missing_node_indices(indices);
        if missing.is_empty() {
            return false;
        }
        self.ensure_node_indices(env, history, missing.iter().copied());
        self.measure_node_indices(history, renderer_generation, render_env_key, missing)
    }

    fn exactify_node_range(
        &mut self,
        env: TranscriptRenderEnv<'_>,
        history: &BlockHistory,
        range: std::ops::Range<usize>,
    ) -> bool {
        let end = range.end.min(self.measurements.active.nodes.len());
        if range.start >= end {
            return false;
        }
        self.exactify_node_indices(env, history, range.start..end)
    }

    fn ensure_projectable_node_range(
        &mut self,
        env: TranscriptRenderEnv<'_>,
        history: &BlockHistory,
        range: std::ops::Range<usize>,
    ) -> bool {
        let end = range.end.min(self.measurements.active.nodes.len());
        if range.start >= end {
            return false;
        }
        let indices = range.start..end;
        let renderer_generation = env.renderer_generation;
        let render_env_key = env.render_env_key;
        self.ensure_node_indices(env, history, indices.clone());
        let missing = self.collect_missing_node_indices(indices);
        self.measure_node_indices(history, renderer_generation, render_env_key, missing)
    }

    fn exactify_stable_row_delta_path(
        &mut self,
        env: TranscriptRenderEnv<'_>,
        history: &BlockHistory,
        anchor: ProjectionAnchor,
        delta: isize,
    ) {
        let anchor_index = match anchor {
            ProjectionAnchor::Node { id, .. } => self.measurements.active.node_index(id),
            ProjectionAnchor::RenderedBlockRow { id, .. } => {
                self.measurements.active.block_index(id)
            }
        };
        let Some(anchor_index) = anchor_index else {
            return;
        };
        let distance = delta.unsigned_abs();
        let range = if delta < 0 {
            anchor_index.saturating_sub(distance)..anchor_index.saturating_add(1)
        } else {
            anchor_index
                ..anchor_index
                    .saturating_add(distance)
                    .saturating_add(1)
                    .min(self.measurements.active.nodes.len())
        };
        let _ = self.exactify_node_range(env, history, range);
    }

    fn exactify_row_range(
        &mut self,
        env: TranscriptRenderEnv<'_>,
        history: &BlockHistory,
        rows: std::ops::Range<RowIndex>,
    ) -> (std::ops::Range<usize>, bool) {
        if rows.start >= rows.end {
            return (0..0, false);
        }
        let mut changed_any = false;
        let mut node_range = self.measurements.active.node_range_for_rows(rows.clone());
        let pass_budget = self.measurements.active.nodes.len().saturating_add(1);
        for _ in 0..pass_budget {
            let changed = self.exactify_node_range(env.clone(), history, node_range.clone());
            changed_any |= changed;
            let total_rows = self.measurements.active.total_rows();
            let end = rows.end.min(total_rows);
            let refined = if rows.start < end {
                self.measurements
                    .active
                    .node_range_for_rows(rows.start..end)
            } else {
                0..0
            };
            if !changed && refined == node_range {
                return (refined, changed_any);
            }
            node_range = refined;
        }
        smelt_perf::perf::record_value("transcript:row_index:exactify_budget_exhausted", 1);
        (node_range, changed_any)
    }

    fn rebuild_row_index_with_env(
        &mut self,
        env: TranscriptRenderEnv<'_>,
        history: &mut BlockHistory,
        width: u16,
    ) {
        let _perf = smelt_perf::perf::begin("transcript:rebuild_row_index");
        let row_key = self.prepare_row_index_with_env(env.clone(), history, width);
        if self
            .measurements
            .active
            .is_exact_for(&self.transcript_scene, row_key)
        {
            self.measurements.remember_active();
            return;
        }

        let missing = self.missing_node_indices();
        self.layout_cache.set_pinned_nodes(
            missing
                .iter()
                .filter_map(|index| self.transcript_scene.node(*index).map(RenderNode::id)),
        );
        smelt_perf::perf::record_value(
            "transcript:rebuild_row_index:missing",
            missing.len() as u64,
        );
        if let (Some(first), Some(last)) = (missing.first(), missing.last()) {
            smelt_perf::perf::record_value(
                "transcript:rebuild_row_index:missing:first_index",
                *first as u64,
            );
            smelt_perf::perf::record_value(
                "transcript:rebuild_row_index:missing:last_index",
                *last as u64,
            );
        }
        self.exactify_node_indices(env, history, missing);
        self.measurements.remember_active();
    }

    fn measure_cached_layout_height(
        &mut self,
        history: &BlockHistory,
        index: usize,
        renderer_generation: u64,
        render_env_key: u64,
    ) -> bool {
        let Some(node) = self.measurements.active.nodes.get(index) else {
            return false;
        };
        if node.exact_height.is_some() {
            return true;
        }
        let id = node.id;
        let key = node.key;
        let Some(rows) = self.layout_cache.measure_height(
            id,
            key,
            renderer_generation,
            render_env_key,
            MeasureCtx {
                width: key.width,
                view_state: layout_view_state(id, key.view_state, history),
                inline_options: self.inline_options.clone(),
            },
        ) else {
            return false;
        };
        let rows = rows as RowIndex;
        let gap = self
            .transcript_scene
            .rendered_node_gap(history, index, rows as usize) as RowIndex;
        self.set_exact_height(index, gap.saturating_add(rows));
        true
    }

    fn set_exact_height(&mut self, index: usize, rows: RowIndex) {
        let measured = self.measurements.active.set_exact_height(index, rows);
        if measured {
            self.projection_generation = self.projection_generation.wrapping_add(1);
        }
        #[cfg(any(test, feature = "harness"))]
        if measured {
            self.counters.exact_height_measured_blocks += 1;
        }
    }

    fn exact_block_layout(&self, history: &BlockHistory) -> Vec<LayoutEntry> {
        let mut layout = Vec::with_capacity(self.measurements.active.nodes.len());
        let mut running_total: RowIndex = 0;
        for (i, measured_node) in self.measurements.active.nodes.iter().enumerate() {
            debug_assert!(
                measured_node.exact_height.is_some(),
                "exact block layout requested before height measurement"
            );
            let Some(exact_height) = measured_node.exact_height else {
                continue;
            };
            let gap = (self
                .transcript_scene
                .rendered_node_gap(history, i, exact_height as usize)
                as RowIndex)
                .min(exact_height);
            running_total = running_total.saturating_add(gap);
            let start = running_total;
            let rows = exact_height.saturating_sub(gap);
            match self.transcript_scene.node(i) {
                Some(RenderNode::Block { id, .. }) => layout.push(LayoutEntry {
                    id: *id,
                    start,
                    rows,
                }),
                Some(RenderNode::Group(group)) => {
                    layout.extend(group.child_ids().map(|id| LayoutEntry { id, start, rows }));
                }
                None => {}
            }
            running_total = running_total.saturating_add(rows);
        }
        layout
    }

    fn search_layout(&self, generation: u64, history: &BlockHistory) -> TranscriptSearchLayout {
        let indices = 0..self.measurements.active.nodes.len();
        self.search_layout_for_node_indices(generation, history, indices)
    }

    fn search_layout_for_node_indices(
        &self,
        generation: u64,
        history: &BlockHistory,
        indices: impl IntoIterator<Item = usize>,
    ) -> TranscriptSearchLayout {
        let mut entries = Vec::new();
        for i in indices {
            let Some(measured_node) = self.measurements.active.nodes.get(i) else {
                continue;
            };
            let height = measured_node.measured_or_estimated_height();
            let gap = (self
                .transcript_scene
                .rendered_node_gap(history, i, height as usize) as RowIndex)
                .min(height);
            let first_row = self.measurements.active.prefix_row(i).saturating_add(gap);
            let rows = height.saturating_sub(gap);
            let mut block_ids = Vec::new();
            self.transcript_scene
                .push_block_ids_for_node(i, &mut block_ids);
            if !block_ids.is_empty() {
                entries.push(TranscriptSearchLayoutEntry {
                    block_ids,
                    first_row,
                    rows,
                });
            }
        }
        TranscriptSearchLayout {
            generation,
            entries,
        }
    }

    pub fn prepare_layout(
        &mut self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        history: &mut BlockHistory,
        width: u16,
    ) {
        let env = TranscriptRenderEnv::with_inline_options(lua, self.inline_options.clone());
        self.prepare_row_index_with_env(env, history, width);
    }

    pub fn estimated_total_rows(
        &mut self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        history: &mut BlockHistory,
        width: u16,
    ) -> RowIndex {
        self.prepare_layout(lua, history, width);
        self.measurements.active.total_rows()
    }

    #[cfg(any(test, feature = "harness"))]
    pub fn exact_total_rows(
        &mut self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        history: &mut BlockHistory,
        width: u16,
    ) -> RowIndex {
        self.rebuild_row_index(lua, history, width);
        self.measurements.active.total_rows()
    }

    pub fn node_at_row(
        &mut self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        history: &mut BlockHistory,
        width: u16,
        row: RowIndex,
    ) -> Option<TranscriptNodeRow> {
        let env = TranscriptRenderEnv::with_inline_options(lua, self.inline_options.clone());
        self.prepare_row_index_with_env(env.clone(), history, width);
        self.exactify_row_range(env.clone(), history, row..row.saturating_add(1));
        self.node_at_prepared_row(history, row)
    }

    fn node_at_prepared_row(
        &self,
        history: &BlockHistory,
        row: RowIndex,
    ) -> Option<TranscriptNodeRow> {
        let index = self.measurements.active.node_index_at_row(row)?;
        self.node_at_prepared_index(history, index, row)
    }

    fn node_at_prepared_index(
        &self,
        history: &BlockHistory,
        index: usize,
        row: RowIndex,
    ) -> Option<TranscriptNodeRow> {
        let node = self.measurements.active.nodes.get(index)?;
        let first_row = self.measurements.active.prefix_row(index);
        let rows = node.exact_height.unwrap_or(node.estimated_height);
        let row_offset = row.saturating_sub(first_row).min(rows.saturating_sub(1));
        let view_state = self.presentation.effective_view_state(
            &self.default_view_policy,
            &self.transcript_scene,
            history,
            index,
        )?;
        let explicit_fold_target = is_explicit_fold_target(view_state, row_offset, rows);
        Some(TranscriptNodeRow {
            id: node.id,
            index,
            first_row,
            rows,
            row_offset,
            view_state,
            explicit_fold_target,
        })
    }

    pub fn fold_node_at_row(
        &mut self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        history: &mut BlockHistory,
        width: u16,
        request: FoldAtRow,
    ) -> bool {
        let Some(node) = self.node_at_row(lua, history, width, request.row) else {
            return false;
        };
        if !node.can_activate(request.activation) {
            return false;
        }
        self.fold_node(history, node.id, request.action)
    }

    pub fn fold_node(
        &mut self,
        history: &BlockHistory,
        id: RenderNodeId,
        action: FoldAction,
    ) -> bool {
        let changed = match action {
            FoldAction::Toggle => self.presentation.toggle(
                &self.default_view_policy,
                &self.transcript_scene,
                history,
                id,
            ),
            FoldAction::Open => self.presentation.set(
                &self.default_view_policy,
                &self.transcript_scene,
                history,
                id,
                ViewState::Expanded,
            ),
            FoldAction::Peek => self.presentation.set(
                &self.default_view_policy,
                &self.transcript_scene,
                history,
                id,
                ViewState::Peek,
            ),
            FoldAction::Close => self.presentation.set(
                &self.default_view_policy,
                &self.transcript_scene,
                history,
                id,
                ViewState::Collapsed,
            ),
        };
        if changed {
            self.invalidate_presentation_projection();
        }
        changed
    }

    pub fn fold_all(&mut self, history: &BlockHistory, action: FoldAction) -> bool {
        let view_state = match action {
            FoldAction::Open => ViewState::Expanded,
            FoldAction::Peek => ViewState::Peek,
            FoldAction::Close => ViewState::Collapsed,
            FoldAction::Toggle => return false,
        };
        let changed = self.presentation.set_all(
            &self.default_view_policy,
            &self.transcript_scene,
            history,
            view_state,
        );
        if changed {
            self.invalidate_presentation_projection();
        }
        changed
    }

    pub fn fold_block_kind(
        &mut self,
        history: &BlockHistory,
        kind: &str,
        action: FoldAction,
    ) -> bool {
        let targets: Vec<_> = self
            .transcript_scene
            .nodes
            .iter()
            .enumerate()
            .filter_map(|(index, node)| match node {
                RenderNode::Block { id, .. } => history
                    .block_kind(*id)
                    .filter(|block_kind| *block_kind == kind)
                    .map(|_| (index, RenderNodeId::Block(*id))),
                RenderNode::Group(_) => None,
            })
            .collect();
        if targets.is_empty() {
            return false;
        }
        let view_state = match action {
            FoldAction::Open => ViewState::Expanded,
            FoldAction::Peek => ViewState::Peek,
            FoldAction::Close => ViewState::Collapsed,
            FoldAction::Toggle => {
                let any_folded = targets.iter().any(|(index, _)| {
                    !matches!(
                        self.presentation.effective_view_state(
                            &self.default_view_policy,
                            &self.transcript_scene,
                            history,
                            *index,
                        ),
                        Some(ViewState::Expanded)
                    )
                });
                if any_folded {
                    ViewState::Expanded
                } else {
                    ViewState::Collapsed
                }
            }
        };
        let mut changed = false;
        for (_, id) in targets {
            changed |= self.presentation.set(
                &self.default_view_policy,
                &self.transcript_scene,
                history,
                id,
                view_state,
            );
        }
        if changed {
            self.invalidate_presentation_projection();
        }
        changed
    }

    pub fn node_metadata_at_row(
        &mut self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        history: &mut BlockHistory,
        width: u16,
        row: RowIndex,
    ) -> Option<TranscriptNodeRow> {
        self.node_at_row(lua, history, width, row)
    }

    pub fn row_anchor_at_row(
        &mut self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        history: &mut BlockHistory,
        width: u16,
        row: RowIndex,
    ) -> Option<TranscriptRowAnchor> {
        self.node_at_row(lua, history, width, row)
            .map(|node| TranscriptRowAnchor {
                id: node.id,
                row_offset: node.row_offset,
            })
    }

    pub fn materialized_row_anchor(&self, row: RowIndex) -> Option<TranscriptRowAnchor> {
        let identity = row
            .checked_sub(self.visible.row_base)
            .and_then(|local| usize::try_from(local).ok())
            .and_then(|local| self.visible.row_identities.get(local))?;
        identity.node_anchor()
    }

    /// The materialized row that shows node row `anchor`. Unlike
    /// [`Self::row_for_anchor`], it counts the rows the projection placed, so
    /// it agrees with the projected scroll after estimates above it change.
    pub fn materialized_row_for_anchor(&self, anchor: TranscriptRowAnchor) -> Option<RowIndex> {
        self.visible
            .row_identities
            .iter()
            .position(|identity| identity.node_anchor() == Some(anchor))
            .map(|local| self.visible.row_base.saturating_add(local as RowIndex))
    }

    /// The first materialized row and the node anchor of each materialized
    /// row, `None` for rows inside a partially rendered block.
    pub fn materialized_row_anchors(&self) -> (RowIndex, Vec<Option<TranscriptRowAnchor>>) {
        (
            self.visible.row_base,
            self.visible
                .row_identities
                .iter()
                .map(ProjectedRowIdentity::node_anchor)
                .collect(),
        )
    }

    fn stable_materialized_row_anchor(&self, row: RowIndex) -> Option<StableRowAnchor> {
        row.checked_sub(self.visible.row_base)
            .and_then(|local| usize::try_from(local).ok())
            .and_then(|local| self.visible.row_identities.get(local))
            .map(|identity| StableRowAnchor(identity.content.unwrap_or(identity.exact)))
    }

    pub fn representative_block_id_for_node_index(&self, index: usize) -> Option<BlockId> {
        self.transcript_scene
            .representative_block_id_for_node(index)
    }

    pub fn representative_block_id_for_row_anchor(
        &self,
        anchor: TranscriptRowAnchor,
    ) -> Option<BlockId> {
        let index = self.measurements.active.node_index(anchor.id)?;
        self.transcript_scene
            .representative_block_id_for_node(index)
    }

    pub fn row_for_anchor(
        &mut self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        history: &mut BlockHistory,
        width: u16,
        anchor: TranscriptRowAnchor,
    ) -> Option<RowIndex> {
        self.prepare_layout(lua, history, width);
        self.measurements
            .active
            .row_for_node_anchor(anchor.id, anchor.row_offset)
    }

    pub fn stable_anchor_is_present(
        &mut self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        history: &mut BlockHistory,
        width: u16,
        anchor: StableRowAnchor,
    ) -> bool {
        self.prepare_layout(lua, history, width);
        match anchor.0 {
            ProjectionAnchor::Node { id, .. } => self.measurements.active.node_index(id).is_some(),
            ProjectionAnchor::RenderedBlockRow { id, .. } => {
                self.measurements.active.block_index(id).is_some()
            }
        }
    }

    pub fn row_anchor_for_block(
        &mut self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        history: &mut BlockHistory,
        width: u16,
        block_id: BlockId,
        row_offset: RowIndex,
    ) -> Option<TranscriptRowAnchor> {
        self.exact_block_row_target(lua, history, width, block_id, row_offset)
            .map(|(anchor, _)| anchor)
    }

    pub fn row_anchor_for_block_node_row(
        &mut self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        history: &mut BlockHistory,
        width: u16,
        block_id: BlockId,
        row_offset: RowIndex,
    ) -> Option<TranscriptRowAnchor> {
        self.prepare_layout(lua, history, width);
        let index = self.transcript_scene.index_for_block(block_id)?;
        let id = self.transcript_scene.node(index)?.id();
        Some(TranscriptRowAnchor { id, row_offset })
    }

    /// Where block-node row `anchor` sits in its block: the text row, and
    /// the rows above the text when the row is in the block's leading gap.
    pub fn block_text_position_for_anchor(
        &self,
        history: &BlockHistory,
        anchor: TranscriptRowAnchor,
    ) -> Option<BlockTextPosition> {
        anchor.id.as_block_id()?;
        let gap = self
            .measurements
            .active
            .node_index(anchor.id)
            .and_then(|index| {
                let height = self
                    .measurements
                    .active
                    .nodes
                    .get(index)?
                    .measured_or_estimated_height();
                Some(
                    (self
                        .transcript_scene
                        .rendered_node_gap(history, index, height as usize)
                        as RowIndex)
                        .min(height),
                )
            })
            .unwrap_or(0);
        Some(BlockTextPosition {
            row: anchor.row_offset.saturating_sub(gap),
            rows_above_text: gap.saturating_sub(anchor.row_offset),
        })
    }

    /// The anchor and row `row_offset` rows into the text of `block_id`,
    /// below its leading gap.
    pub fn exact_block_row_target(
        &mut self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        history: &mut BlockHistory,
        width: u16,
        block_id: BlockId,
        row_offset: RowIndex,
    ) -> Option<(TranscriptRowAnchor, RowIndex)> {
        self.exact_row_target(lua, history, width, block_id, |gap, height| {
            let block_rows = height.saturating_sub(gap);
            gap.saturating_add(row_offset.min(block_rows.saturating_sub(1)))
        })
    }

    /// The anchor of the row `node_row_offset` rows into the node of
    /// `block_id`, counting its leading gap.
    pub fn row_anchor_for_block_node_row_exact(
        &mut self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        history: &mut BlockHistory,
        width: u16,
        block_id: BlockId,
        node_row_offset: RowIndex,
    ) -> Option<TranscriptRowAnchor> {
        self.exact_row_target(lua, history, width, block_id, |_, height| {
            node_row_offset.min(height.saturating_sub(1))
        })
        .map(|(anchor, _)| anchor)
    }

    /// Measures the node of `block_id` exactly and targets the node row that
    /// `node_row` picks from its gap and height.
    fn exact_row_target(
        &mut self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        history: &mut BlockHistory,
        width: u16,
        block_id: BlockId,
        node_row: impl FnOnce(RowIndex, RowIndex) -> RowIndex,
    ) -> Option<(TranscriptRowAnchor, RowIndex)> {
        let env = TranscriptRenderEnv::with_inline_options(lua, self.inline_options.clone());
        self.prepare_row_index_with_env(env.clone(), history, width);
        let index = self.transcript_scene.index_for_block(block_id)?;
        self.pin_display_node_range(index..index.saturating_add(1));
        let _ = self.exactify_node_range(env, history, index..index.saturating_add(1));
        self.measurements.remember_active();

        let target = (|| {
            let node = self.measurements.active.nodes.get(index)?;
            let exact_height = node.exact_height?;
            let gap =
                (self
                    .transcript_scene
                    .rendered_node_gap(history, index, exact_height as usize)
                    as RowIndex)
                    .min(exact_height);
            let node_row_offset = node_row(gap, exact_height);
            let target_row = self
                .measurements
                .active
                .prefix_row(index)
                .saturating_add(node_row_offset);
            Some((
                TranscriptRowAnchor {
                    id: node.id,
                    row_offset: node_row_offset,
                },
                target_row,
            ))
        })();
        self.layout_cache.set_pinned_nodes(std::iter::empty());
        target
    }

    /// Text position of row `row_offset` inside `block_id`, while the active
    /// layout is still at `width`.
    pub fn block_row_position(
        &self,
        history: &BlockHistory,
        width: u16,
        block_id: BlockId,
        row_offset: RowIndex,
    ) -> Option<BlockRowPosition> {
        if self.active_width != width {
            return None;
        }
        let (block_buf, rendered_rows) = self.render_block_text(history, block_id)?;
        Some(row_position::row_position(
            &block_buf,
            rendered_rows,
            row_offset,
        ))
    }

    /// The text offset of `position`, a row of the text of `block_id` and a
    /// byte column, while the active layout is still at `width`.
    pub fn block_text_offset(
        &self,
        history: &BlockHistory,
        width: u16,
        block_id: BlockId,
        position: smelt_edit::DocPosition,
    ) -> Option<BlockTextOffset> {
        if self.active_width != width {
            return None;
        }
        let (block_buf, rendered_rows) = self.render_block_text(history, block_id)?;
        Some(block_text_offset_in(
            &block_text_chars(&block_buf, rendered_rows),
            position,
        ))
    }

    /// The row of the text of `block_id` at `width`, and the byte column,
    /// that hold text offset `offset`.
    pub fn block_position_for_text_offset(
        &mut self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        history: &mut BlockHistory,
        width: u16,
        block_id: BlockId,
        offset: BlockTextOffset,
    ) -> Option<smelt_edit::DocPosition> {
        self.with_exact_block_text(lua, history, width, block_id, |buf, rows| {
            block_position_for_text_offset_in(&block_text_chars(buf, rows), offset)
        })
    }

    /// Row inside `block_id` at `width` that holds `position`.
    pub fn block_row_for_position(
        &mut self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        history: &mut BlockHistory,
        width: u16,
        block_id: BlockId,
        position: BlockRowPosition,
    ) -> Option<RowIndex> {
        self.with_exact_block_text(lua, history, width, block_id, |buf, rows| {
            row_position::position_row(buf, rows, position)
        })
    }

    /// Where the selectable text of `block_id` at `width` starts: a row inside
    /// the block, past any padding or header chrome that opens it, and a byte
    /// column.
    pub fn block_text_start(
        &mut self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        history: &mut BlockHistory,
        width: u16,
        block_id: BlockId,
    ) -> Option<smelt_edit::DocPosition> {
        self.with_exact_block_text(lua, history, width, block_id, |buf, rows| {
            (0..rows)
                .find_map(|row| {
                    let (line, ranges) = selectable_byte_ranges(buf, row);
                    ranges.into_iter().find_map(|range| {
                        let text = smelt_buffer::text::slice(line, range.clone());
                        let lead = text.len() - text.trim_start().len();
                        (lead < text.len()).then_some(smelt_edit::DocPosition {
                            row: row as RowIndex,
                            byte_col: range.start + lead,
                        })
                    })
                })
                .unwrap_or_default()
        })
    }

    /// Measures `block_id` exactly at `width` and reads its rendered text.
    fn with_exact_block_text<R>(
        &mut self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        history: &mut BlockHistory,
        width: u16,
        block_id: BlockId,
        read: impl FnOnce(&Buffer, usize) -> R,
    ) -> Option<R> {
        let env = TranscriptRenderEnv::with_inline_options(lua, self.inline_options.clone());
        self.prepare_row_index_with_env(env.clone(), history, width);
        let index = self.transcript_scene.index_for_block(block_id)?;
        self.pin_display_node_range(index..index.saturating_add(1));
        let _ = self.exactify_node_range(env, history, index..index.saturating_add(1));
        self.measurements.remember_active();
        let result = self
            .render_block_text(history, block_id)
            .map(|(buf, rows)| read(&buf, rows));
        self.layout_cache.set_pinned_nodes(std::iter::empty());
        result
    }

    /// Renders a block's cached layout for text measurement. Display offsets
    /// count selectable text, which styling never changes, so no theme applies.
    fn render_block_text(
        &self,
        history: &BlockHistory,
        block_id: BlockId,
    ) -> Option<(Buffer, usize)> {
        let node = self
            .measurements
            .active
            .nodes
            .get(self.measurements.active.block_index(block_id)?)
            .filter(|node| node.id == RenderNodeId::Block(block_id))?;
        render_cached_layout_to_buffer(
            &self.layout_cache,
            node.id,
            node.key,
            self.measurements.active.renderer_generation,
            self.measurements.active.render_env_key,
            &Theme::default(),
            history,
            &self.inline_options,
        )
    }

    fn target_anchor(&self, scroll_target: ScrollTarget) -> Option<ProjectionAnchor> {
        match scroll_target {
            ScrollTarget::Visible(ScrollAnchor::StableRowDelta { row, anchor, .. }) => anchor
                .map(|anchor| anchor.0)
                .or_else(|| self.exact_row_anchor_for(row)),
            ScrollTarget::Visible(ScrollAnchor::ExactRow(_) | ScrollAnchor::Tail) => None,
        }
    }

    fn exact_row_anchor_for(&self, row: RowIndex) -> Option<ProjectionAnchor> {
        row.checked_sub(self.visible.row_base)
            .and_then(|local| usize::try_from(local).ok())
            .and_then(|local| self.visible.row_identities.get(local))
            .map(|identity| identity.exact)
            .or_else(|| self.measurements.active.scroll_anchor_at_row(row))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn plan_projection(
        &mut self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        history: &mut BlockHistory,
        width: u16,
        scroll_target: ScrollTarget,
        viewport_rows: u16,
    ) -> ProjectionPlan {
        let _perf = smelt_perf::perf::begin("transcript:plan_projection");
        let viewport_rows = viewport_rows.max(1);
        let env = TranscriptRenderEnv::with_inline_options(lua, self.inline_options.clone());
        let anchor = self.target_anchor(scroll_target);
        self.prepare_row_index_with_env(env.clone(), history, width);
        let key = self.project_key(
            width,
            env.renderer_generation,
            env.render_env_key,
            scroll_target,
            viewport_rows,
        );
        self.plan_projection_progressive(
            env,
            history,
            ProjectionRequest {
                key,
                target: ResolvedProjectionTarget {
                    requested: scroll_target,
                    anchor,
                },
                viewport_rows,
            },
        )
    }

    fn project_key(
        &self,
        width: u16,
        renderer_generation: u64,
        render_env_key: u64,
        scroll_target: ScrollTarget,
        viewport_rows: u16,
    ) -> ProjectKey {
        ProjectKey {
            generation: self.transcript_scene.revision,
            width,
            renderer_generation,
            render_env_key,
            presentation_generation: self.presentation.generation(),
            row_generation: self.projection_generation,
            mode: scroll_target.mode(viewport_rows),
        }
    }

    fn plan_projection_progressive(
        &mut self,
        env: TranscriptRenderEnv<'_>,
        history: &BlockHistory,
        mut request: ProjectionRequest,
    ) -> ProjectionPlan {
        if let (Some(anchor), ScrollTarget::Visible(ScrollAnchor::StableRowDelta { delta, .. })) =
            (request.target.anchor, request.target.requested)
        {
            self.exactify_stable_row_delta_path(env.clone(), history, anchor, delta);
        }
        if let Some(ProjectionAnchor::RenderedBlockRow { id, .. }) = request.target.anchor {
            if let Some(index) = self.measurements.active.block_index(id) {
                let _ =
                    self.exactify_node_range(env.clone(), history, index..index.saturating_add(1));
            }
        }
        let mut plan = self.plan_projection_from_prepared(history, &request);
        let pass_budget = self.measurements.active.nodes.len().saturating_add(1);
        for _ in 0..pass_budget {
            #[cfg(any(test, feature = "harness"))]
            {
                self.counters.projection_planning_passes =
                    self.counters.projection_planning_passes.saturating_add(1);
            }
            self.pin_display_node_range(plan.node_range());
            let changed = self.ensure_projectable_node_range(
                env.clone(),
                history,
                self.overscan_node_range(&plan),
            );
            request.key = self.project_key(
                request.key.width,
                env.renderer_generation,
                env.render_env_key,
                request.target.requested,
                request.viewport_rows,
            );
            let refined = self.plan_projection_from_prepared(history, &request);
            if !changed
                && refined.node_range == plan.node_range
                && refined.scroll_top == plan.scroll_top
            {
                return refined;
            }
            plan = refined;
        }
        smelt_perf::perf::record_value("transcript:projection:planning_budget_exhausted", 1);
        plan
    }

    /// `plan`'s nodes and those within one viewport above and below its
    /// rows. Measuring them with the viewport keeps row positions stable while
    /// commands read rows near the cursor between frames.
    fn overscan_node_range(&self, plan: &ProjectionPlan) -> std::ops::Range<usize> {
        let viewport = RowIndex::from(plan.viewport_rows);
        let rows = plan.row_window();
        let around = self.measurements.active.node_range_for_rows(
            rows.start.saturating_sub(viewport)..rows.end.saturating_add(viewport),
        );
        let planned = plan.node_range();
        around.start.min(planned.start)..around.end.max(planned.end)
    }

    fn scroll_top_for_anchor(
        &self,
        history: &BlockHistory,
        anchor: ProjectionAnchor,
    ) -> Option<RowIndex> {
        match anchor {
            ProjectionAnchor::Node { id, row_offset } => {
                self.measurements.active.row_for_node_anchor(id, row_offset)
            }
            ProjectionAnchor::RenderedBlockRow { id, row_offset } => {
                let index = self.measurements.active.block_index(id)?;
                let node = self.measurements.active.nodes.get(index)?;
                let exact_height = node.exact_height?;
                let gap =
                    (self
                        .transcript_scene
                        .rendered_node_gap(history, index, exact_height as usize)
                        as RowIndex)
                        .min(exact_height);
                let block_rows = exact_height.saturating_sub(gap);
                Some(
                    self.measurements
                        .active
                        .prefix_row(index)
                        .saturating_add(gap)
                        .saturating_add(row_offset.min(block_rows.saturating_sub(1))),
                )
            }
        }
    }

    fn plan_projection_from_prepared(
        &self,
        history: &BlockHistory,
        request: &ProjectionRequest,
    ) -> ProjectionPlan {
        let total_rows = self.measurements.active.total_rows();
        let requested_scroll_top = request
            .target
            .anchor
            .and_then(|anchor| self.scroll_top_for_anchor(history, anchor))
            .map(|row| match request.target.requested.anchor() {
                ScrollAnchor::StableRowDelta { delta, .. } => add_signed_row(row, delta),
                ScrollAnchor::ExactRow(_) | ScrollAnchor::Tail => row,
            })
            .unwrap_or_else(|| request.target.requested.as_scroll_top());
        let scroll_top = clamp_scroll(requested_scroll_top, total_rows, request.viewport_rows);
        let visible_rows = request.viewport_rows.max(1) as RowIndex;
        let viewport_end = scroll_top.saturating_add(visible_rows).min(total_rows);
        // Exact row heights make the visible window precise; keep half a viewport
        // preloaded so nearby scrolls can reuse the materialized buffer.
        let preload_rows = visible_rows / 2;
        let row_window = match request.target.requested {
            ScrollTarget::Visible(
                ScrollAnchor::ExactRow(_) | ScrollAnchor::StableRowDelta { .. },
            ) => {
                let start = scroll_top.saturating_sub(preload_rows);
                let end = viewport_end.saturating_add(preload_rows).min(total_rows);
                start..end
            }
            ScrollTarget::Visible(ScrollAnchor::Tail) => {
                let start = scroll_top.saturating_sub(preload_rows);
                start..total_rows
            }
        };
        let node_range = self
            .measurements
            .active
            .node_range_for_rows(row_window.clone());
        ProjectionPlan {
            key: request.key,
            target: request.target,
            scroll_top,
            total_rows,
            viewport_rows: request.viewport_rows,
            row_window,
            node_range,
        }
    }

    pub fn exact_row_tape_handle(&self, rows: MaterializedRows) -> Option<ExactRowTapeHandle> {
        let key = self.last_project_key()?;
        let materialized_rows = self.visible.row_identities.len() as RowIndex;
        if rows.row_base != self.visible.row_base
            || rows.total_rows != self.visible.total_rows
            || rows.materialized_rows != materialized_rows
        {
            return None;
        }
        Some(ExactRowTapeHandle { key, rows })
    }

    fn resolve_exact_row_tape(
        &self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        history: &BlockHistory,
        handle: ExactRowTapeHandle,
        width: u16,
        viewport_rows: u16,
    ) -> Option<ExactRowTapeState> {
        let viewport_rows = viewport_rows.max(1);
        let key = self.last_project_key()?;
        let env = TranscriptRenderEnv::with_inline_options(lua, self.inline_options.clone());
        let materialized_rows = self.visible.row_identities.len() as RowIndex;
        if key != handle.key
            || key.generation != self.transcript_scene.revision
            || key.width != width
            || key.renderer_generation != env.renderer_generation
            || key.render_env_key != env.render_env_key
            || key.presentation_generation != self.presentation.generation()
            || key.row_generation != self.projection_generation
            || key.mode != (ProjectionMode::Visible { viewport_rows })
            || self.transcript_scene.history_generation != history.generation()
            || self.transcript_scene.group_generation != lua.transcript_group_generation()
            || handle.rows.row_base != self.visible.row_base
            || handle.rows.total_rows != self.visible.total_rows
            || handle.rows.materialized_rows != materialized_rows
        {
            return None;
        }
        Some(ExactRowTapeState {
            rows: handle.rows,
            top_anchor: self.stable_materialized_row_anchor(handle.rows.clamped_scroll),
        })
    }

    pub fn exact_row_tape_state(
        &self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        history: &BlockHistory,
        handle: ExactRowTapeHandle,
        width: u16,
        viewport_rows: u16,
    ) -> Option<ExactRowTapeState> {
        self.resolve_exact_row_tape(lua, history, handle, width, viewport_rows)
    }

    pub fn retarget_exact_row_tape(
        &self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        history: &BlockHistory,
        handle: ExactRowTapeHandle,
        width: u16,
        viewport_rows: u16,
        scroll_top: RowIndex,
    ) -> Option<ExactRowTapeHandle> {
        let mut state = self.resolve_exact_row_tape(lua, history, handle, width, viewport_rows)?;
        if !state.rows.covers_viewport(scroll_top, viewport_rows) {
            return None;
        }
        state.rows.clamped_scroll = scroll_top;
        Some(ExactRowTapeHandle {
            key: handle.key,
            rows: state.rows,
        })
    }

    pub fn exact_row_tape_matches_buffer(&self, handle: ExactRowTapeHandle, buf: &Buffer) -> bool {
        self.target_has_projection(handle.key, buf)
    }

    pub fn plan_exact_row_tape_scroll(
        &self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        history: &BlockHistory,
        handle: ExactRowTapeHandle,
        width: u16,
        delta: isize,
        viewport_rows: u16,
    ) -> Option<ExactRowTapeProjection> {
        let viewport_rows = viewport_rows.max(1);
        let state = self.resolve_exact_row_tape(lua, history, handle, width, viewport_rows)?;
        let current_scroll = state.rows.clamped_scroll;
        let target = add_signed_row(current_scroll, delta);
        let delta_rows = RowIndex::try_from(delta.unsigned_abs()).ok()?;
        if current_scroll.abs_diff(target) != delta_rows {
            return None;
        }
        let max_scroll = self
            .visible
            .total_rows
            .saturating_sub(RowIndex::from(viewport_rows));
        if target > max_scroll {
            return None;
        }
        let target = clamp_scroll(target, self.visible.total_rows, viewport_rows);
        let materialized_rows = self.visible.row_identities.len() as RowIndex;
        let materialized_end = self.visible.row_base.saturating_add(materialized_rows);
        let viewport_end = target.saturating_add(RowIndex::from(viewport_rows));
        if target < self.visible.row_base || viewport_end > materialized_end {
            return None;
        }

        Some(ExactRowTapeProjection {
            key: handle.key,
            rows: MaterializedRows {
                clamped_scroll: target,
                row_base: self.visible.row_base,
                total_rows: self.visible.total_rows,
                materialized_rows,
            },
            top_anchor: self.stable_materialized_row_anchor(target),
        })
    }

    pub fn apply_exact_row_tape_scroll(
        &self,
        buf: &Buffer,
        plan: ExactRowTapeProjection,
    ) -> Option<MaterializedRows> {
        self.target_has_projection(plan.key, buf)
            .then_some(plan.rows)
    }

    /// Render a bounded row window into `buf`.
    #[cfg(any(test, feature = "harness"))]
    #[allow(clippy::too_many_arguments)]
    pub fn project(
        &mut self,
        buf: &mut Buffer,
        history: &mut BlockHistory,
        width: u16,
        theme: &Theme,
        scroll_target: ScrollTarget,
        viewport_rows: u16,
    ) -> MaterializedRows {
        let lua = smelt_core::lua::runtime::LuaRuntime::new();
        let plan = self.plan_projection(&lua, history, width, scroll_target, viewport_rows);
        self.project_planned(&lua, buf, history, theme, plan)
    }

    pub fn project_planned(
        &mut self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        buf: &mut Buffer,
        history: &mut BlockHistory,
        theme: &Theme,
        plan: ProjectionPlan,
    ) -> MaterializedRows {
        let _perf = smelt_perf::perf::begin("transcript:project_planned");
        let mut plan = plan;
        let current_env =
            TranscriptRenderEnv::with_inline_options(lua, self.inline_options.clone());
        if self.transcript_scene.history_generation != history.generation()
            || self.transcript_scene.group_generation != lua.transcript_group_generation()
            || self.transcript_scene.revision != plan.key.generation
            || current_env.renderer_generation != plan.key.renderer_generation
            || current_env.render_env_key != plan.key.render_env_key
            || self.presentation.generation() != plan.key.presentation_generation
            || self.projection_generation != plan.key.row_generation
        {
            self.prepare_row_index_with_env(current_env.clone(), history, plan.key.width);
            let key = self.project_key(
                plan.key.width,
                current_env.renderer_generation,
                current_env.render_env_key,
                plan.target.requested,
                plan.viewport_rows,
            );
            plan = self.plan_projection_progressive(
                current_env.clone(),
                history,
                ProjectionRequest {
                    key,
                    target: plan.target,
                    viewport_rows: plan.viewport_rows,
                },
            );
        }

        let row = plan.scroll_top;
        if let Some(out) = self.reuse_visible_projection_for_row(
            buf,
            plan.key,
            row,
            plan.viewport_rows,
            plan.total_rows,
        ) {
            return out;
        }

        match plan.target.requested {
            ScrollTarget::Visible(_) => {
                let out = self.project_visible_range(lua, buf, history, theme, &plan);
                debug_assert_materialized_viewport(out, plan.viewport_rows);
                out
            }
        }
    }

    fn reuse_visible_projection_for_row(
        &self,
        buf: &Buffer,
        key: ProjectKey,
        row: RowIndex,
        viewport_rows: u16,
        planned_total_rows: RowIndex,
    ) -> Option<MaterializedRows> {
        let prev = self.last_project_key()?;
        if prev.generation != key.generation
            || prev.width != key.width
            || prev.renderer_generation != key.renderer_generation
            || prev.render_env_key != key.render_env_key
            || prev.presentation_generation != key.presentation_generation
            || prev.row_generation != key.row_generation
            || prev.mode != key.mode
        {
            return None;
        }

        if !self.target_has_projection(prev, buf) {
            return None;
        }

        if self.visible.total_rows != planned_total_rows {
            return None;
        }

        let viewport_rows = viewport_rows.max(1);
        let total_rows = self.visible.total_rows;
        let clamped_scroll = clamp_scroll(row, total_rows, viewport_rows);
        let materialized_rows = self.visible.row_identities.len() as RowIndex;
        let materialized_end = self.visible.row_base.saturating_add(materialized_rows);
        let viewport_end = clamped_scroll
            .saturating_add(RowIndex::from(viewport_rows))
            .min(total_rows);
        if clamped_scroll >= self.visible.row_base && viewport_end <= materialized_end {
            return Some(MaterializedRows {
                clamped_scroll,
                row_base: self.visible.row_base,
                total_rows,
                materialized_rows,
            });
        }
        None
    }

    fn project_visible_range(
        &mut self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        buf: &mut Buffer,
        history: &mut BlockHistory,
        theme: &Theme,
        plan: &ProjectionPlan,
    ) -> MaterializedRows {
        let _perf = smelt_perf::perf::begin("transcript:project_visible_range");
        smelt_perf::perf::record_value(
            "transcript:project_visible_range:blocks",
            plan.node_range.len() as u64,
        );
        let rebuild = buf.begin_rendered_lines_rebuild();
        let layout = std::mem::take(&mut self.visible.block_layout);
        let row_identities = std::mem::take(&mut self.visible.row_identities);
        let materialized = self.collect_nodes_range(
            TranscriptRenderEnv::with_renderer(
                lua,
                plan.key.renderer_generation,
                plan.key.render_env_key,
            ),
            history,
            theme,
            plan.node_range(),
            Some(plan.row_window()),
            rebuild,
            layout,
            row_identities,
        );
        let row_base = materialized.row_base;
        let total_rows = materialized.total_rows;
        let materialized_rows = materialized.rebuild.lines.len() as RowIndex;
        {
            let _perf = smelt_perf::perf::begin("transcript:project_visible_range:buffer_install");
            buf.finish_rendered_lines_rebuild(materialized.rebuild);
        }
        self.visible.block_layout = materialized.layout;
        self.visible.row_identities = materialized.row_identities;
        self.visible.row_base = row_base;
        self.visible.total_rows = total_rows;
        self.mark_projected_into(plan.key, buf);
        debug_assert!(total_rows >= row_base);
        debug_assert!(row_base.saturating_add(materialized_rows) <= total_rows);
        let clamped_scroll = clamp_scroll(plan.scroll_top, total_rows, plan.viewport_rows);
        MaterializedRows {
            clamped_scroll,
            row_base,
            total_rows,
            materialized_rows,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_nodes_range(
        &mut self,
        env: TranscriptRenderEnv<'_>,
        history: &BlockHistory,
        theme: &Theme,
        node_range: std::ops::Range<usize>,
        row_clip: Option<std::ops::Range<RowIndex>>,
        mut rebuild: RenderedBufferRebuild,
        mut layout: Vec<LayoutEntry>,
        mut row_identities: Vec<ProjectedRowIdentity>,
    ) -> MaterializedTranscriptRange {
        let _perf = smelt_perf::perf::begin("transcript:collect_nodes_range");
        let start = node_range.start.min(self.measurements.active.nodes.len());
        let end = node_range.end.min(self.measurements.active.nodes.len());
        smelt_perf::perf::record_value(
            "transcript:collect_nodes_range:blocks",
            end.saturating_sub(start) as u64,
        );
        #[cfg(any(test, feature = "harness"))]
        {
            let count = end.saturating_sub(start);
            self.counters.range_materialized_blocks += count;
            self.counters.max_range_materialized_blocks =
                self.counters.max_range_materialized_blocks.max(count);
        }
        let row_base = row_clip
            .as_ref()
            .map(|range| range.start)
            .unwrap_or_else(|| self.measurements.active.prefix_row(start));
        layout.clear();
        layout.reserve(end.saturating_sub(start));
        row_identities.clear();
        {
            let mut rows = ProjectRows {
                texts: &mut rebuild.lines,
                text_cursor: 0,
                metadata: &mut rebuild.metadata,
                layout: &mut layout,
                row_identities: &mut row_identities,
            };

            let block_indices = start..end;
            let _ = self.exactify_node_indices(env.clone(), history, block_indices.clone());
            for block_index in block_indices {
                let id = self.measurements.active.nodes[block_index].id;
                let key = self.measurements.active.nodes[block_index].key;
                let caller_pins = self.recompile_evicted_node(env.clone(), history, block_index);
                self.append_projected_node(
                    history,
                    theme,
                    block_index,
                    id,
                    key,
                    row_clip.as_ref(),
                    &mut rows,
                );
                if let Some(pins) = caller_pins {
                    self.layout_cache.set_pinned_nodes(pins);
                }
            }
            rows.finish_texts();
        }

        debug_assert_eq!(rebuild.lines.len(), row_identities.len());
        smelt_perf::perf::record_value(
            "transcript:collect_nodes_range:rows",
            rebuild.lines.len() as u64,
        );
        #[cfg(any(test, feature = "harness"))]
        {
            let count = rebuild.lines.len();
            self.counters.range_materialized_rows += count;
            self.counters.max_range_materialized_rows =
                self.counters.max_range_materialized_rows.max(count);
        }
        self.measurements.active.refresh_prefix_rows();
        MaterializedTranscriptRange {
            row_base,
            total_rows: self.measurements.active.total_rows(),
            rebuild,
            layout,
            row_identities,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn append_projected_node(
        &mut self,
        history: &BlockHistory,
        theme: &Theme,
        block_index: usize,
        id: RenderNodeId,
        key: NodeLayoutKey,
        row_clip: Option<&std::ops::Range<RowIndex>>,
        rows: &mut ProjectRows<'_>,
    ) {
        let renderer_generation = self.measurements.active.renderer_generation;
        let render_env_key = self.measurements.active.render_env_key;
        let node_start = self.measurements.active.prefix_row(block_index);
        let exact_rows = self
            .measurements
            .active
            .nodes
            .get(block_index)
            .and_then(|node| node.exact_height);
        debug_assert!(
            exact_rows.is_some(),
            "projected node was not measured before rendering"
        );
        let Some(full_rows) = exact_rows else {
            smelt_perf::perf::record_value("transcript:projected_node:missing_measurement", 1);
            return;
        };
        let gap = self
            .transcript_scene
            .rendered_node_gap(history, block_index, full_rows as usize)
            as RowIndex;
        self.set_exact_height(block_index, full_rows);

        let node_end = node_start.saturating_add(full_rows);
        let clip_start = row_clip
            .map_or(node_start, |range| range.start)
            .max(node_start);
        let clip_end = row_clip.map_or(node_end, |range| range.end).min(node_end);
        if clip_start >= clip_end {
            return;
        }

        let gap_end = node_start.saturating_add(gap).min(node_end);
        let gap_start = clip_start.max(node_start);
        let gap_clip_end = clip_end.min(gap_end);
        for row in gap_start..gap_clip_end {
            rows.push_text("");
            rows.metadata
                .push_default_decoration(rows.text_len().saturating_sub(1));
            rows.row_identities.push(ProjectedRowIdentity {
                exact: ProjectionAnchor::Node {
                    id,
                    row_offset: row.saturating_sub(node_start),
                },
                content: None,
            });
        }

        let block_id = id.as_block_id();
        let block_start = gap_end;
        let block_rows = full_rows.saturating_sub(gap);
        let block_end = block_start.saturating_add(block_rows);
        let visible_start = clip_start.max(block_start);
        let visible_end = clip_end.min(block_end);
        if visible_start < visible_end {
            let local_row_start = visible_start.saturating_sub(block_start);
            let local_row_count = visible_end.saturating_sub(visible_start);
            let inline_options = self.inline_options.clone();
            let rendered = self.layout_cache.with_rendered_range(
                id,
                key,
                renderer_generation,
                render_env_key,
                RenderCtx {
                    width: key.width,
                    view_state: layout_view_state(id, key.view_state, history),
                    theme,
                    history: Some(history),
                    inline_options,
                },
                row_to_usize(local_row_start),
                row_to_usize(local_row_count),
                |node_buf, rendered_rows| {
                    let _perf = smelt_perf::perf::begin(
                        "transcript:project_visible_range:clone_display_rows",
                    );
                    for r in 0..rendered_rows {
                        let row_idx = rows.text_len();
                        rows.push_text(node_buf.get_line(r).unwrap_or(""));
                        node_buf.append_rendered_row_metadata(r, row_idx, rows.metadata);
                        rows.row_identities.push(ProjectedRowIdentity {
                            exact: ProjectionAnchor::Node {
                                id,
                                row_offset: gap
                                    .saturating_add(local_row_start)
                                    .saturating_add(r as RowIndex),
                            },
                            content: block_id.map(|id| {
                                ProjectionAnchor::rendered_block_row(
                                    id,
                                    local_row_start.saturating_add(r as RowIndex),
                                )
                            }),
                        });
                    }
                },
            );
            if rendered.is_none() {
                return;
            }
        }
        if let Some(block_id) = block_id {
            rows.layout.push(LayoutEntry {
                id: block_id,
                start: block_start,
                rows: block_rows,
            });
        }
    }

    /// Exact full block layout for snapshot/navigation APIs. This may measure every
    /// transcript block, but it does not concatenate display rows and does not
    /// re-render blocks when the exact height index is already current.
    pub fn materialize_block_layout(
        &mut self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        history: &mut BlockHistory,
        width: u16,
    ) -> Vec<(BlockId, RowIndex, RowIndex)> {
        #[cfg(any(test, feature = "harness"))]
        {
            self.counters.full_layout_materializations =
                self.counters.full_layout_materializations.saturating_add(1);
        }
        let node_count = self.transcript_scene.len();
        self.pin_display_node_range(0..node_count);
        self.rebuild_row_index(lua, history, width);
        let layout = self
            .exact_block_layout(history)
            .into_iter()
            .map(|e| (e.id, e.start, e.rows))
            .collect();
        self.layout_cache.set_pinned_nodes(std::iter::empty());
        layout
    }

    pub fn materialize_search_layout(
        &mut self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        history: &mut BlockHistory,
        width: u16,
    ) -> TranscriptSearchLayout {
        let env = TranscriptRenderEnv::with_inline_options(lua, self.inline_options.clone());
        self.prepare_row_index_with_env(env, history, width);
        let generation = self
            .measurements
            .active
            .search_layout_hash(self.projection_generation);
        self.search_layout(generation, history)
    }

    pub fn materialize_search_layout_for_blocks(
        &mut self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        history: &mut BlockHistory,
        width: u16,
        block_indices: &[u64],
    ) -> TranscriptSearchLayout {
        let env = TranscriptRenderEnv::with_inline_options(lua, self.inline_options.clone());
        self.prepare_row_index_with_env(env.clone(), history, width);
        let mut seen = HashSet::new();
        let indices = block_indices
            .iter()
            .filter_map(|idx| self.transcript_scene.index_for_block(BlockId::new(*idx)))
            .filter(|index| seen.insert(*index))
            .collect::<Vec<_>>();
        self.layout_cache.set_pinned_nodes(
            indices
                .iter()
                .filter_map(|index| self.transcript_scene.node(*index).map(RenderNode::id)),
        );
        let _ = self.exactify_node_indices(env, history, indices.clone());
        self.measurements.remember_active();
        let generation = self
            .measurements
            .active
            .search_layout_hash(self.projection_generation);
        self.search_layout_for_node_indices(generation, history, indices)
    }

    pub fn block_id_at_or_before_row(
        &mut self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        history: &mut BlockHistory,
        width: u16,
        row: RowIndex,
        forward: bool,
    ) -> Option<BlockId> {
        let node = self.node_at_row(lua, history, width, row)?;
        match self.transcript_scene.node(node.index)? {
            RenderNode::Block { id, .. } => Some(*id),
            RenderNode::Group(group) if forward => group.children.first().map(|child| child.id),
            RenderNode::Group(group) => group.children.last().map(|child| child.id),
        }
    }

    /// Render the full transcript history into a regular buffer. This is for
    /// small transcript-shaped surfaces outside the main transcript viewport
    /// (for example a streaming `/btw` dialog) that still want the exact same
    /// block parser, markdown layout, and highlights.
    pub fn project_all(
        &mut self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        buf: &mut Buffer,
        history: &mut BlockHistory,
        width: u16,
        theme: &Theme,
    ) {
        self.rebuild_row_index(lua, history, width);
        let materialized = self.collect_nodes_range(
            TranscriptRenderEnv::with_renderer(
                lua,
                self.measurements.active.renderer_generation,
                self.measurements.active.render_env_key,
            ),
            history,
            theme,
            0..self.measurements.active.nodes.len(),
            None,
            RenderedBufferRebuild::default(),
            Vec::new(),
            Vec::new(),
        );
        buf.finish_rendered_lines_rebuild(materialized.rebuild);
    }

    /// Full display rows. Cached by transcript, renderer, width, and presentation;
    /// callers get a free `Arc::clone`.
    pub fn build_rows(
        &mut self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        history: &mut BlockHistory,
        width: u16,
        theme: &Theme,
    ) -> Arc<Vec<String>> {
        let _perf = smelt_perf::perf::begin("transcript:build_rows");
        let env = TranscriptRenderEnv::with_inline_options(lua, self.inline_options.clone());
        let renderer_generation = env.renderer_generation;
        let render_env_key = env.render_env_key;
        self.invalidate_renderer_if_changed(renderer_generation, render_env_key);
        self.gc_if_stale(env.lua, history, width);
        self.expire_due_refreshes(env.refresh_now);
        let gen = self.transcript_scene.revision;
        if let Some(c) = &self.visible.full_rows {
            if c.generation == gen
                && c.renderer_generation == renderer_generation
                && c.render_env_key == render_env_key
                && c.presentation_generation == self.presentation.generation()
                && c.width == width
            {
                return Arc::clone(&c.rows);
            }
        }
        #[cfg(any(test, feature = "harness"))]
        {
            self.counters.full_row_builds += 1;
        }
        smelt_perf::perf::record_value(
            "transcript:build_rows:blocks",
            history.window().len() as u64,
        );
        let row_key = RowIndexKey::new(
            width,
            renderer_generation,
            render_env_key,
            self.presentation.generation(),
        );
        self.update_active_index(history, row_key);
        let mut rows: Vec<String> = Vec::new();
        let block_indices = 0..self.measurements.active.nodes.len();
        self.ensure_node_indices(env, history, block_indices.clone());
        for i in block_indices {
            let Some(node) = self.measurements.active.nodes.get(i) else {
                continue;
            };
            let id = node.id;
            let bkey = node.key;
            let Some((block_buf, block_rows)) = render_cached_layout_to_buffer(
                &self.layout_cache,
                id,
                bkey,
                renderer_generation,
                render_env_key,
                theme,
                history,
                &self.inline_options,
            ) else {
                continue;
            };
            let gap = self
                .transcript_scene
                .rendered_node_gap(history, i, block_rows);
            self.set_exact_height(i, (gap as usize).saturating_add(block_rows) as RowIndex);
            for _ in 0..gap {
                rows.push(String::new());
            }
            for r in 0..block_rows {
                rows.push(block_buf.get_line(r).unwrap_or("").to_string());
            }
        }
        self.measurements.active.refresh_prefix_rows();
        self.measurements.remember_active();
        let rows = Arc::new(rows);
        let retained = cached_rows_retained_bytes(&rows);
        if retained <= self.full_rows_budget {
            self.visible.full_rows = Some(CachedRows {
                rows: Arc::clone(&rows),
                generation: gen,
                renderer_generation,
                render_env_key,
                presentation_generation: self.presentation.generation(),
                width,
            });
        } else {
            self.visible.full_rows = None;
        }
        smelt_perf::perf::record_value(
            "transcript:full_rows_cache:retained_bytes",
            self.visible
                .full_rows
                .as_ref()
                .map_or(0, |cached| cached_rows_retained_bytes(&cached.rows)) as u64,
        );
        smelt_perf::perf::record_value(
            "transcript:full_rows_cache:oversize_transient_bytes",
            retained.saturating_sub(self.full_rows_budget) as u64,
        );
        rows
    }

    pub fn display_rows_for_range(
        &mut self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        history: &mut BlockHistory,
        width: u16,
        theme: &Theme,
        rows: std::ops::Range<RowIndex>,
    ) -> DisplayRows {
        let _perf = smelt_perf::perf::begin("transcript:display_rows_for_range");
        let mut start = rows.start;
        let mut end = rows.end;
        let count = end.saturating_sub(start);
        smelt_perf::perf::record_value("transcript:display_rows_for_range:rows", count);
        smelt_perf::perf::record_value("transcript:exactified_rows", count);
        if count == 0 || end <= start {
            return DisplayRows::empty();
        }

        let env = TranscriptRenderEnv::with_inline_options(lua, self.inline_options.clone());
        self.prepare_row_index_with_env(env.clone(), history, width);
        let _ = self.exactify_row_range(env.clone(), history, start..end);
        let total_rows = self.measurements.active.total_rows();
        if total_rows == 0 {
            return DisplayRows::empty();
        }
        if start >= total_rows {
            start = total_rows.saturating_sub(count);
            end = total_rows;
        } else {
            end = end.min(total_rows);
        }
        let node_range = self.measurements.active.node_range_for_rows(start..end);
        if node_range.start >= node_range.end {
            return DisplayRows::empty();
        }
        let node_starts: Vec<RowIndex> = node_range
            .clone()
            .map(|index| self.measurements.active.prefix_row(index))
            .collect();

        let materialized = self.collect_nodes_range(
            TranscriptRenderEnv::with_renderer(
                lua,
                self.measurements.active.renderer_generation,
                self.measurements.active.render_env_key,
            ),
            history,
            theme,
            node_range,
            Some(start..end),
            RenderedBufferRebuild::default(),
            Vec::new(),
            Vec::new(),
        );
        let local_start = row_to_usize(start.saturating_sub(materialized.row_base));
        let local_end = row_to_usize(end.saturating_sub(materialized.row_base))
            .min(materialized.rebuild.lines.len());
        if local_start >= local_end {
            return DisplayRows::empty();
        }
        let texts = &materialized.rebuild.lines;
        let metadata = &materialized.rebuild.metadata;
        let rows = (local_start..local_end)
            .map(|index| {
                let text = &texts[index];
                let highlights = metadata.highlights_at(index);
                let selectable = smelt_edit::selectable_byte_ranges_for_line(text, &highlights);
                let row_index = materialized.row_base + index as RowIndex;
                let row = DisplayRow::new(text.clone(), selectable)
                    .with_actions(smelt_edit::display_actions_for_spans(&highlights))
                    .with_atomic_spans(&highlights)
                    .with_code_block(
                        metadata
                            .decoration_at(index)
                            .is_some_and(|decoration| decoration.code_block),
                    )
                    .with_block_start(node_starts.binary_search(&row_index).is_ok());
                if index == local_start {
                    row
                } else if metadata
                    .decoration_at(index)
                    .is_some_and(|decoration| decoration.soft_wrapped)
                {
                    row.with_break_before(RowBreak::Soft)
                } else {
                    row.with_break_before(RowBreak::Hard)
                }
            })
            .collect();
        DisplayRows { rows }
    }

    pub fn copy_range(
        &mut self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        history: &mut BlockHistory,
        width: u16,
        theme: &Theme,
        range: DocRange,
        markdown: BlockMarkdown,
    ) -> CopyOutput {
        let mut copied = CopyRangeAccumulator::new(markdown);
        self.copy_rows_into(lua, history, width, theme, range, &mut copied);
        CopyOutput::same(copied.finish())
    }

    /// Copies the loaded rows of `range` into `copied`, so one copy can span
    /// several loads.
    pub fn copy_rows_into(
        &mut self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        history: &mut BlockHistory,
        width: u16,
        theme: &Theme,
        range: DocRange,
        copied: &mut CopyRangeAccumulator,
    ) {
        let _perf = smelt_perf::perf::begin("transcript:copy_range");
        let range = DocRange {
            end: range.copy_end(),
            ..range
        };
        if (range.start.row, range.start.byte_col) >= (range.end.row, range.end.byte_col) {
            return;
        }
        let env = TranscriptRenderEnv::with_inline_options(lua, self.inline_options.clone());
        self.prepare_row_index_with_env(env.clone(), history, width);
        let index = &self.measurements.active;
        let last_row = index.total_rows().saturating_sub(1);
        let (Some(start_anchor), Some(end_anchor)) = (
            index.node_anchor_at_row(range.start.row),
            index.node_anchor_at_row(range.end.row.min(last_row)),
        ) else {
            return;
        };
        smelt_perf::perf::record_value(
            "transcript:exactified_rows",
            range
                .end
                .row
                .saturating_add(1)
                .saturating_sub(range.start.row),
        );
        let node_range = start_anchor.0..end_anchor.0.saturating_add(1);
        let _ = self.exactify_node_range(env.clone(), history, node_range.clone());
        let index = &self.measurements.active;
        let range = DocRange {
            start: DocPosition {
                row: index.row_at_node_anchor(start_anchor),
                ..range.start
            },
            end: DocPosition {
                row: index.row_at_node_anchor(end_anchor),
                ..range.end
            },
        };
        let end_row = range.end.row;

        let renderer_env = TranscriptRenderEnv::with_renderer(
            lua,
            self.measurements.active.renderer_generation,
            self.measurements.active.render_env_key,
        );
        let mut start = node_range.start;
        while start < node_range.end {
            let end = start.saturating_add(COPY_CHUNK_NODES).min(node_range.end);
            let chunk_start_row = self
                .measurements
                .active
                .prefix_row(start)
                // Include adjacent decorations to detect partial copy groups.
                .max(range.start.row.saturating_sub(1));
            let chunk_end_row = self
                .measurements
                .active
                .prefix_row(end)
                // Look one row ahead for a continuation of the selected line.
                .min(end_row.saturating_add(2));
            let materialized = self.collect_nodes_range(
                renderer_env.clone(),
                history,
                theme,
                start..end,
                Some(chunk_start_row..chunk_end_row),
                RenderedBufferRebuild::default(),
                Vec::new(),
                Vec::new(),
            );
            append_copy_chunk(copied, materialized, range, end_row);
            start = end;
        }
    }

    /// Measures every loaded node exactly, so their rows and anchors are
    /// exact.
    pub fn measure_all_nodes(
        &mut self,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        history: &mut BlockHistory,
        width: u16,
    ) {
        let env = TranscriptRenderEnv::with_inline_options(lua, self.inline_options.clone());
        self.prepare_row_index_with_env(env.clone(), history, width);
        let _ = self.exactify_node_range(env, history, 0..self.transcript_scene.len());
    }

    /// The last loaded node.
    pub fn last_node_id(&self) -> Option<RenderNodeId> {
        let last = self.transcript_scene.len().checked_sub(1)?;
        Some(self.transcript_scene.node(last)?.id())
    }
}

fn append_copy_chunk(
    copied: &mut CopyRangeAccumulator,
    materialized: MaterializedTranscriptRange,
    range: DocRange,
    end_row: RowIndex,
) {
    let row_count = materialized.rebuild.lines.len();
    if row_count == 0 {
        return;
    }
    let row_base = materialized.row_base;
    let chunk_end_row = row_base.saturating_add(row_count as RowIndex - 1);
    let start_row = range.start.row.max(row_base);
    let end_row = end_row.min(chunk_end_row);
    if start_row > end_row {
        return;
    }

    let lines = &materialized.rebuild.lines;
    let metadata = &materialized.rebuild.metadata;
    let default = Default::default();
    let start = row_to_usize(start_row - row_base);
    let end = row_to_usize(end_row - row_base);
    let cell = |line: &str, byte: usize| {
        let byte = smelt_buffer::text::snap_grapheme(line, byte.min(line.len()));
        smelt_buffer::text::byte_to_cell(line, byte)
    };
    copied.push_rows(
        lines,
        start..=end,
        if start_row == range.start.row {
            cell(&lines[start], range.start.byte_col)
        } else {
            0
        },
        if end_row == range.end.row {
            cell(&lines[end], range.end.byte_col)
        } else {
            usize::MAX
        },
        |row| metadata.highlights_at(row),
        |row| metadata.decoration_at(row).unwrap_or(&default),
    );
}

fn debug_assert_materialized_viewport(rows: MaterializedRows, viewport_rows: u16) {
    if viewport_rows == 0 {
        debug_assert!(
            rows.clamped_scroll <= rows.total_rows,
            "empty viewport scroll {} exceeds total rows {}",
            rows.clamped_scroll,
            rows.total_rows
        );
        return;
    }
    let viewport_end = rows
        .clamped_scroll
        .saturating_add(viewport_rows as RowIndex)
        .min(rows.total_rows);
    debug_assert!(
        rows.clamped_scroll >= rows.row_base,
        "materialized range starts at {}, after viewport start {}",
        rows.row_base,
        rows.clamped_scroll
    );
    debug_assert!(
        viewport_end <= rows.row_base.saturating_add(rows.materialized_rows),
        "materialized range {}..{} does not cover viewport {}..{}",
        rows.row_base,
        rows.row_base.saturating_add(rows.materialized_rows),
        rows.clamped_scroll,
        viewport_end
    );
}

/// Yank transform for the transcript. Both destinations use logical copy text
/// so render-only wraps and non-selectable chrome never leak into a paste.
pub struct TranscriptCopier;

impl smelt_buffer::buffer::BufferCopy for TranscriptCopier {
    fn copy(
        &self,
        buf: &Buffer,
        _src: &str,
        range: std::ops::Range<usize>,
    ) -> smelt_buffer::buffer::CopyOutput {
        smelt_buffer::buffer::CopyOutput::same(copy_byte_range(buf, range.start, range.end))
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use smelt_transcript::content::stream_parser::{StreamParser, ToolStart};
    use smelt_transcript::content::transcript::Transcript;
    use smelt_transcript::transcript_model::{
        Block, BlockHistory, BlockId, ToolOutput, ToolState, ToolStatus,
    };

    static NEXT_INVOCATION_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

    #[test]
    fn document_copy_ranges_never_split_grapheme_clusters() {
        let materialized = |text: String| MaterializedTranscriptRange {
            row_base: 0,
            total_rows: 1,
            rebuild: RenderedBufferRebuild {
                lines: vec![text],
                ..RenderedBufferRebuild::default()
            },
            layout: Vec::new(),
            row_identities: Vec::new(),
        };

        for grapheme in ["e\u{301}", "👩\u{200d}💻", "9\u{fe0f}", "🇨🇦"] {
            let text = format!("a{grapheme}b");
            let inside = 1 + grapheme.chars().next().unwrap().len_utf8();

            let mut head = CopyRangeAccumulator::new(BlockMarkdown::default());
            append_copy_chunk(
                &mut head,
                materialized(text.clone()),
                DocRange {
                    start: smelt_edit::DocPosition {
                        row: 0,
                        byte_col: 0,
                    },
                    end: smelt_edit::DocPosition {
                        row: 0,
                        byte_col: inside,
                    },
                },
                0,
            );
            assert_eq!(head.finish(), "a", "{grapheme:?}");

            let mut tail = CopyRangeAccumulator::new(BlockMarkdown::default());
            append_copy_chunk(
                &mut tail,
                materialized(text.clone()),
                DocRange {
                    start: smelt_edit::DocPosition {
                        row: 0,
                        byte_col: inside,
                    },
                    end: smelt_edit::DocPosition {
                        row: 0,
                        byte_col: text.len(),
                    },
                },
                0,
            );
            assert_eq!(tail.finish(), format!("{grapheme}b"));
        }
    }

    fn next_invocation_id() -> protocol::InvocationId {
        protocol::InvocationId::new(
            NEXT_INVOCATION_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        )
    }

    /// Runtime on a frozen clock so refresh deadlines never expire between
    /// projection passes, however slowly the test runs.
    fn test_lua() -> smelt_core::lua::runtime::LuaRuntime {
        let lua = smelt_core::lua::runtime::LuaRuntime::new();
        let clock: std::sync::Arc<dyn protocol::clock::Clock> =
            std::sync::Arc::new(protocol::clock::VirtualClock::new(
                std::time::Instant::now(),
                std::time::SystemTime::now(),
            ));
        lua.shared().set_clock(clock);
        lua
    }

    #[test]
    fn measurement_index_cache_evicts_oldest_entry_with_tracked_bytes() {
        fn entry(width: u16, block_id: u64) -> DisplayRowIndexEntry {
            DisplayRowIndexEntry {
                width,
                renderer_generation: 1,
                render_env_key: 0,
                nodes: vec![DisplayRowIndexNode {
                    id: RenderNodeId::Block(BlockId::new(block_id)),
                    key: LayoutKey {
                        width,
                        view_state: ViewState::Expanded,
                        content_hash: block_id,
                        sidecar_hash: 0,
                    },
                    exact_height: 1,
                }],
            }
        }

        let first = entry(80, 1);
        let second = entry(100, 2);
        let mut store = MeasurementIndexStore::default();
        store.set_budget(second.retained_bytes());
        store.retained_bytes =
            upsert_row_index_entry(&mut store.entries, first, store.retained_bytes);
        store.retained_bytes =
            upsert_row_index_entry(&mut store.entries, second, store.retained_bytes);
        store.enforce_budget();

        assert_eq!(store.entries.len(), 1);
        assert_eq!(store.entries[0].width, 100);
        assert_eq!(store.retained_bytes(), store.entries[0].retained_bytes());
    }

    #[test]
    fn timed_node_invalidation_uses_scene_index_and_clears_width_snapshots() {
        let lua = test_lua();
        let mut transcript = Transcript::new();
        transcript.push(Block::Text {
            content: "before".into(),
        });
        transcript.push(Block::Text {
            content: "refreshing".into(),
        });
        let refreshing_id = transcript.history.window()[1];
        let mut projection = TranscriptProjection::new();
        projection.prepare_layout(&lua, &mut transcript.history, 80);

        for node in &mut projection.measurements.active.nodes {
            node.exact_height = Some(1);
        }
        projection.measurements.active.rebuild_prefix_rows();
        let cached = projection
            .measurements
            .active
            .cache_entry()
            .expect("complete width snapshot");
        projection.measurements.retained_bytes = cached.retained_bytes();
        projection.measurements.entries.push_back(cached);

        projection.measurements.invalidate_nodes(
            &HashSet::from([RenderNodeId::Block(refreshing_id)]),
            &projection.transcript_scene,
        );

        assert_eq!(
            projection.measurements.active.nodes[0].exact_height,
            Some(1)
        );
        assert_eq!(projection.measurements.active.nodes[1].exact_height, None);
        assert_eq!(projection.measurements.active.prefix_dirty_from, Some(1));
        assert!(projection.measurements.entries.is_empty());
        assert_eq!(projection.measurements.retained_bytes, 0);
    }

    fn text_rows(rows: &[&str]) -> Buffer {
        let mut buf = Buffer::new(BufId(0), BufCreateOpts::default());
        buf.set_all_lines(rows.iter().map(|row| (*row).to_string()).collect());
        buf
    }

    /// `position` in `from`, placed again by its text in `to`.
    fn rewrapped(from: &[&str], to: &[&str], row: RowIndex, byte_col: usize) -> (RowIndex, usize) {
        let from = text_rows(from);
        let to = text_rows(to);
        let offset = block_text_offset_in(
            &block_text_chars(&from, from.line_count()),
            smelt_edit::DocPosition { row, byte_col },
        );
        let position =
            block_position_for_text_offset_in(&block_text_chars(&to, to.line_count()), offset);
        (position.row, position.byte_col)
    }

    #[test]
    fn text_offsets_keep_positions_on_their_text_across_a_rewrap() {
        let narrow = ["alpha beta ", "gamma delta"];
        let wide = ["alpha beta gamma delta"];
        // On a word: the same character.
        assert_eq!(rewrapped(&narrow, &wide, 1, 0), (0, 11));
        assert_eq!(rewrapped(&wide, &narrow, 0, 13), (1, 2));
        // After a word, before the space that wraps away.
        assert_eq!(rewrapped(&wide, &narrow, 0, 10), (0, 10));
        // At the end of the text.
        assert_eq!(rewrapped(&narrow, &wide, 1, 11), (0, 22));
        assert_eq!(rewrapped(&wide, &narrow, 0, 0), (0, 0));
    }

    #[test]
    fn transcript_copier_uses_logical_text_for_both_destinations() {
        let mut buf = Buffer::new(BufId(0), BufCreateOpts::default());
        buf.set_all_lines(vec!["alpha ".into(), "beta".into(), "gamma".into()]);
        buf.set_decoration(
            1,
            LineDecoration {
                soft_wrapped: true,
                copy_continuation: true,
                ..LineDecoration::default()
            },
        );
        buf.set_copier(std::sync::Arc::new(TranscriptCopier));

        let copied = buf.copy_range(0..buf.text().len());

        assert_eq!(copied, CopyOutput::same("alpha beta\ngamma".into()));
    }

    fn register_terminal_tool_group(lua: &smelt_core::lua::runtime::LuaRuntime, min: usize) {
        let chunk = r#"
            smelt.transcript.groups.register({
              name = "terminal-tools",
              selector = { kind = "tool", terminal = true },
              min = __MIN__,
              default_view = "expanded",
            })
            smelt.transcript.extend_renderer("test.terminal-tools", function(next, node, ctx)
              if node.kind ~= "group" or node.name ~= "terminal-tools" then
                return next(node, ctx)
              end
              local items = {
                smelt.layout.text("group:" .. node.name .. ":" .. tostring(node.child_count) .. ":" .. node.view_state),
              }
              items[#items + 1] = smelt.layout.group_children()
              return smelt.layout.vbox(items)
            end)
        "#
        .replace("__MIN__", &min.to_string());
        lua.lua.load(chunk.as_str()).exec().expect("register group");
    }

    fn push_tool(
        parser: &mut StreamParser,
        history: &mut BlockHistory,
        call_id: &str,
        summary: &str,
        status: ToolStatus,
    ) {
        let invocation_id = next_invocation_id();
        parser.start_tool(
            history,
            ToolStart {
                invocation_id,
                call_id: call_id.into(),
                name: "run_script".into(),
                summary: protocol::StyledLines::from_plain(summary),
                args: std::collections::HashMap::new(),
                preview_output: None,
                called_at_ms: 0,
            },
            std::time::Instant::now(),
        );
        parser.set_active_status(history, invocation_id, status, std::time::Instant::now());
    }

    fn push_named_tool(
        transcript: &mut Transcript,
        call_id: &str,
        name: &str,
        summary: &str,
        status: ToolStatus,
        args: std::collections::HashMap<String, serde_json::Value>,
    ) {
        let is_error = matches!(status, ToolStatus::Err);
        transcript.push_tool_call(
            Block::ToolCall {
                call_id: call_id.into(),
                name: name.into(),
                summary: protocol::StyledLines::from_plain(summary),
                args: args.into(),
            },
            ToolState {
                status,
                elapsed: Some(std::time::Duration::from_millis(25)),
                called_at_ms: None,
                elapsed_active: false,
                output: Some(Box::new(ToolOutput {
                    content: format!("{summary} output").into(),
                    is_error,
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

    fn tool_args(entries: &[(&str, &str)]) -> std::collections::HashMap<String, serde_json::Value> {
        entries
            .iter()
            .map(|(key, value)| ((*key).to_string(), serde_json::json!(*value)))
            .collect()
    }

    fn install_read_file_renderer(lua: &smelt_core::lua::runtime::LuaRuntime) {
        lua.lua
            .load(
                r#"
                smelt.text = smelt.text or {}
                smelt.text.line_count = smelt.text.line_count or function(content)
                  if content == nil or content == "" then return 0 end
                  local _, n = tostring(content):gsub("\n", "")
                  return n + 1
                end
                require('smelt.transcript')
                require('smelt.tools.read_file')
                local presentation = assert(smelt.transcript.get_tool_presentation("read_file"))
                assert(presentation.compact({ output = { content_lines = 1 } }) == "1 lines")
                "#,
            )
            .exec()
            .expect("load read_file renderer");
    }

    #[test]
    fn elapsed_update_reuses_tool_layout_until_declarative_refresh() {
        let lua = test_lua();
        let theme = Theme::default();
        let mut transcript = Transcript::new();
        transcript.push(Block::User {
            text: "run the tool".into(),
            image_labels: Vec::new(),
            command: false,
            sent_at_ms: None,
        });
        transcript.push_tool_call(
            Block::ToolCall {
                call_id: "call-1".into(),
                name: "bash".into(),
                summary: protocol::StyledLines::from_plain("cargo test"),
                args: std::collections::HashMap::new().into(),
            },
            ToolState {
                status: ToolStatus::Pending,
                elapsed: Some(std::time::Duration::from_millis(1)),
                called_at_ms: None,
                elapsed_active: true,
                output: None,
                user_message: None,
                preview_output: None,
                in_background: false,
                background_outcome: None,
            },
        );
        let tool_block_id = transcript
            .history
            .last_transcript_block_id()
            .expect("tool block should exist");
        let mut projection = TranscriptProjection::new();
        let mut buf = Buffer::new(smelt_edit::BufId(101), Default::default());
        let first = project_with_lua(
            &mut projection,
            &lua,
            &mut buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_tail(),
            20,
        );
        assert!(first.total_rows > 0);
        projection.reset_counters();

        let generation = transcript.history.generation();
        assert!(transcript.history.apply_tool_state_mutation(
            tool_block_id,
            smelt_transcript::transcript_model::ToolStateMutation::SyncElapsed(
                std::time::Duration::from_secs(2),
            ),
        ));
        assert!(transcript.history.generation() > generation);

        let second = project_with_lua(
            &mut projection,
            &lua,
            &mut buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_tail(),
            20,
        );
        let counters = projection.counters();
        assert_eq!(second.total_rows, first.total_rows);
        assert_eq!(counters.layout_cache, 0);
        assert_eq!(counters.exact_height_measured_blocks, 0);
        assert!(snapshot(&buf).iter().all(|row| !row.line.contains("2.0s")));
    }

    #[test]
    fn exact_block_row_target_measures_only_the_requested_node() {
        let lua = test_lua();
        let mut transcript = Transcript::new();
        for i in 0..400 {
            transcript.push(Block::Text {
                content: format!("assistant response {i}\n{}", "detail line\n".repeat(8)).into(),
            });
        }
        let target_id = transcript.history.window()[237];
        let mut projection = TranscriptProjection::new();
        projection.reset_counters();

        let (anchor, target_row) = projection
            .exact_block_row_target(&lua, &mut transcript.history, 80, target_id, 3)
            .expect("exact target for loaded block");
        let counters = projection.counters();

        assert_eq!(anchor.id, RenderNodeId::Block(target_id));
        assert!(target_row > 0);
        assert!(anchor.row_offset >= 3);
        assert_eq!(counters.full_row_builds, 0);
        assert_eq!(counters.layout_cache, 1);
        assert_eq!(counters.exact_height_measured_blocks, 1);
        assert_eq!(counters.range_materialized_blocks, 0);
        assert_eq!(counters.range_materialized_rows, 0);
    }

    #[test]
    fn copy_range_materializes_only_selected_nodes() {
        let lua = test_lua();
        let theme = Theme::default();
        let mut transcript = Transcript::new();
        for i in 0..200 {
            transcript.push(Block::Text {
                content: format!("assistant response {i}\n{}", "detail line\n".repeat(8)).into(),
            });
        }
        let mut projection = TranscriptProjection::new();
        projection.reset_counters();

        let out = projection.copy_range(
            &lua,
            &mut transcript.history,
            80,
            &theme,
            DocRange {
                start: smelt_edit::DocPosition {
                    row: 0,
                    byte_col: 0,
                },
                end: smelt_edit::DocPosition {
                    row: 0,
                    byte_col: usize::MAX,
                },
            },
            BlockMarkdown::default(),
        );

        let counters = projection.counters();
        assert!(!out.clipboard.is_empty());
        assert_eq!(counters.full_row_builds, 0);
        assert!(counters.exact_height_measured_blocks <= 1);
        assert!(counters.range_materialized_blocks <= 2);
    }

    #[test]
    fn copy_range_streams_large_unloaded_middle_selection() {
        let lua = test_lua();
        let theme = Theme::default();
        let mut transcript = Transcript::new();
        for i in 0..300 {
            transcript.push(Block::Text {
                content: format!("copy-token-{i:03}").into(),
            });
        }
        let mut projection = TranscriptProjection::new();
        let estimated_total = projection.estimated_total_rows(&lua, &mut transcript.history, 80);
        assert!(estimated_total > 220);
        projection.reset_counters();

        let out = projection.copy_range(
            &lua,
            &mut transcript.history,
            80,
            &theme,
            DocRange {
                start: smelt_edit::DocPosition {
                    row: 40,
                    byte_col: 0,
                },
                end: smelt_edit::DocPosition {
                    row: 220,
                    byte_col: usize::MAX,
                },
            },
            BlockMarkdown::default(),
        );

        let counters = projection.counters();
        assert!(out.kill_ring.text().contains("copy-token-050"));
        assert!(out.kill_ring.text().contains("copy-token-100"));
        assert!(!out.kill_ring.text().contains("copy-token-001"));
        assert!(!out.kill_ring.text().contains("copy-token-250"));
        assert_eq!(counters.full_row_builds, 0);
        assert!(counters.range_materialized_blocks > COPY_CHUNK_NODES);
        assert!(counters.range_materialized_blocks < 300);
        assert!(counters.max_range_materialized_blocks <= COPY_CHUNK_NODES);
        assert!(counters.range_materialized_rows < estimated_total as usize);
        assert!(counters.exact_height_measured_blocks < 300);
    }

    #[test]
    fn display_rows_for_range_exactifies_only_requested_window() {
        let lua = test_lua();
        let theme = Theme::default();
        let mut transcript = Transcript::new();
        for i in 0..200 {
            transcript.push(Block::Text {
                content: format!("assistant response {i}\n{}", "detail line\n".repeat(8)).into(),
            });
        }
        let mut projection = TranscriptProjection::new();
        let total_rows = projection.estimated_total_rows(&lua, &mut transcript.history, 80);
        projection.reset_counters();

        let rows = projection.display_rows_for_range(
            &lua,
            &mut transcript.history,
            80,
            &theme,
            total_rows.saturating_sub(2)..total_rows.saturating_sub(1),
        );

        let counters = projection.counters();
        assert!(!rows.rows.is_empty());
        assert_eq!(counters.full_row_builds, 0);
        assert!(counters.exact_height_measured_blocks <= 2);
        assert!(counters.range_materialized_blocks <= 2);
    }

    #[test]
    fn scrolled_projection_does_not_render_full_block_for_row_anchors() {
        let lua = test_lua();
        let theme = Theme::default();
        let mut transcript = Transcript::new();
        transcript.push(Block::Text {
            content: (0..2_000)
                .map(|i| {
                    format!(
                        "large visible block line {i:04}: {}",
                        "scroll anchor text ".repeat(4)
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
                .into(),
        });
        let mut projection = TranscriptProjection::new();
        let mut buf = Buffer::new(smelt_edit::BufId(12), Default::default());
        let total_rows = projection.estimated_total_rows(&lua, &mut transcript.history, 80);
        reset_full_layout_buffer_renders();

        let rows = project_with_lua(
            &mut projection,
            &lua,
            &mut buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_row(total_rows / 2),
            24,
        );

        assert!(rows.materialized_rows > 0);
        assert_eq!(
            full_layout_buffer_renders(),
            0,
            "exact-row scrolling should not fully re-render a large block just to build row anchors"
        );
    }

    #[test]
    fn read_file_summary_shows_default_limit_only_when_reached() {
        let lua = test_lua();
        install_read_file_renderer(&lua);
        lua.lua
            .load(
                r#"
                local short = "one\ntwo"
                local full = string.rep("line\n", 1999) .. "line"
                assert(smelt.tools.read_file_summary({ file_path = "a.rs" }, short) == "a.rs")
                assert(smelt.tools.read_file_summary({ file_path = "a.rs" }, full) == "a.rs:1-2000")
                assert(smelt.tools.read_file_summary({ file_path = "a.rs", offset = 120 }, short) == "a.rs:120")
                assert(smelt.tools.read_file_summary({ file_path = "a.rs", offset = 120, limit = 40 }, short) == "a.rs:120-159")
                "#,
            )
            .exec()
            .expect("assert read_file summary ranges");
    }

    #[derive(Debug, PartialEq)]
    struct RowSnapshot {
        line: String,
        highlights: Vec<Span>,
        decoration: LineDecoration,
    }

    fn snapshot(buf: &Buffer) -> Vec<RowSnapshot> {
        (0..buf.line_count())
            .map(|row| RowSnapshot {
                line: buf.get_line(row).unwrap_or("").to_string(),
                highlights: buf.highlights_at(row),
                decoration: buf.decoration_at(row).clone(),
            })
            .collect()
    }

    fn project_fresh(
        history: &mut smelt_transcript::transcript_model::BlockHistory,
    ) -> Vec<RowSnapshot> {
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();
        let mut buf = Buffer::new(smelt_edit::BufId(99), Default::default());
        projection.project(
            &mut buf,
            history,
            80,
            &theme,
            ScrollTarget::visible_row(0),
            80,
        );
        snapshot(&buf)
    }

    #[test]
    fn project_renders_text_block_into_buffer() {
        let mut transcript = Transcript::new();
        transcript.push(Block::Text {
            content: "hello".into(),
        });
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();
        let mut buf = Buffer::new(smelt_edit::BufId(1), Default::default());

        projection.project(
            &mut buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_row(0),
            80,
        );

        assert!(buf.line_count() > 0);
        assert_eq!(buf.get_line(buf.line_count() - 1), Some("hello"));
    }

    #[test]
    fn fold_override_collapses_block_without_mutating_semantic_layout_key() {
        let lua = test_lua();
        let mut transcript = Transcript::new();
        transcript.push(Block::Text {
            content: "one\ntwo\nthree".into(),
        });
        let id = transcript.history.window()[0];
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();
        let mut buf = Buffer::new(smelt_edit::BufId(77), Default::default());

        projection.project(
            &mut buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_row(0),
            80,
        );
        assert!(buf.lines().iter().any(|line| line == "three"));
        let generation_before_fold = projection.projection_generation();

        assert!(projection.fold_node_at_row(
            &lua,
            &mut transcript.history,
            80,
            FoldAtRow {
                row: 0,
                action: FoldAction::Close,
                activation: FoldActivation::AnyNodeRow,
            },
        ));
        assert!(projection.projection_generation() > generation_before_fold);
        let history_key = transcript.history.resolve_key(id, base_layout_key(80));
        assert_eq!(history_key.view_state, ViewState::Expanded);

        projection.project(
            &mut buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_row(0),
            80,
        );
        assert_eq!(buf.line_count(), 3);
        assert!(!buf.lines().iter().any(|line| line.contains("more lines")));
        let node = projection
            .node_metadata_at_row(&lua, &mut transcript.history, 80, 1)
            .expect("collapsed block row");
        assert!(node.explicit_fold_target);
    }

    #[test]
    fn collapsed_group_renderer_owns_its_rendered_rows() {
        let lua = test_lua();
        lua.lua
            .load(
                r#"
                smelt.transcript.groups.register({
                  name = "custom-read-group",
                  priority = 10,
                  selector = { kind = "tool", name = "read_file", terminal = true },
                  min = 2,
                  default_view = "collapsed",
                })
                smelt.transcript.extend_renderer("test.custom-read-group", function(next, node, ctx)
                  if node.kind ~= "group" or node.name ~= "custom-read-group" then
                    return next(node, ctx)
                  end
                  return smelt.layout.vbox({
                    smelt.layout.text("custom summary " .. node.view_state),
                    smelt.layout.text("custom detail")
                  })
                end)
                "#,
            )
            .exec()
            .expect("register custom group");
        let mut transcript = Transcript::new();
        push_named_tool(
            &mut transcript,
            "read-1",
            "read_file",
            "a.rs",
            ToolStatus::Ok,
            tool_args(&[("file_path", "a.rs")]),
        );
        push_named_tool(
            &mut transcript,
            "read-2",
            "read_file",
            "b.rs",
            ToolStatus::Ok,
            tool_args(&[("file_path", "b.rs")]),
        );
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();

        let rows = projection.build_rows(&lua, &mut transcript.history, 80, &theme);

        assert!(rows.iter().any(|row| row == "custom summary collapsed"));
        assert!(rows.iter().any(|row| row == "custom detail"));
        assert!(!rows.iter().any(|row| row.contains("more lines")));
    }

    #[test]
    fn thinking_blocks_default_peek_and_can_expand() {
        let lua = test_lua();
        let mut transcript = Transcript::new();
        transcript.push(Block::Thinking {
            title: None,
            summary_titles: Vec::new(),
            kind: protocol::ReasoningKind::Raw,
            content: "first thought\nsecond thought\nthird thought\nfourth thought\nfifth thought"
                .into(),
        });
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();
        let mut buf = Buffer::new(smelt_edit::BufId(78), Default::default());

        projection.project(
            &mut buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_row(0),
            80,
        );
        assert!(buf
            .lines()
            .iter()
            .any(|line| line.contains("1 line omitted")));
        assert!(!buf
            .lines()
            .iter()
            .any(|line| line.contains("second thought")));

        assert!(projection.fold_node_at_row(
            &lua,
            &mut transcript.history,
            80,
            FoldAtRow {
                row: 1,
                action: FoldAction::Open,
                activation: FoldActivation::ExplicitTargetOnly,
            },
        ));
        projection.project(
            &mut buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_row(0),
            80,
        );
        assert!(buf
            .lines()
            .iter()
            .any(|line| line.contains("second thought")));

        assert!(projection.fold_node_at_row(
            &lua,
            &mut transcript.history,
            80,
            FoldAtRow {
                row: 1,
                action: FoldAction::Toggle,
                activation: FoldActivation::AnyNodeRow,
            },
        ));
        projection.project(
            &mut buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_row(0),
            80,
        );
        assert!(buf
            .lines()
            .iter()
            .any(|line| line.contains("1 line omitted")));
        assert!(!buf
            .lines()
            .iter()
            .any(|line| line.contains("second thought")));
    }

    #[test]
    fn fold_kind_toggle_uses_aggregate_state() {
        let lua = test_lua();
        let mut transcript = Transcript::new();
        transcript.push(Block::Thinking {
            title: None,
            summary_titles: Vec::new(),
            kind: protocol::ReasoningKind::Raw,
            content: "a\nb".into(),
        });
        transcript.push(Block::Thinking {
            title: None,
            summary_titles: Vec::new(),
            kind: protocol::ReasoningKind::Raw,
            content: "c\nd".into(),
        });
        let mut projection = TranscriptProjection::new();
        projection.rebuild_row_index(&lua, &mut transcript.history, 80);

        assert!(projection.fold_block_kind(&transcript.history, "thinking", FoldAction::Toggle));
        let first = projection
            .node_metadata_at_row(&lua, &mut transcript.history, 80, 0)
            .expect("first thinking node");
        let second = projection
            .node_metadata_at_row(&lua, &mut transcript.history, 80, first.rows)
            .expect("second thinking node");
        assert_eq!(first.view_state, ViewState::Expanded);
        assert_eq!(second.view_state, ViewState::Expanded);

        assert!(projection.fold_node(&transcript.history, first.id, FoldAction::Close));
        assert!(projection.fold_block_kind(&transcript.history, "thinking", FoldAction::Toggle));
        let first = projection
            .node_metadata_at_row(&lua, &mut transcript.history, 80, 0)
            .expect("first thinking node");
        let second = projection
            .node_metadata_at_row(&lua, &mut transcript.history, 80, first.rows)
            .expect("second thinking node");
        assert_eq!(first.view_state, ViewState::Expanded);
        assert_eq!(second.view_state, ViewState::Expanded);

        assert!(projection.fold_block_kind(&transcript.history, "thinking", FoldAction::Toggle));
        let first = projection
            .node_metadata_at_row(&lua, &mut transcript.history, 80, 0)
            .expect("first thinking node");
        assert_eq!(first.view_state, ViewState::Collapsed);
    }

    #[test]
    fn explicit_fold_targets_are_limited_to_affordance_rows() {
        assert!(!is_explicit_fold_target(ViewState::Expanded, 0, 3));
        assert!(is_explicit_fold_target(ViewState::Collapsed, 0, 2));
        assert!(is_explicit_fold_target(ViewState::Collapsed, 1, 2));
        assert!(!is_explicit_fold_target(
            ViewState::TrimmedHead { keep: 2 },
            0,
            3
        ));
        assert!(is_explicit_fold_target(
            ViewState::TrimmedHead { keep: 2 },
            2,
            3
        ));
        assert!(is_explicit_fold_target(
            ViewState::TrimmedTail { keep: 2 },
            0,
            3
        ));
        assert!(!is_explicit_fold_target(
            ViewState::TrimmedTail { keep: 2 },
            1,
            3
        ));
    }

    #[test]
    fn project_inserts_gap_around_mode_blocks() {
        let mut transcript = Transcript::new();
        transcript.push(Block::Text {
            content: "before".into(),
        });
        transcript.push(Block::Mode {
            text: "now in write mode".into(),
            icon: "● ".into(),
            hl_group: "SmeltModeWrite".into(),
        });
        transcript.push(Block::Text {
            content: "after".into(),
        });

        let rows = project_fresh(&mut transcript.history);
        let lines: Vec<&str> = rows.iter().map(|row| row.line.as_str()).collect();
        assert_eq!(
            lines,
            vec!["before", "", "● now in write mode", "", "after"]
        );
    }

    #[test]
    fn user_chrome_uses_indented_background_fill_not_fake_full_width_text() {
        let mut transcript = Transcript::new();
        transcript.push(Block::User {
            text: "hello".into(),
            image_labels: vec![],
            command: false,
            sent_at_ms: None,
        });

        let rows = project_fresh(&mut transcript.history);

        assert_eq!(rows.first().map(|row| row.line.as_str()), Some(" "));
        assert_eq!(rows.last().map(|row| row.line.as_str()), Some(" "));
        assert!(rows
            .first()
            .is_some_and(|row| row.decoration.fill_bg.is_some()));
        assert!(rows
            .last()
            .is_some_and(|row| row.decoration.fill_bg.is_some()));
        assert!(rows.first().is_some_and(|row| {
            row.highlights
                .iter()
                .any(|span| span.col_start == 0 && span.col_end == 1 && !span.meta.selectable)
        }));
        assert!(rows.last().is_some_and(|row| {
            row.highlights
                .iter()
                .any(|span| span.col_start == 0 && span.col_end == 1 && !span.meta.selectable)
        }));
        assert!(rows.iter().any(|row| row.line == " hello"));
        assert!(!rows.iter().any(|row| row.line.len() >= 80));
    }

    #[test]
    fn planned_projection_rechecks_renderer_identity_before_rendering() {
        let lua = test_lua();
        let mut transcript = Transcript::new();
        transcript.push(Block::Text {
            content: "before".into(),
        });
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();
        let plan = projection.plan_projection(
            &lua,
            &mut transcript.history,
            80,
            ScrollTarget::visible_row(0),
            10,
        );
        lua.lua
            .load(
                r#"
                smelt.transcript.set_renderer(function(block, ctx)
                  local _ = block
                  local _ = ctx
                  return smelt.layout.text("after")
                end)
                "#,
            )
            .exec()
            .expect("set renderer");
        let mut buf = Buffer::new(smelt_edit::BufId(23), Default::default());

        projection.project_planned(&lua, &mut buf, &mut transcript.history, &theme, plan);

        assert!(buf.lines().iter().any(|line| line == "after"));
        assert!(!buf.lines().iter().any(|line| line == "before"));
    }

    #[test]
    fn exact_row_tape_handle_rejects_stale_projection_generations() {
        let lua = test_lua();
        let mut transcript = Transcript::new();
        for index in 0..20 {
            transcript.push(Block::Text {
                content: format!("row {index}").into(),
            });
        }
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();
        let mut buf = Buffer::new(smelt_edit::BufId(24), Default::default());
        let plan = projection.plan_projection(
            &lua,
            &mut transcript.history,
            80,
            ScrollTarget::visible_row(5),
            5,
        );
        let rows =
            projection.project_planned(&lua, &mut buf, &mut transcript.history, &theme, plan);
        let handle = projection
            .exact_row_tape_handle(rows)
            .expect("exact row tape handle");
        assert!(projection
            .exact_row_tape_state(&lua, &transcript.history, handle, 80, 5)
            .is_some());

        projection.invalidate_theme();

        assert!(projection
            .exact_row_tape_state(&lua, &transcript.history, handle, 80, 5)
            .is_none());
    }

    #[test]
    fn exact_row_tape_handle_retargets_within_materialized_rows() {
        let lua = test_lua();
        let mut transcript = Transcript::new();
        for index in 0..20 {
            transcript.push(Block::Text {
                content: format!("row {index}").into(),
            });
        }
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();
        let mut buf = Buffer::new(smelt_edit::BufId(25), Default::default());
        let plan = projection.plan_projection(
            &lua,
            &mut transcript.history,
            80,
            ScrollTarget::visible_row(5),
            5,
        );
        let rows =
            projection.project_planned(&lua, &mut buf, &mut transcript.history, &theme, plan);
        let handle = projection
            .exact_row_tape_handle(rows)
            .expect("exact row tape handle");
        let retarget_scroll = rows.clamped_scroll.saturating_add(1);
        assert!(rows.covers_viewport(retarget_scroll, 5));

        let retargeted = projection
            .retarget_exact_row_tape(&lua, &transcript.history, handle, 80, 5, retarget_scroll)
            .expect("retargeted exact row tape handle");
        let state = projection
            .exact_row_tape_state(&lua, &transcript.history, retargeted, 80, 5)
            .expect("retargeted exact row tape state");

        assert_eq!(state.rows.clamped_scroll, retarget_scroll);
        assert!(projection
            .retarget_exact_row_tape(
                &lua,
                &transcript.history,
                handle,
                80,
                5,
                rows.total_rows.saturating_add(1),
            )
            .is_none());
    }

    #[test]
    fn exact_row_tape_handle_rejects_scene_refresh_without_projection() {
        let lua = test_lua();
        let mut transcript = Transcript::new();
        transcript.push(Block::Text {
            content: "before".into(),
        });
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();
        let mut buf = Buffer::new(smelt_edit::BufId(25), Default::default());
        let plan = projection.plan_projection(
            &lua,
            &mut transcript.history,
            80,
            ScrollTarget::visible_row(0),
            5,
        );
        let rows =
            projection.project_planned(&lua, &mut buf, &mut transcript.history, &theme, plan);
        let handle = projection
            .exact_row_tape_handle(rows)
            .expect("exact row tape handle");

        transcript.push(Block::Text {
            content: "after".into(),
        });
        projection.prepare_layout(&lua, &mut transcript.history, 80);

        assert!(projection
            .exact_row_tape_state(&lua, &transcript.history, handle, 80, 5)
            .is_none());
    }

    #[test]
    fn visible_projection_matches_fresh_after_markdown_table_growth() {
        let mut transcript = Transcript::new();
        transcript.push(Block::User {
            text: "show a table".into(),
            image_labels: vec![],
            command: false,
            sent_at_ms: None,
        });
        let mut parser = StreamParser::new();
        parser.append_streaming_text(
            &mut transcript.history,
            "| Name | Value |\n| --- | --- |\n| alpha |",
        );

        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();
        let mut buf = Buffer::new(smelt_edit::BufId(2), Default::default());
        projection.project(
            &mut buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_row(0),
            80,
        );

        parser.append_streaming_text(&mut transcript.history, " 1 |");
        projection.project(
            &mut buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_row(0),
            80,
        );

        let projected = snapshot(&buf);
        let fresh = project_fresh(&mut transcript.history);
        assert_eq!(projected, fresh);
    }

    #[test]
    fn visible_projection_rerenders_tool_state_changes() {
        let mut transcript = Transcript::new();
        transcript.push(Block::User {
            text: "run ls".into(),
            image_labels: vec![],
            command: false,
            sent_at_ms: None,
        });
        let mut parser = StreamParser::new();
        let invocation_id = next_invocation_id();
        parser.start_tool(
            &mut transcript.history,
            ToolStart {
                invocation_id,
                call_id: "call-1".into(),
                name: "bash".into(),
                summary: protocol::StyledLines::from_plain("ls"),
                args: std::collections::HashMap::new(),
                preview_output: None,
                called_at_ms: 0,
            },
            std::time::Instant::now(),
        );

        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();
        let mut buf = Buffer::new(smelt_edit::BufId(3), Default::default());
        projection.project(
            &mut buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_row(0),
            80,
        );
        let before = snapshot(&buf);

        parser.append_active_output_line(&mut transcript.history, invocation_id, "done".into());
        parser.set_active_status(
            &mut transcript.history,
            invocation_id,
            ToolStatus::Ok,
            std::time::Instant::now(),
        );
        projection.project(
            &mut buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_row(0),
            80,
        );

        let projected = snapshot(&buf);
        let fresh = project_fresh(&mut transcript.history);
        assert_ne!(projected, before);
        assert_eq!(projected, fresh);
    }

    #[test]
    fn lua_registered_groups_replace_adjacent_terminal_tools() {
        let lua = test_lua();
        let mut transcript = Transcript::new();
        let mut parser = StreamParser::new();
        push_tool(
            &mut parser,
            &mut transcript.history,
            "call-1",
            "first",
            ToolStatus::Ok,
        );
        push_tool(
            &mut parser,
            &mut transcript.history,
            "call-2",
            "second failed",
            ToolStatus::Err,
        );
        transcript.push(Block::Text {
            content: "after".into(),
        });
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();

        let before_group = projection.build_rows(&lua, &mut transcript.history, 80, &theme);
        assert!(before_group.iter().any(|line| line.contains("run_script")));
        assert!(!before_group.iter().any(|line| line.starts_with("group:")));

        register_terminal_tool_group(&lua, 2);
        let grouped = projection.build_rows(&lua, &mut transcript.history, 80, &theme);

        assert!(matches!(
            projection.transcript_scene.nodes.as_slice(),
            [crate::transcript_scene::RenderNode::Group(group), crate::transcript_scene::RenderNode::Block { .. }] if group.children.len() == 2
        ));
        assert!(grouped
            .iter()
            .any(|line| line == "group:terminal-tools:2:expanded"));
        for child_header in ["* run_script first", "* run_script second failed"] {
            assert!(
                grouped.iter().any(|line| {
                    line.strip_prefix(child_header)
                        .is_some_and(|invoked_at| !invoked_at.trim().is_empty())
                }),
                "missing invocation time after {child_header:?} in grouped rows: {grouped:?}"
            );
        }
        assert!(grouped.iter().any(|line| line == "after"));
    }

    #[test]
    fn grouped_child_content_append_reuses_compiled_sibling_layouts() {
        let lua = test_lua();
        register_terminal_tool_group(&lua, 2);
        let mut transcript = Transcript::new();
        let mut parser = StreamParser::new();
        let first_invocation = next_invocation_id();
        let second_invocation = next_invocation_id();
        for (invocation_id, call_id) in
            [(first_invocation, "call-1"), (second_invocation, "call-2")]
        {
            parser.start_tool(
                &mut transcript.history,
                ToolStart {
                    invocation_id,
                    call_id: call_id.into(),
                    name: "run_script".into(),
                    summary: protocol::StyledLines::from_plain(call_id),
                    args: std::collections::HashMap::new(),
                    preview_output: None,
                    called_at_ms: 0,
                },
                std::time::Instant::now(),
            );
            parser.append_active_output_line(
                &mut transcript.history,
                invocation_id,
                "seed output\n".into(),
            );
        }
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();
        let initial = projection.build_rows(&lua, &mut transcript.history, 80, &theme);
        assert!(
            initial.iter().any(|line| line.contains("seed output")),
            "missing retained tool output in grouped rows: {initial:?}"
        );
        projection.reset_counters();

        parser.append_active_output_line(
            &mut transcript.history,
            first_invocation,
            "unique continuation\n".into(),
        );
        let appended = projection.build_rows(&lua, &mut transcript.history, 80, &theme);

        assert!(
            appended
                .iter()
                .any(|line| line.contains("unique continuation")),
            "missing appended retained tool output in grouped rows: {appended:?}"
        );
        assert_eq!(projection.counters().layout_cache, 0);
    }

    #[test]
    fn group_min_threshold_keeps_original_blocks() {
        let lua = test_lua();
        register_terminal_tool_group(&lua, 3);
        let mut transcript = Transcript::new();
        let mut parser = StreamParser::new();
        push_tool(
            &mut parser,
            &mut transcript.history,
            "call-1",
            "first",
            ToolStatus::Ok,
        );
        push_tool(
            &mut parser,
            &mut transcript.history,
            "call-2",
            "second",
            ToolStatus::Ok,
        );
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();

        let rows = projection.build_rows(&lua, &mut transcript.history, 80, &theme);

        assert_eq!(projection.transcript_scene.nodes.len(), 2);
        assert!(projection
            .transcript_scene
            .nodes
            .iter()
            .all(|node| matches!(node, crate::transcript_scene::RenderNode::Block { .. })));
        assert!(!rows.iter().any(|line| line.starts_with("group:")));
        assert_eq!(
            rows.iter()
                .filter(|line| line.contains("run_script"))
                .count(),
            2
        );
    }

    #[test]
    fn non_matching_block_breaks_registered_groups() {
        let lua = test_lua();
        register_terminal_tool_group(&lua, 2);
        let mut transcript = Transcript::new();
        let mut parser = StreamParser::new();
        push_tool(
            &mut parser,
            &mut transcript.history,
            "call-1",
            "first",
            ToolStatus::Ok,
        );
        transcript.push(Block::Text {
            content: "between".into(),
        });
        push_tool(
            &mut parser,
            &mut transcript.history,
            "call-2",
            "second",
            ToolStatus::Ok,
        );
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();

        let rows = projection.build_rows(&lua, &mut transcript.history, 80, &theme);

        assert_eq!(projection.transcript_scene.nodes.len(), 3);
        assert!(projection
            .transcript_scene
            .nodes
            .iter()
            .all(|node| matches!(node, crate::transcript_scene::RenderNode::Block { .. })));
        assert!(!rows.iter().any(|line| line.starts_with("group:")));
        assert!(rows.iter().any(|line| line == "between"));
    }

    #[test]
    fn grouped_node_gap_uses_semantic_child_boundary() {
        let lua = test_lua();
        lua.lua
            .load(
                r#"
                smelt.transcript.groups.register({
                  name = "assistant-pair",
                  selector = { kind = "assistant" },
                  min = 2,
                  default_view = "expanded",
                })
                smelt.transcript.extend_renderer("test.assistant-pair", function(next, node, ctx)
                  if node.kind == "group" and node.name == "assistant-pair" then
                    return smelt.layout.text("assistant group")
                  end
                  return next(node, ctx)
                end)
                "#,
            )
            .exec()
            .expect("register assistant group");
        let mut transcript = Transcript::new();
        transcript.push(Block::Text {
            content: "first".into(),
        });
        transcript.push(Block::Text {
            content: "## heading".into(),
        });
        transcript.push(Block::CodeLine {
            content: "x".into(),
            lang: "rust".into(),
        });
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();

        let rows = projection.build_rows(&lua, &mut transcript.history, 80, &theme);

        assert_eq!(
            rows.as_ref(),
            &vec!["assistant group".to_string(), "x".to_string()]
        );
    }

    #[test]
    fn terminal_group_keeps_failed_child_in_order() {
        let lua = test_lua();
        register_terminal_tool_group(&lua, 2);
        let mut transcript = Transcript::new();
        let mut parser = StreamParser::new();
        push_tool(
            &mut parser,
            &mut transcript.history,
            "call-1",
            "ok child",
            ToolStatus::Ok,
        );
        push_tool(
            &mut parser,
            &mut transcript.history,
            "call-2",
            "failed child",
            ToolStatus::Err,
        );
        push_tool(
            &mut parser,
            &mut transcript.history,
            "call-3",
            "later ok",
            ToolStatus::Ok,
        );
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();

        let rows = projection.build_rows(&lua, &mut transcript.history, 80, &theme);

        assert!(matches!(
            projection.transcript_scene.nodes.as_slice(),
            [crate::transcript_scene::RenderNode::Group(group)] if group.children.len() == 3
        ));
        let child_rows: Vec<_> = rows
            .iter()
            .filter(|line| line.starts_with("* run_script "))
            .map(String::as_str)
            .collect();
        let expected_headers = [
            "* run_script ok child",
            "* run_script failed child",
            "* run_script later ok",
        ];
        assert_eq!(child_rows.len(), expected_headers.len());
        for (row, expected_header) in child_rows.iter().zip(expected_headers) {
            assert!(
                row.strip_prefix(expected_header)
                    .is_some_and(|invoked_at| !invoked_at.trim().is_empty()),
                "expected {expected_header:?} with an invocation time, got {row:?}"
            );
        }
    }

    #[test]
    fn collapsed_group_shows_complete_tool_headers_without_output() {
        let lua = test_lua();
        lua.lua
            .load(
                r#"
            smelt.transcript.groups.register({
              name = "shell", default_view = "collapsed",
              selector = { kind = "tool", names = { "run_script", "stop_process" } },
            })
            smelt.transcript.extend_renderer("header-probe", function(next, node, ctx)
              if ctx.part == "tool_header" then
                assert(node.kind == "tool")
                return smelt.layout.vbox({ smelt.layout.text("grouped " .. node.name), next(node, ctx) })
              end
              return next(node, ctx)
            end)
            smelt.transcript.extend_renderer("shell", function(next, node, ctx)
              if node.name == "shell" then
                assert(#node.tools == 2 and node.errors == 1)
                return smelt.layout.group_children({ part = "tool_header" })
              end
              return next(node, ctx)
            end, { part = "group_preview" })
        "#,
            )
            .exec()
            .unwrap();
        let mut transcript = Transcript::new();
        let command = format!("printf '{}'\necho last", "a".repeat(5000));
        push_named_tool(
            &mut transcript,
            "1",
            "run_script",
            &command,
            ToolStatus::Ok,
            tool_args(&[("command", &command)]),
        );
        push_named_tool(
            &mut transcript,
            "2",
            "stop_process",
            "proc_1",
            ToolStatus::Err,
            tool_args(&[("id", "proc_1")]),
        );
        let mut projection = TranscriptProjection::new();
        let theme = Theme::default();
        let rows = projection.build_rows(&lua, &mut transcript.history, 80, &theme);
        let text = rows.join("\n");
        assert!(text.contains("shell ×2 (1 error)"), "{text}");
        assert_eq!(text.matches("printf").count(), 1, "{text}");
        assert_eq!(text.matches("proc_1").count(), 1, "{text}");
        assert!(text.contains("grouped run_script"));
        assert!(text.contains("echo last"), "{text}");
        assert!(text.contains("stop_process proc_1"));
        assert!(!text.contains(" output"));
        let id = projection.transcript_scene.nodes[0].id();
        assert!(projection.fold_node(&transcript.history, id, FoldAction::Open));
        let expanded = projection.build_rows(&lua, &mut transcript.history, 80, &theme);
        assert!(expanded.join("\n").contains("proc_1 output"));
    }

    #[test]
    fn built_in_explore_group_replaces_adjacent_terminal_calls() {
        let lua = test_lua();
        install_read_file_renderer(&lua);
        let mut transcript = Transcript::new();
        push_named_tool(
            &mut transcript,
            "read-1",
            "read_file",
            "crates/core/src/transcript_model.rs",
            ToolStatus::Ok,
            tool_args(&[("file_path", "crates/core/src/transcript_model.rs")]),
        );
        push_named_tool(
            &mut transcript,
            "read-2",
            "read_file",
            "crates/tui/src/content/display_layout.rs",
            ToolStatus::Ok,
            tool_args(&[("file_path", "crates/tui/src/content/display_layout.rs")]),
        );
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();

        let rows = projection.build_rows(&lua, &mut transcript.history, 80, &theme);

        assert!(matches!(
            projection.transcript_scene.nodes.as_slice(),
            [crate::transcript_scene::RenderNode::Group(group)] if group.name == "explore" && group.children.len() == 2
        ));
        assert!(
            rows.iter().any(|line| line.trim_end() == "* explore ×2"),
            "rows: {rows:?}"
        );
        assert!(rows
            .iter()
            .any(|line| line == "  read_file crates/core/src/transcript_model.rs"));
        assert!(rows
            .iter()
            .any(|line| line == "  read_file crates/tui/src/content/display_layout.rs"));

        let group_id = projection.transcript_scene.nodes[0].id();
        assert!(projection.fold_node(&transcript.history, group_id, FoldAction::Open));
        let expanded = projection.build_rows(&lua, &mut transcript.history, 80, &theme);
        assert!(
            expanded.iter().any(|line| line.contains("* read_file")),
            "expanded rows: {expanded:?}"
        );
        assert!(
            expanded.iter().any(|line| line.trim() == "1 lines"),
            "expanded rows: {expanded:?}"
        );
        assert!(!expanded.iter().any(|line| line.contains(" output")));
        assert!(projection.fold_node_at_row(
            &lua,
            &mut transcript.history,
            80,
            FoldAtRow {
                row: 2,
                action: FoldAction::Toggle,
                activation: FoldActivation::AnyNodeRow,
            },
        ));
        let collapsed = projection.build_rows(&lua, &mut transcript.history, 80, &theme);
        assert!(collapsed
            .iter()
            .any(|line| line.trim_end() == "* explore ×2"));
        assert!(!collapsed.iter().any(|line| line == "  2 lines"));
    }

    #[test]
    fn built_in_tool_group_collapsed_list_shows_tail() {
        let lua = test_lua();
        install_read_file_renderer(&lua);
        let mut transcript = Transcript::new();
        for i in 1..=6 {
            let path = format!("file-{i}.rs");
            push_named_tool(
                &mut transcript,
                &format!("read-{i}"),
                "read_file",
                &path,
                ToolStatus::Ok,
                tool_args(&[("file_path", &path)]),
            );
        }
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();

        let rows = projection.build_rows(&lua, &mut transcript.history, 80, &theme);

        assert!(rows.iter().any(|line| line.trim_end() == "* explore ×6"));
        assert!(rows.iter().any(|line| line == "  … 1 above"));
        assert!(!rows.iter().any(|line| line == "  read_file file-1.rs"));
        for i in 2..=6 {
            assert!(
                rows.iter()
                    .any(|line| line == &format!("  read_file file-{i}.rs")),
                "rows: {rows:?}"
            );
        }
    }

    #[test]
    fn grouped_children_remain_in_semantic_block_layout() {
        let lua = test_lua();
        install_read_file_renderer(&lua);
        let mut transcript = Transcript::new();
        push_named_tool(
            &mut transcript,
            "read-1",
            "read_file",
            "crates/core/src/transcript_model.rs",
            ToolStatus::Ok,
            tool_args(&[("file_path", "crates/core/src/transcript_model.rs")]),
        );
        push_named_tool(
            &mut transcript,
            "read-2",
            "read_file",
            "crates/tui/src/content/display_layout.rs",
            ToolStatus::Ok,
            tool_args(&[("file_path", "crates/tui/src/content/display_layout.rs")]),
        );
        let first = transcript.history.window()[0];
        let second = transcript.history.window()[1];
        let mut projection = TranscriptProjection::new();

        let layout = projection.materialize_block_layout(&lua, &mut transcript.history, 80);
        let search_layout = projection.materialize_search_layout(&lua, &mut transcript.history, 80);

        assert!(matches!(
            projection.transcript_scene.nodes.as_slice(),
            [crate::transcript_scene::RenderNode::Group(group)] if group.name == "explore" && group.child_ids().collect::<Vec<_>>() == [first, second]
        ));
        assert_eq!(layout.len(), 2);
        assert_eq!(layout[0].0, first);
        assert_eq!(layout[1].0, second);
        assert_eq!(layout[0].1, layout[1].1);
        assert_eq!(layout[0].2, layout[1].2);
        assert!(layout[0].2 > 0);
        assert_eq!(search_layout.entries.len(), 1);
        assert_eq!(search_layout.entries[0].block_ids, vec![first, second]);
        assert_eq!(search_layout.entries[0].first_row, layout[0].1);
        assert_eq!(search_layout.entries[0].rows, layout[0].2);
    }

    #[test]
    fn built_in_explore_group_mixes_adjacent_tools() {
        let lua = test_lua();
        let mut transcript = Transcript::new();
        push_named_tool(
            &mut transcript,
            "read-1",
            "read_file",
            "src/lib.rs",
            ToolStatus::Ok,
            tool_args(&[("file_path", "src/lib.rs")]),
        );
        push_named_tool(
            &mut transcript,
            "grep-1",
            "grep",
            "RenderNode",
            ToolStatus::Ok,
            tool_args(&[("pattern", "RenderNode")]),
        );
        push_named_tool(
            &mut transcript,
            "glob-1",
            "glob",
            "**/*.rs",
            ToolStatus::Ok,
            tool_args(&[("pattern", "**/*.rs")]),
        );
        push_named_tool(
            &mut transcript,
            "outline-1",
            "outline",
            "src/lib.rs",
            ToolStatus::Ok,
            tool_args(&[("file_path", "src/lib.rs")]),
        );
        push_named_tool(
            &mut transcript,
            "symbol-1",
            "find_symbol",
            "RenderNode",
            ToolStatus::Ok,
            tool_args(&[("query", "RenderNode")]),
        );
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();

        let rows = projection.build_rows(&lua, &mut transcript.history, 80, &theme);

        assert!(matches!(
            projection.transcript_scene.nodes.as_slice(),
            [crate::transcript_scene::RenderNode::Group(group)]
                if group.name == "explore" && group.children.len() == 5
        ));
        assert!(rows.iter().any(|line| line.trim_end() == "* explore ×5"));
        assert!(rows.iter().any(|line| line == "  read_file src/lib.rs"));
        assert!(rows.iter().any(|line| line == "  grep \"RenderNode\""));
        assert!(rows.iter().any(|line| line == "  glob **/*.rs"));
        assert!(rows.iter().any(|line| line == "  outline src/lib.rs"));
        assert!(rows.iter().any(|line| line == "  find_symbol RenderNode"));
    }

    #[test]
    fn built_in_lsp_group_mixes_adjacent_semantic_tools() {
        let lua = test_lua();
        let mut transcript = Transcript::new();
        let names = [
            "inspect_symbol",
            "inspect_symbol_at",
            "find_definition",
            "find_references",
            "diagnostics",
        ];
        for (index, name) in names.iter().copied().enumerate() {
            push_named_tool(
                &mut transcript,
                &format!("lsp-{index}"),
                name,
                name,
                ToolStatus::Ok,
                tool_args(&[]),
            );
        }
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();

        let rows = projection.build_rows(&lua, &mut transcript.history, 80, &theme);

        assert!(matches!(
            projection.transcript_scene.nodes.as_slice(),
            [crate::transcript_scene::RenderNode::Group(group)]
                if group.name == "lsp" && group.children.len() == 5
        ));
        assert!(rows.iter().any(|line| line.trim_end() == "* lsp ×5"));
        for name in names {
            assert!(rows.iter().any(|line| line == &format!("  {name}")));
        }
    }

    #[test]
    fn built_in_tool_groups_leave_lsp_status_and_renames_standalone() {
        let lua = test_lua();
        let mut transcript = Transcript::new();
        for (index, name) in ["language_server_status", "preview_rename", "rename_symbol"]
            .into_iter()
            .enumerate()
        {
            push_named_tool(
                &mut transcript,
                &format!("standalone-{index}"),
                name,
                name,
                ToolStatus::Ok,
                tool_args(&[]),
            );
        }
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();

        projection.build_rows(&lua, &mut transcript.history, 80, &theme);

        assert_eq!(projection.transcript_scene.nodes.len(), 3);
        assert!(projection
            .transcript_scene
            .nodes
            .iter()
            .all(|node| matches!(node, crate::transcript_scene::RenderNode::Block { .. })));
    }

    #[test]
    fn built_in_explore_group_includes_mixed_pending_calls() {
        let lua = test_lua();
        let mut transcript = Transcript::new();
        push_named_tool(
            &mut transcript,
            "read-1",
            "read_file",
            "a.rs",
            ToolStatus::Ok,
            tool_args(&[("file_path", "a.rs")]),
        );
        push_named_tool(
            &mut transcript,
            "grep-1",
            "grep",
            "needle",
            ToolStatus::Ok,
            tool_args(&[("pattern", "needle")]),
        );
        push_named_tool(
            &mut transcript,
            "read-pending",
            "read_file",
            "b.rs",
            ToolStatus::Pending,
            tool_args(&[("file_path", "b.rs")]),
        );
        push_named_tool(
            &mut transcript,
            "read-2",
            "read_file",
            "c.rs",
            ToolStatus::Ok,
            tool_args(&[("file_path", "c.rs")]),
        );
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();

        let rows = projection.build_rows(&lua, &mut transcript.history, 80, &theme);

        assert!(matches!(
            projection.transcript_scene.nodes.as_slice(),
            [crate::transcript_scene::RenderNode::Group(group)]
                if group.name == "explore" && group.children.len() == 4
        ));
        assert!(rows.iter().any(|line| line.starts_with("* explore ×4")));
    }

    #[test]
    fn built_in_tool_group_summary_surfaces_errors_and_denials() {
        let lua = test_lua();
        let mut transcript = Transcript::new();
        push_named_tool(
            &mut transcript,
            "read-1",
            "read_file",
            "ok.rs",
            ToolStatus::Ok,
            tool_args(&[("file_path", "ok.rs")]),
        );
        push_named_tool(
            &mut transcript,
            "read-2",
            "read_file",
            "err.rs",
            ToolStatus::Err,
            tool_args(&[("file_path", "err.rs")]),
        );
        push_named_tool(
            &mut transcript,
            "read-3",
            "read_file",
            "denied.rs",
            ToolStatus::Denied,
            tool_args(&[("file_path", "denied.rs")]),
        );
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();

        let rows = projection.build_rows(&lua, &mut transcript.history, 80, &theme);

        assert!(matches!(
            projection.transcript_scene.nodes.as_slice(),
            [crate::transcript_scene::RenderNode::Group(group)] if group.name == "explore" && group.children.len() == 3
        ));
        assert!(
            rows.iter()
                .any(|line| line.trim_end() == "* explore ×3 (1 error, 1 denied)"),
            "rows: {rows:?}"
        );
        assert!(rows.iter().any(|line| line == "  read_file err.rs"));
    }

    #[test]
    fn built_in_process_group_counts_every_failed_process() {
        let lua = test_lua();
        let mut transcript = Transcript::new();
        transcript.push(Block::Delivery {
            text: "Background process 1 finished successfully.".into(),
            body: None,
            event: protocol::DeliveryEvent::process_ended(
                "1",
                Some(0),
                protocol::JobTermination::Exited,
            ),
        });
        transcript.push(Block::Delivery {
            text: "Background process 2 exited with code 7.".into(),
            body: None,
            event: protocol::DeliveryEvent::process_ended(
                "2",
                Some(7),
                protocol::JobTermination::Exited,
            ),
        });
        transcript.push(Block::Delivery {
            text: "Background process 3 was terminated after an out-of-memory event.".into(),
            body: None,
            event: protocol::DeliveryEvent::process_ended(
                "3",
                None,
                protocol::JobTermination::OutOfMemory,
            ),
        });
        transcript.push(Block::Delivery {
            text: "untyped process note".into(),
            event: protocol::DeliveryEvent::Notice,
            body: None,
        });
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();

        let rows = projection.build_rows(&lua, &mut transcript.history, 80, &theme);

        assert!(matches!(
            projection.transcript_scene.nodes.as_slice(),
            [
                crate::transcript_scene::RenderNode::Group(group),
                crate::transcript_scene::RenderNode::Block { .. },
            ] if group.name == "processes" && group.children.len() == 3
        ));
        assert!(
            rows.iter()
                .any(|line| line == "background processes finished: 3, 2 failed: 2, 3"),
            "{rows:?}"
        );
        assert!(rows.iter().any(|line| line == "untyped process note"));
    }

    #[test]
    fn visible_projection_resolves_scroll_top_from_semantic_anchor_after_prefix_changes() {
        let transcript = Transcript::new();
        let mut projection = TranscriptProjection::new();
        let layout_key = base_layout_key(80);
        projection.measurements.active.nodes = vec![
            TranscriptHeightNode {
                id: RenderNodeId::Block(BlockId::new(1)),
                key: layout_key,
                estimated_height: 100,
                exact_height: None,
            },
            TranscriptHeightNode {
                id: RenderNodeId::Block(BlockId::new(2)),
                key: layout_key,
                estimated_height: 10,
                exact_height: None,
            },
        ];
        projection.measurements.active.rebuild_prefix_rows();

        let anchor = projection
            .measurements
            .active
            .scroll_anchor_at_row(105)
            .expect("row lands in second node before measurements change");
        projection.measurements.active.nodes[0].exact_height = Some(1);
        projection.measurements.active.rebuild_prefix_rows();

        let request = ProjectionRequest {
            key: ProjectKey {
                generation: 0,
                width: 80,
                renderer_generation: 0,
                render_env_key: 0,
                presentation_generation: 0,
                row_generation: 0,
                mode: ProjectionMode::Visible { viewport_rows: 3 },
            },
            target: ResolvedProjectionTarget {
                requested: ScrollTarget::visible_row(105),
                anchor: Some(anchor),
            },
            viewport_rows: 3,
        };
        let plan = projection.plan_projection_from_prepared(&transcript.history, &request);

        assert_eq!(plan.scroll_top, 6);
        assert_eq!(plan.node_range(), 1..2);
    }

    #[test]
    fn visible_projection_honors_requested_row_when_prefix_measurements_shrink() {
        let lua = test_lua();
        lua.lua
            .load(
                r#"
                require("smelt.transcript")
                smelt.transcript.extend_renderer("semantic-anchor-test", function(next, block, ctx)
                  if block.kind == "tool" and block.name == "prefix_short" then
                    return smelt.layout.text("prefix exact row")
                  end
                  if block.kind == "tool" and block.name == "target_rows" then
                    return smelt.layout.content(block.output.content_id, { format = "text" })
                  end
                  return next(block, ctx)
                end)
                "#,
            )
            .exec()
            .expect("register semantic anchor renderer");
        let theme = Theme::default();
        let mut transcript = Transcript::new();
        let prefix_output = (0..120)
            .map(|i| format!("prefix estimated row {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        transcript.push_tool_call(
            Block::ToolCall {
                call_id: "prefix".into(),
                name: "prefix_short".into(),
                summary: protocol::StyledLines::from_plain("prefix"),
                args: std::collections::HashMap::new().into(),
            },
            ToolState {
                status: ToolStatus::Ok,
                elapsed: None,
                called_at_ms: None,
                elapsed_active: false,
                output: Some(Box::new(ToolOutput {
                    content: prefix_output.into(),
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
        let target_output = (0..60)
            .map(|i| format!("target row {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        transcript.push_tool_call(
            Block::ToolCall {
                call_id: "target".into(),
                name: "target_rows".into(),
                summary: protocol::StyledLines::from_plain("target"),
                args: std::collections::HashMap::new().into(),
            },
            ToolState {
                status: ToolStatus::Ok,
                elapsed: None,
                called_at_ms: None,
                elapsed_active: false,
                output: Some(Box::new(ToolOutput {
                    content: target_output.into(),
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
        let target = transcript.history.window()[1];
        let mut projection = TranscriptProjection::new();
        let mut buf = Buffer::new(smelt_edit::BufId(103), Default::default());

        let rows = project_with_lua(
            &mut projection,
            &lua,
            &mut buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_row(125),
            40,
        );

        let target_layout = projection
            .visible_block_layout()
            .find(|(id, _, _)| *id == target)
            .expect("target block is materialized");
        assert!(
            rows.clamped_scroll >= target_layout.1
                && rows.clamped_scroll < target_layout.1.saturating_add(target_layout.2),
            "scroll top should remain in the target block after prefix exactification"
        );
        let top_line = buf
            .get_line((rows.clamped_scroll - rows.row_base) as usize)
            .expect("visible top row");
        assert_eq!(top_line, "target row 20");
        assert!(
            rows.total_rows < 125,
            "the requested numeric row should be clamped against exact heights"
        );
    }

    #[test]
    fn visible_projection_converges_after_many_large_estimate_corrections() {
        let lua = test_lua();
        lua.lua
            .load(
                r#"
                require("smelt.transcript")
                smelt.transcript.extend_renderer("many-estimate-corrections", function(next, block, ctx)
                  if block.kind == "tool" and block.name == "estimated_large_exact_short" then
                    return smelt.layout.text("exact row " .. block.call_id)
                  end
                  return next(block, ctx)
                end)
                "#,
            )
            .exec()
            .expect("register estimate correction renderer");
        let theme = Theme::default();
        let mut transcript = Transcript::new();
        let estimated_large_output = "estimated row\n".repeat(7_500);
        for index in 0..20 {
            transcript.push_tool_call(
                Block::ToolCall {
                    call_id: format!("short-{index}"),
                    name: "estimated_large_exact_short".into(),
                    summary: protocol::StyledLines::from_plain(format!("short {index}")),
                    args: std::collections::HashMap::new().into(),
                },
                ToolState {
                    status: ToolStatus::Ok,
                    elapsed: None,
                    called_at_ms: None,
                    elapsed_active: false,
                    output: Some(Box::new(ToolOutput {
                        content: estimated_large_output.clone().into(),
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
        let mut projection = TranscriptProjection::new();
        let mut buf = Buffer::new(smelt_edit::BufId(104), Default::default());

        let rows = project_with_lua(
            &mut projection,
            &lua,
            &mut buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_row(66_515),
            13,
        );

        assert!(rows.materialized_rows > 0);
        assert!(rows.clamped_scroll >= rows.row_base);
        assert!(
            rows.clamped_scroll.saturating_add(13)
                <= rows.row_base.saturating_add(rows.materialized_rows)
        );
        let planning_passes = projection.counters().projection_planning_passes;
        assert!(
            planning_passes > 8,
            "fixture must exercise more than the old arbitrary pass cap"
        );
        assert!(
            planning_passes <= 21,
            "planning exceeded one progress pass per node plus convergence: {planning_passes}"
        );
    }

    #[test]
    fn search_layout_uses_estimates_without_measuring_every_block() {
        let mut transcript = Transcript::new();
        for i in 0..100 {
            transcript.push(Block::Text {
                content: format!("line {i} alpha").into(),
            });
        }
        let mut projection = TranscriptProjection::new();

        let layout = projection.materialize_search_layout(&test_lua(), &mut transcript.history, 80);

        assert_eq!(layout.entries.len(), 100);
        assert!(layout.entries.iter().any(|entry| entry.first_row > 0));
        let counters = projection.counters();
        assert_eq!(counters.full_row_builds, 0);
        assert_eq!(counters.layout_cache, 0);
        assert_eq!(counters.exact_height_measured_blocks, 0);

        projection.reset_counters();
        let candidate_layout = projection.materialize_search_layout_for_blocks(
            &test_lua(),
            &mut transcript.history,
            80,
            &[3, 77],
        );
        assert_eq!(candidate_layout.entries.len(), 2);
        assert_eq!(candidate_layout.entries[0].block_ids, vec![BlockId::new(3)]);
        assert_eq!(
            candidate_layout.entries[1].block_ids,
            vec![BlockId::new(77)]
        );
        let counters = projection.counters();
        assert_eq!(counters.full_row_builds, 0);
        assert_eq!(counters.layout_cache, 2);
        assert_eq!(counters.exact_height_measured_blocks, 2);
    }

    #[test]
    fn build_rows_materializes_full_transcript() {
        let mut transcript = Transcript::new();
        for i in 0..100 {
            transcript.push(Block::Text {
                content: format!("line {i}").into(),
            });
        }
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();

        let rows = projection.build_rows(&test_lua(), &mut transcript.history, 80, &theme);

        assert!(rows.iter().any(|line| line == "line 99"));
        assert!(rows.iter().any(|line| line == "line 0"));
        let counters = projection.counters();
        assert_eq!(counters.full_row_builds, 1);
        assert_eq!(counters.layout_cache, 100);
        assert_eq!(counters.exact_height_measured_blocks, 100);

        projection.reset_counters();
        let cached = projection.build_rows(&test_lua(), &mut transcript.history, 80, &theme);
        assert_eq!(cached.len(), rows.len());
        assert_eq!(
            projection.counters(),
            TranscriptProjectionCounters::default()
        );
    }

    #[test]
    fn exact_total_rows_measures_without_building_full_rows() {
        let mut transcript = Transcript::new();
        for i in 0..100 {
            transcript.push(Block::Text {
                content: format!("line {i}").into(),
            });
        }
        let mut projection = TranscriptProjection::new();

        let total = projection.exact_total_rows(&test_lua(), &mut transcript.history, 80);

        assert_eq!(total, 199);
        let counters = projection.counters();
        assert_eq!(counters.full_row_builds, 0);
        assert_eq!(counters.layout_cache, 100);
        assert_eq!(counters.exact_height_measured_blocks, 100);

        projection.reset_counters();
        assert_eq!(
            projection.exact_total_rows(&test_lua(), &mut transcript.history, 80),
            total
        );
        assert_eq!(
            projection.counters(),
            TranscriptProjectionCounters::default(),
            "repeated exact row-count queries should use the exact height index"
        );
    }

    #[test]
    fn tool_state_changes_invalidate_measured_rows() {
        let mut transcript = Transcript::new();
        let mut parser = StreamParser::new();
        let invocation_id = next_invocation_id();
        parser.start_tool(
            &mut transcript.history,
            ToolStart {
                invocation_id,
                call_id: "call-1".into(),
                name: "bash".into(),
                summary: protocol::StyledLines::from_plain("echo hi"),
                args: std::collections::HashMap::new(),
                preview_output: None,
                called_at_ms: 0,
            },
            std::time::Instant::now(),
        );
        let mut projection = TranscriptProjection::new();
        let pending_total = projection.exact_total_rows(&test_lua(), &mut transcript.history, 80);

        for line in ["first", "second", "third"] {
            parser.append_active_output_line(
                &mut transcript.history,
                invocation_id,
                line.to_string(),
            );
        }
        parser.set_active_status(
            &mut transcript.history,
            invocation_id,
            ToolStatus::Ok,
            std::time::Instant::now(),
        );
        projection.reset_counters();

        let finished_total = projection.exact_total_rows(&test_lua(), &mut transcript.history, 80);

        assert!(
            finished_total > pending_total,
            "finished tool output should add measured rows"
        );
        assert!(
            projection.counters().exact_height_measured_blocks > 0,
            "state changes must force row heights to be measured again"
        );
    }

    #[test]
    fn code_line_heights_measure_without_rendering_syntax() {
        let mut transcript = Transcript::new();
        for _ in 0..3 {
            transcript.push(Block::CodeLine {
                content: "x".repeat(40),
                lang: "rust".into(),
            });
        }
        let mut projection = TranscriptProjection::new();

        let total = projection.exact_total_rows(&test_lua(), &mut transcript.history, 10);

        assert_eq!(total, 12);
        assert_eq!(projection.layout_cache_len(), 3);
        let counters = projection.counters();
        assert_eq!(counters.full_row_builds, 0);
        assert_eq!(counters.layout_cache, 3);
        assert_eq!(counters.exact_height_measured_blocks, 3);
    }

    #[test]
    fn exact_total_rows_keeps_layout_cache_width_independent() {
        let mut projection = TranscriptProjection::new();
        let block_count = 537;
        let mut transcript = Transcript::new();
        for i in 0..block_count {
            transcript.push(Block::Text {
                content: format!("line {i}").into(),
            });
        }

        let total = projection.exact_total_rows(&test_lua(), &mut transcript.history, 80);

        assert_eq!(total, (block_count as RowIndex).saturating_mul(2) - 1);
        assert_eq!(projection.layout_cache_len(), block_count);
        let counters = projection.counters();
        assert_eq!(counters.full_row_builds, 0);
        assert_eq!(counters.layout_cache, block_count);
        assert_eq!(counters.exact_height_measured_blocks, block_count);

        projection.reset_counters();
        let total_narrow = projection.exact_total_rows(&test_lua(), &mut transcript.history, 40);
        assert!(total_narrow >= total);
        let counters = projection.counters();
        assert_eq!(counters.full_row_builds, 0);
        assert_eq!(
            counters.layout_cache, 0,
            "display layouts are width-independent and should not be recompiled"
        );
        assert_eq!(
            counters.exact_height_measured_blocks, block_count,
            "width change must remeasure all block heights"
        );
    }

    #[test]
    fn theme_invalidation_preserves_exact_measurements() {
        let lua = test_lua();
        let mut projection = TranscriptProjection::new();
        let mut transcript = Transcript::new();
        for i in 0..128 {
            transcript.push(Block::Text {
                content: format!("line {i} {}", "x".repeat(64)).into(),
            });
        }

        let total = projection.exact_total_rows(&lua, &mut transcript.history, 40);
        assert!(total > 0);
        projection.reset_counters();

        projection.invalidate_theme();
        assert_eq!(
            projection.exact_total_rows(&lua, &mut transcript.history, 40),
            total
        );
        assert_eq!(
            projection.counters().exact_height_measured_blocks,
            0,
            "theme changes must not discard exact row measurements"
        );
    }

    #[test]
    fn width_revisit_reuses_cached_exact_measurements() {
        let lua = test_lua();
        let mut projection = TranscriptProjection::new();
        let mut transcript = Transcript::new();
        for i in 0..128 {
            transcript.push(Block::Text {
                content: format!("line {i} {}", "x".repeat(64)).into(),
            });
        }

        let wide_total = projection.exact_total_rows(&lua, &mut transcript.history, 80);
        let narrow_total = projection.exact_total_rows(&lua, &mut transcript.history, 40);
        assert!(narrow_total >= wide_total);
        projection.reset_counters();

        assert_eq!(
            projection.exact_total_rows(&lua, &mut transcript.history, 80),
            wide_total
        );
        assert_eq!(
            projection.counters().exact_height_measured_blocks,
            0,
            "revisiting a measured width should hydrate the exact row index from memory"
        );
    }

    #[test]
    fn visible_width_change_remeasures_only_visible_window() {
        let mut projection = TranscriptProjection::new();
        let block_count = 512;
        let mut transcript = Transcript::new();
        for i in 0..block_count {
            transcript.push(Block::Text {
                content: format!("block {i} {}", "wrapped text ".repeat(12)).into(),
            });
        }
        let theme = Theme::default();
        let mut buf = Buffer::new(smelt_edit::BufId(31), Default::default());

        projection.exact_total_rows(&test_lua(), &mut transcript.history, 80);
        projection.project(
            &mut buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_tail(),
            12,
        );
        projection.reset_counters();

        let out = projection.project(
            &mut buf,
            &mut transcript.history,
            40,
            &theme,
            ScrollTarget::visible_tail(),
            12,
        );

        assert!(buf.lines().iter().any(|line| line.contains("block 511")));
        assert!(out.materialized_rows <= 24);
        let counters = projection.counters();
        assert!(
            counters.exact_height_measured_blocks < block_count / 8,
            "visible width change should not remeasure every block: {counters:?}"
        );
        assert_eq!(
            counters.layout_cache, 0,
            "display layouts are width-independent across visible width changes"
        );
    }

    #[test]
    fn incremental_row_index_only_measures_appended_blocks() {
        let mut projection = TranscriptProjection::new();
        let mut transcript = Transcript::new();
        for i in 0..50 {
            transcript.push(Block::Text {
                content: format!("line {i}").into(),
            });
        }

        let total = projection.exact_total_rows(&test_lua(), &mut transcript.history, 80);
        assert_eq!(total, 99);
        let first_counters = projection.counters();
        assert_eq!(first_counters.exact_height_measured_blocks, 50);

        projection.reset_counters();
        for i in 50..100 {
            transcript.push(Block::Text {
                content: format!("line {i}").into(),
            });
        }
        let total_after = projection.exact_total_rows(&test_lua(), &mut transcript.history, 80);
        assert_eq!(total_after, 199);
        let second_counters = projection.counters();
        assert_eq!(
            second_counters.exact_height_measured_blocks, 50,
            "only appended blocks should be measured"
        );
        assert_eq!(
            second_counters.layout_cache, 50,
            "only appended blocks should be compiled"
        );
    }

    #[test]
    fn streaming_append_updates_retained_tail_without_recompiling() {
        let lua = test_lua();
        let mut transcript = Transcript::new();
        for i in 0..500 {
            transcript.push(Block::Text {
                content: format!("history line {i}").into(),
            });
        }
        transcript.push(Block::User {
            text: "continue".into(),
            image_labels: Vec::new(),
            command: false,
            sent_at_ms: None,
        });
        let mut parser = StreamParser::new();
        parser.append_streaming_text(&mut transcript.history, "streaming response\n");

        let mut projection = TranscriptProjection::new();
        projection.exact_total_rows(&lua, &mut transcript.history, 80);
        let initial_ids = projection.transcript_scene.ids().collect::<Vec<_>>();
        let initial_keys = projection
            .measurements
            .active
            .nodes
            .iter()
            .map(|node| node.key)
            .collect::<Vec<_>>();
        let tail_index = initial_ids.len().saturating_sub(1);
        projection.reset_counters();

        parser.append_streaming_text(&mut transcript.history, "more text\n");
        projection.exact_total_rows(&lua, &mut transcript.history, 80);

        let counters = projection.counters();
        assert_eq!(
            projection.transcript_scene.ids().collect::<Vec<_>>(),
            initial_ids
        );
        assert_eq!(
            projection.measurements.active.nodes.len(),
            initial_keys.len()
        );
        for (index, node) in projection.measurements.active.nodes.iter().enumerate() {
            if index != tail_index {
                assert_eq!(node.key, initial_keys[index]);
            }
        }
        assert_ne!(
            projection.measurements.active.nodes[tail_index].key,
            initial_keys[tail_index]
        );
        assert_eq!(counters.layout_cache, 0);
        assert_eq!(counters.exact_height_measured_blocks, 1);
    }

    #[test]
    fn finalized_streaming_text_uses_custom_renderer() {
        let lua = test_lua();
        lua.lua
            .load(
                r#"
                smelt.transcript.set_renderer(function(block, ctx)
                  if block.kind == "assistant" then
                    return smelt.layout.gutter(
                      smelt.layout.content(block.content_id, { format = "markdown" }),
                      { text = "custom:" }
                    )
                  end
                  return smelt.transcript.defaults.render(block, ctx)
                end)
                "#,
            )
            .exec()
            .expect("set renderer");
        let mut transcript = Transcript::new();
        transcript.push(Block::User {
            text: "continue".into(),
            image_labels: Vec::new(),
            command: false,
            sent_at_ms: None,
        });
        let mut parser = StreamParser::new();
        parser.append_streaming_text(&mut transcript.history, "streaming response\n");
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();
        let mut buf = Buffer::new(smelt_edit::BufId(102), Default::default());

        project_with_lua(
            &mut projection,
            &lua,
            &mut buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_tail(),
            20,
        );
        assert!(snapshot(&buf)
            .iter()
            .any(|row| row.line.contains("streaming response")));
        assert!(!snapshot(&buf)
            .iter()
            .any(|row| row.line.contains("custom:")));

        parser.flush_streaming_text(&mut transcript.history);
        projection.reset_counters();
        project_with_lua(
            &mut projection,
            &lua,
            &mut buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_tail(),
            20,
        );

        let final_rows = snapshot(&buf);
        assert!(
            final_rows
                .iter()
                .any(|row| row.line.contains("custom:streaming response")),
            "final rows: {final_rows:#?}"
        );
        assert_eq!(projection.counters().layout_cache, 1);
    }

    #[test]
    fn incremental_row_index_remeasures_rewritten_block_and_successor() {
        let mut projection = TranscriptProjection::new();
        let mut transcript = Transcript::new();
        for i in 0..50 {
            transcript.push(Block::Text {
                content: format!("line {i}").into(),
            });
        }
        projection.exact_total_rows(&test_lua(), &mut transcript.history, 80);
        projection.reset_counters();

        transcript.history.rewrite(
            transcript.history.window()[10],
            Block::Text {
                content: "rewritten block with different height".into(),
            },
        );
        projection.exact_total_rows(&test_lua(), &mut transcript.history, 80);

        let counters = projection.counters();
        assert_eq!(
            counters.exact_height_measured_blocks, 2,
            "same-order rewrite should remeasure the changed block and following gap: {counters:?}"
        );
        assert_eq!(counters.layout_cache, 1);
    }

    #[test]
    fn incremental_row_index_rebuilds_when_order_prefix_changes() {
        let mut projection = TranscriptProjection::new();
        let mut transcript = Transcript::new();
        for i in 0..50 {
            transcript.push(Block::Text {
                content: format!("line {i}").into(),
            });
        }
        projection.exact_total_rows(&test_lua(), &mut transcript.history, 80);
        projection.reset_counters();

        let removed = transcript.history.window()[10];
        transcript.remove_block(removed);
        projection.exact_total_rows(&test_lua(), &mut transcript.history, 80);

        let counters = projection.counters();
        assert!(
            counters.exact_height_measured_blocks >= 39,
            "order-prefix change should force a rebuild from the changed point: {counters:?}"
        );
    }

    #[test]
    fn range_rows_reuse_exact_height_index_without_full_rows() {
        let mut transcript = Transcript::new();
        for i in 0..100 {
            transcript.push(Block::Text {
                content: format!("line {i}").into(),
            });
        }
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();
        assert_eq!(
            projection.exact_total_rows(&test_lua(), &mut transcript.history, 80),
            199
        );

        projection.reset_counters();
        let rows = projection.display_rows_for_range(
            &test_lua(),
            &mut transcript.history,
            80,
            &theme,
            150..153,
        );

        let text: Vec<_> = rows.rows.iter().map(|row| row.text.as_str()).collect();
        assert_eq!(text, vec!["line 75", "", "line 76"]);
        let counters = projection.counters();
        assert_eq!(counters.full_row_builds, 0);
        assert_eq!(counters.layout_cache, 0);
        assert_eq!(counters.exact_height_measured_blocks, 0);
        assert!(
            counters.range_materialized_blocks < transcript.history.window().len(),
            "range rows should materialize only intersecting blocks, got {counters:?}"
        );
    }

    #[test]
    fn copy_range_treats_doc_columns_as_bytes_for_multibyte_text() {
        let mut transcript = Transcript::new();
        let content = "alpha ’ beta gamma";
        transcript.push(Block::Text {
            content: content.into(),
        });
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();

        let copied = projection.copy_range(
            &test_lua(),
            &mut transcript.history,
            80,
            &theme,
            DocRange {
                start: smelt_edit::DocPosition {
                    row: 0,
                    byte_col: "alpha ’ ".len(),
                },
                end: smelt_edit::DocPosition {
                    row: 0,
                    byte_col: "alpha ’ beta".len(),
                },
            },
            BlockMarkdown::default(),
        );

        assert_eq!(copied.clipboard, "beta");
        assert_eq!(copied.kill_ring.text(), "beta");
    }

    #[test]
    fn copy_range_reuses_exact_height_index_without_full_rows() {
        let mut transcript = Transcript::new();
        for i in 0..100 {
            transcript.push(Block::Text {
                content: format!("line {i}").into(),
            });
        }
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();
        assert_eq!(
            projection.exact_total_rows(&test_lua(), &mut transcript.history, 80),
            199
        );

        projection.reset_counters();
        let copied = projection.copy_range(
            &test_lua(),
            &mut transcript.history,
            80,
            &theme,
            DocRange {
                start: smelt_edit::DocPosition {
                    row: 150,
                    byte_col: 0,
                },
                end: smelt_edit::DocPosition {
                    row: 150,
                    byte_col: "line 75".len(),
                },
            },
            BlockMarkdown::default(),
        );

        assert_eq!(copied.clipboard, "line 75");
        assert_eq!(copied.kill_ring.text(), "line 75");
        let counters = projection.counters();
        assert_eq!(counters.full_row_builds, 0);
        assert_eq!(counters.layout_cache, 0);
        assert_eq!(counters.exact_height_measured_blocks, 0);
        assert!(
            counters.range_materialized_blocks < transcript.history.window().len(),
            "copy should materialize only intersecting blocks, got {counters:?}"
        );
    }

    #[test]
    fn copy_large_range_streams_materialization_chunks() {
        let mut transcript = Transcript::new();
        for i in 0..180 {
            transcript.push(Block::Text {
                content: format!("line {i}").into(),
            });
        }
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();
        let total_rows = projection.exact_total_rows(&test_lua(), &mut transcript.history, 80);

        projection.reset_counters();
        let copied = projection.copy_range(
            &test_lua(),
            &mut transcript.history,
            80,
            &theme,
            DocRange {
                start: smelt_edit::DocPosition {
                    row: 0,
                    byte_col: 0,
                },
                end: smelt_edit::DocPosition {
                    row: total_rows.saturating_sub(1),
                    byte_col: "line 179".len(),
                },
            },
            BlockMarkdown::default(),
        );

        let expected = (0..180)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n\n");
        assert_eq!(copied.clipboard, expected);
        assert_eq!(copied.kill_ring.text(), expected);
        let counters = projection.counters();
        assert_eq!(counters.full_row_builds, 0);
        assert!(
            counters.max_range_materialized_blocks <= COPY_CHUNK_NODES,
            "copy should never materialize the entire selected node set at once: {counters:?}"
        );
        assert!(
            counters.range_materialized_blocks >= transcript.history.window().len(),
            "large copy should stream through selected nodes: {counters:?}"
        );
    }

    #[test]
    fn visible_tail_projection_materializes_bounded_tail_window() {
        let mut transcript = Transcript::new();
        for i in 0..100 {
            transcript.push(Block::Text {
                content: format!("line {i}").into(),
            });
        }
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();
        let mut buf = Buffer::new(smelt_edit::BufId(12), Default::default());

        let output = projection.project(
            &mut buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_tail(),
            5,
        );

        assert!(output.row_base > 0);
        assert!(output.materialized_rows < output.total_rows);
        assert_eq!(output.materialized_rows, buf.line_count() as RowIndex);
        assert_eq!(output.clamped_scroll, output.total_rows.saturating_sub(5));
        assert!(buf.lines().iter().any(|line| line == "line 99"));
        assert!(!buf.lines().iter().any(|line| line == "line 0"));
        assert!(
            projection.counters().range_materialized_blocks < transcript.history.window().len(),
            "tail projection should materialize a bounded block range"
        );
    }

    #[test]
    fn visible_projection_preload_scales_with_viewport() {
        let mut transcript = Transcript::new();
        for i in 0..100 {
            transcript.push(Block::Text {
                content: format!("line {i}").into(),
            });
        }
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();
        let mut buf = Buffer::new(smelt_edit::BufId(18), Default::default());
        let viewport_rows = 10;
        let max_materialized = (viewport_rows as RowIndex).saturating_mul(2);

        let top = projection.project(
            &mut buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_row(0),
            viewport_rows,
        );
        assert!(
            top.materialized_rows <= max_materialized,
            "top projection should preload relative to viewport height: {top:?}"
        );
        assert!(buf.lines().iter().any(|line| line == "line 0"));

        let tail = projection.project(
            &mut buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_tail(),
            viewport_rows,
        );
        assert!(
            tail.materialized_rows <= max_materialized,
            "tail projection should preload relative to viewport height: {tail:?}"
        );
        assert_eq!(
            tail.clamped_scroll,
            tail.total_rows.saturating_sub(viewport_rows as RowIndex)
        );
        assert!(buf.lines().iter().any(|line| line == "line 99"));
    }

    #[test]
    fn range_rows_match_full_projection_slice() {
        let mut transcript = Transcript::new();
        for i in 0..20 {
            transcript.push(Block::Text {
                content: format!("line {i}").into(),
            });
        }
        let theme = Theme::default();
        let mut full_projection = TranscriptProjection::new();
        let mut full_buf = Buffer::new(smelt_edit::BufId(21), Default::default());
        full_projection.project(
            &mut full_buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_row(0),
            10,
        );
        let expected = full_buf.lines()[5..12].to_vec();

        let mut range_projection = TranscriptProjection::new();
        let range = range_projection.display_rows_for_range(
            &test_lua(),
            &mut transcript.history,
            80,
            &theme,
            5..12,
        );

        let text: Vec<_> = range.rows.iter().map(|row| row.text.clone()).collect();
        assert_eq!(text, expected);
    }

    #[test]
    fn range_breaks_match_full_projection_for_wrapped_rows() {
        let mut transcript = Transcript::new();
        transcript.push(Block::Text {
            content: "one two three four five six seven eight nine ten".into(),
        });
        transcript.push(Block::Text {
            content: "after".into(),
        });
        let theme = Theme::default();
        let mut full_projection = TranscriptProjection::new();
        let mut full_buf = Buffer::new(smelt_edit::BufId(22), Default::default());
        full_projection.project(
            &mut full_buf,
            &mut transcript.history,
            18,
            &theme,
            ScrollTarget::visible_row(0),
            20,
        );
        let mut range_projection = TranscriptProjection::new();
        let range = range_projection.display_rows_for_range(
            &test_lua(),
            &mut transcript.history,
            18,
            &theme,
            0..full_buf.line_count() as RowIndex,
        );
        assert!(
            !range.soft_breaks().is_empty(),
            "fixture should produce soft wraps"
        );

        let text: Vec<_> = range.rows.iter().map(|row| row.text.clone()).collect();
        assert_eq!(text, full_buf.lines().to_vec());
    }

    #[test]
    fn visible_tail_projection_uses_measured_prefix_heights() {
        let mut transcript = Transcript::new();
        for i in 0..40 {
            transcript.push(Block::Text {
                content: format!("block {i}\ncontinued {i}").into(),
            });
        }
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();
        let full_rows = projection
            .build_rows(&test_lua(), &mut transcript.history, 80, &theme)
            .len() as RowIndex;
        let mut buf = Buffer::new(smelt_edit::BufId(5), Default::default());

        let output = projection.project(
            &mut buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_tail(),
            5,
        );

        assert!(output.row_base > 0);
        assert!(output.materialized_rows < full_rows);
        assert_eq!(output.materialized_rows, buf.line_count() as RowIndex);
        assert_eq!(output.total_rows, full_rows);
        assert_eq!(output.clamped_scroll, full_rows.saturating_sub(5));
        assert!(buf.lines().iter().any(|line| line == "block 39"));
        assert!(!buf.lines().iter().any(|line| line == "block 0"));
    }

    #[test]
    fn cold_tail_projection_refines_visible_heights_without_global_measurement() {
        let mut transcript = Transcript::new();
        for i in 0..120 {
            let content = (0..5)
                .map(|j| format!("block {i} line {j}"))
                .collect::<Vec<_>>()
                .join("\n");
            transcript.push(Block::Text {
                content: content.into(),
            });
        }
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();
        let mut buf = Buffer::new(smelt_edit::BufId(14), Default::default());
        let exact_total = 120 * 5 + 119;

        let tail = projection.project(
            &mut buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_tail(),
            10,
        );

        assert!(tail.total_rows >= exact_total);
        assert!(tail.total_rows > 10);
        assert_eq!(tail.clamped_scroll, tail.total_rows.saturating_sub(10));
        assert!(buf.lines().iter().any(|line| line == "block 119 line 4"));
        assert!(!buf.lines().iter().any(|line| line == "block 0 line 0"));
        assert!(
            projection.counters().exact_height_measured_blocks < transcript.history.window().len(),
            "cold tail projection should not measure every block: {:?}",
            projection.counters()
        );

        let target = tail.clamped_scroll.saturating_sub(30);
        assert!(target > 0);
        let scrolled = projection.project(
            &mut buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_row(target),
            10,
        );

        assert_eq!(scrolled.clamped_scroll, target);
        assert!(scrolled.row_base > 0);
        assert!(!buf.lines().iter().any(|line| line == "block 0 line 0"));
    }

    #[test]
    fn visible_projection_materializes_tall_output_block_when_scrolled_inside_it() {
        let mut transcript = Transcript::new();
        for i in 0..5 {
            transcript.push(Block::Text {
                content: format!("before {i}").into(),
            });
        }
        transcript.push(Block::Text {
            content: (0..80)
                .map(|i| format!("tool output line {i}"))
                .collect::<Vec<_>>()
                .join("\n")
                .into(),
        });
        for i in 0..20 {
            transcript.push(Block::Text {
                content: format!("after {i}").into(),
            });
        }
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();
        let mut buf = Buffer::new(smelt_edit::BufId(15), Default::default());

        let scroll_top = 10 + 50;
        let output = projection.project(
            &mut buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_row(scroll_top),
            8,
        );

        assert_eq!(output.clamped_scroll, scroll_top);
        assert!(output.row_base <= scroll_top);
        assert!(output.row_base.saturating_add(output.materialized_rows) >= scroll_top + 8);
        assert!(buf.lines().iter().any(|line| line == "tool output line 50"));
        assert!(!buf.lines().iter().any(|line| line == "after 0"));
    }

    #[test]
    fn visible_projection_covers_viewport_crossing_tall_block_boundary() {
        let mut transcript = Transcript::new();
        transcript.push(Block::Text {
            content: (0..80)
                .map(|i| format!("tool output line {i}"))
                .collect::<Vec<_>>()
                .join("\n")
                .into(),
        });
        transcript.push(Block::Text {
            content: (0..10)
                .map(|i| format!("after boundary line {i}"))
                .collect::<Vec<_>>()
                .join("\n")
                .into(),
        });
        let after_id = *transcript.history.window().last().expect("after block id");
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();
        let mut buf = Buffer::new(smelt_edit::BufId(16), Default::default());
        let after_start = projection
            .materialize_block_layout(&test_lua(), &mut transcript.history, 80)
            .into_iter()
            .find(|(id, _, _)| *id == after_id)
            .map(|(_, start, _)| start)
            .expect("after block layout");
        let scroll_top = after_start.saturating_sub(2);
        let viewport_rows = 5;

        let output = projection.project(
            &mut buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_row(scroll_top),
            viewport_rows,
        );

        assert_eq!(output.clamped_scroll, scroll_top);
        assert!(output.row_base <= scroll_top);
        assert!(
            output.row_base.saturating_add(output.materialized_rows)
                >= scroll_top + viewport_rows as RowIndex
        );
        assert!(buf
            .lines()
            .iter()
            .any(|line| line == "after boundary line 0"));
    }

    #[test]
    fn visible_projection_keeps_pinned_row_stable_while_tail_streams() {
        let mut transcript = Transcript::new();
        for i in 0..30 {
            let content = (0..5)
                .map(|j| format!("block {i} line {j}"))
                .collect::<Vec<_>>()
                .join("\n");
            transcript.push(Block::Text {
                content: content.into(),
            });
        }
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();
        let mut buf = Buffer::new(smelt_edit::BufId(13), Default::default());
        let anchor_id = transcript.history.window()[10];
        let anchor_row = projection
            .materialize_block_layout(&test_lua(), &mut transcript.history, 80)
            .into_iter()
            .find(|(id, _, _)| *id == anchor_id)
            .map(|(_, start, _)| start)
            .expect("anchor block layout");

        let before = projection.project(
            &mut buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_row(anchor_row),
            5,
        );
        assert!(buf.lines().iter().any(|line| line == "block 10 line 0"));

        let tail_id = *transcript.history.window().last().expect("tail block");
        transcript.history.rewrite(
            tail_id,
            Block::Text {
                content: format!("{}\nstreamed tail line", "tail\n".repeat(20)).into(),
            },
        );
        let after = projection.project(
            &mut buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_row(anchor_row),
            5,
        );

        assert_eq!(after.clamped_scroll, before.clamped_scroll);
        assert_eq!(after.row_base, before.row_base);
        assert!(buf.lines().iter().any(|line| line == "block 10 line 0"));
    }

    #[test]
    fn cached_tail_projection_rewrites_mutated_target_buffer() {
        let mut transcript = Transcript::new();
        for i in 0..40 {
            transcript.push(Block::Text {
                content: format!("line {i}").into(),
            });
        }
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();
        let mut buf = Buffer::new(smelt_edit::BufId(8), Default::default());
        projection.project(
            &mut buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_tail(),
            5,
        );

        buf.set_all_lines(vec!["other session".into()]);
        projection.project(
            &mut buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_tail(),
            5,
        );

        assert!(buf.lines().iter().any(|line| line == "line 39"));
        assert!(!buf.lines().iter().any(|line| line == "other session"));
    }

    #[test]
    fn cached_tail_projection_rewrites_new_target_buffer() {
        let mut transcript = Transcript::new();
        for i in 0..40 {
            transcript.push(Block::Text {
                content: format!("line {i}").into(),
            });
        }
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();
        let mut first_buf = Buffer::new(smelt_edit::BufId(8), Default::default());
        projection.project(
            &mut first_buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_tail(),
            5,
        );

        let mut second_buf = Buffer::new(smelt_edit::BufId(9), Default::default());
        second_buf.set_all_lines(vec!["other session".into()]);
        projection.project(
            &mut second_buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_tail(),
            5,
        );

        assert!(second_buf.lines().iter().any(|line| line == "line 39"));
        assert!(!second_buf
            .lines()
            .iter()
            .any(|line| line == "other session"));
    }

    #[test]
    fn cached_projection_can_be_reused_after_shared_preview_buffer_switches_sessions() {
        let mut first = Transcript::new();
        for i in 0..40 {
            first.push(Block::Text {
                content: format!("first {i}").into(),
            });
        }
        let mut second = Transcript::new();
        for i in 0..40 {
            second.push(Block::Text {
                content: format!("second {i}").into(),
            });
        }
        let theme = Theme::default();
        let mut first_projection = TranscriptProjection::new();
        let mut second_projection = TranscriptProjection::new();
        let mut shared = Buffer::new(smelt_edit::BufId(11), Default::default());

        first_projection.project(
            &mut shared,
            &mut first.history,
            80,
            &theme,
            ScrollTarget::visible_tail(),
            5,
        );
        second_projection.project(
            &mut shared,
            &mut second.history,
            80,
            &theme,
            ScrollTarget::visible_tail(),
            5,
        );

        first_projection.project(
            &mut shared,
            &mut first.history,
            80,
            &theme,
            ScrollTarget::visible_tail(),
            5,
        );

        assert!(shared.lines().iter().any(|line| line == "first 39"));
        assert!(!shared
            .lines()
            .iter()
            .any(|line| line.starts_with("second ")));
    }

    #[test]
    fn materialized_block_layout_is_exact_after_tail_projection() {
        let mut transcript = Transcript::new();
        for i in 0..40 {
            transcript.push(Block::Text {
                content: format!("line {i}").into(),
            });
        }
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();
        let mut buf = Buffer::new(smelt_edit::BufId(6), Default::default());

        projection.project(
            &mut buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_tail(),
            5,
        );
        let visible_count = projection.visible_block_layout().count();
        assert!(visible_count < transcript.history.window().len());

        let layout = projection.materialize_block_layout(&test_lua(), &mut transcript.history, 80);
        assert_eq!(layout.len(), transcript.history.window().len());
        assert_eq!(layout.first().map(|(_, start, _)| *start), Some(0));
        assert_eq!(layout.last().map(|(_, _, rows)| *rows), Some(1));
        assert_eq!(projection.visible_block_layout().count(), visible_count);
    }

    #[test]
    fn visible_tail_uses_exact_total_after_full_row_materialization() {
        let mut transcript = Transcript::new();
        for i in 0..40 {
            let lines = (0..10)
                .map(|j| format!("block {i} line {j}"))
                .collect::<Vec<_>>()
                .join("\n");
            transcript.push(Block::Text {
                content: lines.into(),
            });
        }
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();
        let full_rows = projection.build_rows(&test_lua(), &mut transcript.history, 80, &theme);
        assert_eq!(full_rows.len() as RowIndex, 439);
        let mut buf = Buffer::new(smelt_edit::BufId(7), Default::default());

        let tail = projection.project(
            &mut buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_tail(),
            5,
        );
        assert_eq!(tail.total_rows, 439);
        assert!(tail.row_base > 0);
        assert!(tail.materialized_rows < tail.total_rows);
        assert_eq!(tail.materialized_rows, buf.line_count() as RowIndex);
        assert_eq!(tail.clamped_scroll, tail.total_rows.saturating_sub(5));
        assert!(buf.lines().iter().any(|line| line == "block 39 line 9"));
        assert!(!buf.lines().iter().any(|line| line == "block 0 line 0"));

        let top = projection.project(
            &mut buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_row(0),
            5,
        );
        assert_eq!(top.row_base, 0);
        assert!(top.materialized_rows < top.total_rows);
        assert!(buf.lines().iter().any(|line| line == "block 0 line 0"));
        assert!(!buf.lines().iter().any(|line| line == "block 39 line 9"));
    }

    #[test]
    fn visible_projection_preserves_rendered_row_anchor_across_width_change() {
        let mut transcript = Transcript::new();
        transcript.push(Block::Text {
            content: format!("ANCHOR\n{}\nafter", "before wrapping content ".repeat(6)).into(),
        });
        for i in 0..20 {
            transcript.push(Block::Text {
                content: format!("tail {i}").into(),
            });
        }
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();
        let mut buf = Buffer::new(smelt_edit::BufId(24), Default::default());
        let old_width = 30;
        let new_width = 14;
        let viewport_rows = 5;
        let old_rows =
            projection.build_rows(&test_lua(), &mut transcript.history, old_width, &theme);
        let anchor_row = old_rows
            .iter()
            .position(|line| line.contains("ANCHOR"))
            .expect("anchor line") as RowIndex;

        let before = projection.project(
            &mut buf,
            &mut transcript.history,
            old_width,
            &theme,
            ScrollTarget::visible_row(anchor_row),
            viewport_rows,
        );
        let before_local = row_to_usize(before.clamped_scroll.saturating_sub(before.row_base));
        assert!(buf
            .get_line(before_local)
            .is_some_and(|line| line.contains("ANCHOR")));

        let after = projection.project(
            &mut buf,
            &mut transcript.history,
            new_width,
            &theme,
            ScrollTarget::visible_row(anchor_row),
            viewport_rows,
        );
        let after_local = row_to_usize(after.clamped_scroll.saturating_sub(after.row_base));

        assert!(
            buf.get_line(after_local)
                .is_some_and(|line| line.contains("ANCHOR")),
            "width shrink should keep the same rendered content at viewport top; got {:?}",
            buf.get_line(after_local)
        );

        let widened = projection.project(
            &mut buf,
            &mut transcript.history,
            old_width,
            &theme,
            ScrollTarget::visible_row(after.clamped_scroll),
            viewport_rows,
        );
        let widened_local = row_to_usize(widened.clamped_scroll.saturating_sub(widened.row_base));

        assert!(
            buf.get_line(widened_local)
                .is_some_and(|line| line.contains("ANCHOR")),
            "width expansion should keep the same rendered content at viewport top; got {:?}",
            buf.get_line(widened_local)
        );
    }

    #[test]
    fn visible_projection_preserves_block_anchor_across_width_change() {
        let mut transcript = Transcript::new();
        for i in 0..20 {
            transcript.push(Block::Text {
                content: format!("block {i} {}", "wrapped text ".repeat(20)).into(),
            });
        }
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();
        let mut buf = Buffer::new(smelt_edit::BufId(10), Default::default());

        let anchor_id = transcript.history.window()[10];
        let anchor_row = projection
            .materialize_block_layout(&test_lua(), &mut transcript.history, 80)
            .into_iter()
            .find(|(id, _, _)| *id == anchor_id)
            .map(|(_, start, _)| start)
            .expect("anchor block layout");

        projection.project(
            &mut buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_row(anchor_row),
            5,
        );
        assert!(buf.lines().iter().any(|line| line.contains("block 10")));

        projection.project(
            &mut buf,
            &mut transcript.history,
            24,
            &theme,
            ScrollTarget::visible_stable_row_delta(anchor_row, None, 0),
            5,
        );
        assert!(buf.lines().iter().any(|line| line.contains("block 10")));
    }

    fn next_u64(state: &mut u64) -> u64 {
        let mut x = *state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *state = x;
        x
    }

    fn randomish_text(seed: &mut u64, words: usize) -> String {
        const WORDS: &[&str] = &[
            "alpha", "beta", "gamma", "delta", "epsilon", "zeta", "eta", "theta", "iota", "kappa",
            "lambda", "mu", "nu", "xi", "omicron", "pi",
        ];
        (0..words)
            .map(|_| WORDS[(next_u64(seed) as usize) % WORDS.len()])
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn randomish_block(i: usize, seed: &mut u64) -> Block {
        match (next_u64(seed) % 7) as usize {
            0 => Block::User {
                text: randomish_text(seed, 12),
                image_labels: vec![],
                command: false,
                sent_at_ms: None,
            },
            1 => Block::Text {
                content: format!(
                    "# Heading {i}\n\n{}\n\n- {}\n- `code {i}` and **bold**",
                    randomish_text(seed, 18),
                    randomish_text(seed, 8)
                )
                .into(),
            },
            2 => Block::Thinking {
                title: None,
                summary_titles: Vec::new(),
                kind: protocol::ReasoningKind::Raw,
                content: randomish_text(seed, 20).into(),
            },
            3 => Block::CodeLine {
                content: format!("let value_{i} = {};", next_u64(seed) % 10_000),
                lang: "rust".into(),
            },
            4 => Block::Exec {
                command: format!("echo {i}"),
                output: format!("{}\n{}", randomish_text(seed, 8), randomish_text(seed, 10)).into(),
            },
            5 => Block::Compacted {
                summary: randomish_text(seed, 24),
                kept: Vec::new(),
            },
            _ => Block::Delivery {
                text: format!("process status {i}: {}", randomish_text(seed, 6)),
                event: protocol::DeliveryEvent::Notice,
                body: None,
            },
        }
    }

    #[test]
    fn current_projection_range_matches_full_rows_for_randomish_blocks_and_widths() {
        for width in [18, 31, 80] {
            let mut seed = 0x5eed_u64 + width as u64;
            let mut transcript = Transcript::new();
            for i in 0..96 {
                transcript.push(randomish_block(i, &mut seed));
            }
            transcript.push(Block::Mode {
                text: "now in write mode".into(),
                icon: "● ".into(),
                hl_group: "SmeltModeWrite".into(),
            });

            let theme = Theme::default();
            let mut projection = TranscriptProjection::new();
            let measured = projection.exact_total_rows(&test_lua(), &mut transcript.history, width);
            let full_rows =
                projection.build_rows(&test_lua(), &mut transcript.history, width, &theme);
            assert_eq!(measured as usize, full_rows.len(), "width {width}");

            let range_rows = projection.display_rows_for_range(
                &test_lua(),
                &mut transcript.history,
                width,
                &theme,
                0..measured,
            );
            let range_text: Vec<_> = range_rows
                .rows
                .iter()
                .map(|row| row.text.as_str())
                .collect();
            let full_text: Vec<_> = full_rows.iter().map(String::as_str).collect();
            assert_eq!(range_text, full_text, "width {width}");
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn project_with_lua(
        projection: &mut TranscriptProjection,
        lua: &smelt_core::lua::runtime::LuaRuntime,
        buf: &mut Buffer,
        history: &mut BlockHistory,
        width: u16,
        theme: &Theme,
        scroll_target: ScrollTarget,
        viewport_rows: u16,
    ) -> MaterializedRows {
        let plan = projection.plan_projection(lua, history, width, scroll_target, viewport_rows);
        projection.project_planned(lua, buf, history, theme, plan)
    }

    fn project_tool_title(name: &str, summary: protocol::StyledLines) -> Buffer {
        let mut transcript = Transcript::new();
        let mut parser = StreamParser::new();
        parser.start_tool(
            &mut transcript.history,
            ToolStart {
                invocation_id: next_invocation_id(),
                call_id: "call-1".into(),
                name: name.into(),
                summary,
                args: std::collections::HashMap::new(),
                preview_output: None,
                called_at_ms: 0,
            },
            std::time::Instant::now(),
        );

        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();
        let mut buf = Buffer::new(smelt_edit::BufId(7), Default::default());
        projection.project(
            &mut buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_row(0),
            80,
        );
        buf
    }

    fn copy_first_row(buf: &Buffer) -> String {
        let end = buf.get_line(0).unwrap_or("").len();
        copy_byte_range(buf, 0, end)
    }

    #[test]
    fn copy_tool_title_includes_pill_name_and_summary() {
        let buf = project_tool_title("bash", protocol::StyledLines::from_plain("ls -la"));

        assert_eq!(copy_first_row(&buf), "* bash ls -la");
    }

    #[test]
    fn copy_tool_title_includes_pill_and_name_when_summary_is_empty() {
        let buf = project_tool_title("bash", protocol::StyledLines::empty());

        assert_eq!(copy_first_row(&buf), "* bash");
    }

    #[test]
    fn copy_tool_title_excludes_non_selectable_suffix() {
        let summary = protocol::StyledLines(vec![vec![
            protocol::StyledSpan {
                text: "echo hi".into(),
                ..Default::default()
            },
            protocol::StyledSpan {
                text: "(timeout: 2m)".into(),
                selectable: false,
                title_suffix: true,
                ..Default::default()
            },
        ]]);
        let buf = project_tool_title("bash", summary);

        assert!(buf.get_line(0).unwrap_or("").contains("timeout"));
        assert_eq!(copy_first_row(&buf), "* bash echo hi");
    }

    #[test]
    fn expanded_group_root_rendered_child_titles_are_selectable() {
        let lua = test_lua();
        install_read_file_renderer(&lua);
        let mut transcript = Transcript::new();
        push_named_tool(
            &mut transcript,
            "read-1",
            "read_file",
            "a.rs",
            ToolStatus::Ok,
            tool_args(&[("file_path", "a.rs")]),
        );
        push_named_tool(
            &mut transcript,
            "read-2",
            "read_file",
            "b.rs",
            ToolStatus::Ok,
            tool_args(&[("file_path", "b.rs")]),
        );
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();
        projection.build_rows(&lua, &mut transcript.history, 80, &theme);
        let group_id = projection.transcript_scene.nodes[0].id();
        assert!(projection.fold_node(&transcript.history, group_id, FoldAction::Open));
        let expanded = projection.build_rows(&lua, &mut transcript.history, 80, &theme);
        assert!(
            expanded
                .iter()
                .any(|line| line.trim_end() == "* read_file a.rs")
                && expanded
                    .iter()
                    .any(|line| line.trim_end() == "* read_file b.rs"),
            "expanded rows: {expanded:?}"
        );
        let mut buf = Buffer::new(smelt_edit::BufId(8), Default::default());

        projection.project(
            &mut buf,
            &mut transcript.history,
            80,
            &theme,
            ScrollTarget::visible_row(0),
            80,
        );

        let copied = copy_byte_range(&buf, 0, buf.text().len());
        assert!(copied.contains("* read_file a.rs"), "copied: {copied:?}");
        assert!(copied.contains("* read_file b.rs"), "copied: {copied:?}");
    }

    #[test]
    fn table_rows_are_hard_breaks_not_soft() {
        let mut transcript = Transcript::new();
        transcript.push(Block::Text {
            content: "before".into(),
        });
        transcript.push(Block::Text {
            content: "| a | b |\n| - | - |\n| 1 | 2 |".into(),
        });
        transcript.push(Block::Text {
            content: "after".into(),
        });
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();
        let mut buf = Buffer::new(smelt_edit::BufId(3), Default::default());
        projection.project(
            &mut buf,
            &mut transcript.history,
            40,
            &theme,
            ScrollTarget::visible_row(0),
            80,
        );

        let display = projection.display_rows_for_range(
            &test_lua(),
            &mut transcript.history,
            40,
            &theme,
            0..buf.line_count() as RowIndex,
        );
        let soft = display.soft_breaks();
        // For a transcript with only a table, every row boundary should be a
        // hard break (no soft breaks) so triple-click selects one display row.
        // The table is at rows 2-6; verify no soft break falls inside it.
        let lines = buf.lines();
        let mut table_start = None;
        let mut table_end = None;
        for (i, line) in lines.iter().enumerate() {
            if line.contains('\u{2503}') {
                if table_start.is_none() {
                    table_start = Some(i);
                }
                table_end = Some(i);
            }
        }
        let (t0, t1) = (
            table_start.expect("table start"),
            table_end.expect("table end"),
        );
        let mut acc = 0usize;
        for (i, line) in lines.iter().enumerate() {
            acc += line.len();
            if i + 1 < lines.len() {
                let break_pos = acc;
                if i >= t0 && i < t1 && soft.contains(&break_pos) {
                    panic!(
                        "row {} boundary at {} should be hard, not soft",
                        i + 1,
                        break_pos
                    );
                }
                acc += 1; // '\n'
            }
        }
    }

    #[test]
    fn range_rows_render_blocks_the_layout_cache_evicted() {
        let mut transcript = Transcript::new();
        for index in 0..40 {
            transcript.push(Block::Text {
                content: format!("block {index}").into(),
            });
        }
        let lua = test_lua();
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();
        projection.set_memory_budget(1);
        projection.rebuild_row_index(&lua, &mut transcript.history, 80);
        let start = projection.measurements.active.prefix_row(10);
        let end = projection.measurements.active.prefix_row(11);
        projection.layout_cache.set_pinned_nodes(std::iter::empty());
        assert_eq!(projection.layout_cache.len(), 0);

        let display = projection.display_rows_for_range(
            &lua,
            &mut transcript.history,
            80,
            &theme,
            start..end,
        );

        assert!(
            display.rows.iter().any(|row| row.text.contains("block 10")),
            "rows: {:?}",
            display.rows
        );
    }

    #[test]
    fn line_break_offsets_include_join_newlines() {
        let mut transcript = Transcript::new();
        transcript.push(Block::Text {
            content: "aa\nbbb\nc".into(),
        });
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();
        let rows = projection.build_rows(&test_lua(), &mut transcript.history, 80, &theme);

        let display = projection.display_rows_for_range(
            &test_lua(),
            &mut transcript.history,
            80,
            &theme,
            0..rows.len() as RowIndex,
        );
        assert!(
            display.soft_breaks().is_empty(),
            "unwrapped source lines must be hard breaks"
        );
        assert_eq!(
            display.hard_breaks(),
            smelt_edit::hard_breaks_for_lines(&rows)
        );
    }

    #[test]
    fn table_full_selection_copies_raw_markdown() {
        let mut transcript = Transcript::new();
        transcript.push(Block::Text {
            content: "| a | b |\n| - | - |\n| 1 | 2 |".into(),
        });
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();
        let mut buf = Buffer::new(smelt_edit::BufId(4), Default::default());
        projection.project(
            &mut buf,
            &mut transcript.history,
            40,
            &theme,
            ScrollTarget::visible_row(0),
            80,
        );

        // Select the entire table (all rows).
        let total_bytes = buf.text().len();
        let copied = copy_byte_range(&buf, 0, total_bytes);
        assert_eq!(copied, "| a | b |\n| - | - |\n| 1 | 2 |");
    }

    #[test]
    fn table_single_row_selection_copies_cell_contents() {
        let mut transcript = Transcript::new();
        transcript.push(Block::Text {
            content: "| a | b |\n| - | - |\n| 1 | 2 |".into(),
        });
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();
        let mut buf = Buffer::new(smelt_edit::BufId(5), Default::default());
        projection.project(
            &mut buf,
            &mut transcript.history,
            40,
            &theme,
            ScrollTarget::visible_row(0),
            80,
        );

        let lines = buf.lines();
        // Find the data row (contains '1' and '2').
        let data_row = lines
            .iter()
            .position(|l| l.contains('1') && l.contains('2'))
            .expect("data row");
        let mut acc = 0usize;
        for (i, line) in lines.iter().enumerate() {
            if i == data_row {
                let row_end = acc + line.len();
                let copied = copy_byte_range(&buf, acc, row_end);
                // Selectable cells only, tab separated, no borders or padding.
                assert_eq!(copied, "1\t2");
                break;
            }
            acc += line.len() + 1;
        }
    }

    #[test]
    fn narrow_stacked_table_does_not_overflow_transcript_width() {
        let mut transcript = Transcript::new();
        transcript.push(Block::Text {
            content: "\
| Approach | Worth it? | Risk | Notes |
| --- | --- | --- | --- |
| Revert pre-pruning and add retry loop | Yes fixes cache and matches reference | Low | Post-compaction token recompute |
"
            .into(),
        });
        let theme = Theme::default();
        let mut projection = TranscriptProjection::new();
        let mut buf = Buffer::new(smelt_edit::BufId(6), Default::default());
        projection.project(
            &mut buf,
            &mut transcript.history,
            24,
            &theme,
            ScrollTarget::visible_row(0),
            80,
        );

        let lines = buf.lines();
        assert!(
            lines.iter().all(|line| !line.contains('┏')),
            "expected stacked fallback, got {lines:?}"
        );
        for line in lines {
            let width = smelt_transcript::content::builder::display_width(line);
            assert!(
                width <= 24,
                "projected table row overflowed transcript width: width={width}, line={line:?}"
            );
        }
    }
}
