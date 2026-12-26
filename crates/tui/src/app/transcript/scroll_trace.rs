//! Per-frame scroll records for tests, benchmarks and the fuzz oracle.
//!
//! A frame says what scroll input the projection got, what it aimed at and
//! where the viewport landed. Records hold record indices, row anchors, block
//! ids, counts and optional timings, never transcript text.

use std::ops::Range;
use std::time::Instant;

use smelt_core::lua::runtime::LuaRuntime;
use smelt_transcript::transcript_model::BlockId;
use smelt_view::transcript_buf::ScrollTarget;
use smelt_view::transcript_scene::RenderNodeId;

use super::TranscriptDocument;
use crate::app::transcript_scroll::{TranscriptScrollIntent, TranscriptViewportAnchor};
use smelt_edit::{add_signed_row, MaterializedRows, RowIndex};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TranscriptProjectionTargetTrace {
    Tail,
    ExactRow(RowIndex),
    StableRowDelta { row: RowIndex, delta: isize },
}

impl TranscriptProjectionTargetTrace {
    pub(crate) fn exact_target_row(self) -> Option<RowIndex> {
        match self {
            Self::ExactRow(row) => Some(row),
            Self::StableRowDelta { row, delta } => Some(add_signed_row(row, delta)),
            Self::Tail => None,
        }
    }

    fn intent(self) -> TranscriptScrollIntent {
        match self {
            Self::Tail => TranscriptScrollIntent::Tail,
            Self::ExactRow(row) => TranscriptScrollIntent::ApproximateRowSeek(row),
            Self::StableRowDelta { .. } => TranscriptScrollIntent::PreserveViewport,
        }
    }
}

impl From<ScrollTarget> for TranscriptProjectionTargetTrace {
    fn from(target: ScrollTarget) -> Self {
        match target {
            ScrollTarget::Tail => Self::Tail,
            ScrollTarget::ExactRow(row) => Self::ExactRow(row),
            ScrollTarget::StableRowDelta { row, delta, .. } => Self::StableRowDelta { row, delta },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TranscriptVisibleContentAnchor {
    pub(crate) virtual_row: RowIndex,
    pub(crate) node_id: RenderNodeId,
    pub(crate) row_offset: RowIndex,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TranscriptScrollTraceRenderInput {
    pub(crate) input_event_or_tick: String,
    pub(crate) scroll_intent: TranscriptScrollIntent,
    pub(crate) window_scroll_before: RowIndex,
    pub(crate) window_scroll_after_input: RowIndex,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TranscriptScrollTraceFrame {
    /// The frame reused the rows of the one before.
    pub(crate) retained: bool,
    pub(crate) input_event_or_tick: String,
    pub(crate) scroll_intent: TranscriptScrollIntent,
    pub(crate) window_scroll_before: RowIndex,
    pub(crate) window_scroll_after_input: RowIndex,
    pub(crate) viewport_anchor_before: Option<TranscriptViewportAnchor>,
    pub(crate) projection_target: TranscriptProjectionTargetTrace,
    pub(crate) resolved_scroll_top: RowIndex,
    pub(crate) viewport_anchor_after: Option<TranscriptViewportAnchor>,
    pub(crate) materialized_range: Range<RowIndex>,
    pub(crate) placeholder_rows_visible: bool,
    pub(crate) first_visible_content_anchor: Option<TranscriptVisibleContentAnchor>,
    pub(crate) last_visible_content_anchor: Option<TranscriptVisibleContentAnchor>,
    pub(crate) visible_block_ids: Vec<BlockId>,
    pub(crate) render_or_projection_ms: Option<u64>,
}

/// What a planned frame knows before its rows are applied.
#[derive(Clone, Debug)]
struct PlannedFrame {
    input: TranscriptScrollTraceRenderInput,
    viewport_anchor_before: Option<TranscriptViewportAnchor>,
    projection_target: TranscriptProjectionTargetTrace,
    started_at: Option<Instant>,
}

#[derive(Clone, Debug, Default)]
pub(super) struct TranscriptScrollTrace {
    frames: Vec<TranscriptScrollTraceFrame>,
    pending_input: Option<TranscriptScrollTraceRenderInput>,
    planned: Option<PlannedFrame>,
    last_resolved_scroll_top: Option<RowIndex>,
    record_timings: bool,
}

impl TranscriptDocument {
    pub(crate) fn set_scroll_trace_enabled(&mut self, enabled: bool) {
        if !enabled {
            self.trace = None;
        } else if self.trace.is_none() {
            self.trace = Some(TranscriptScrollTrace::default());
        }
    }

    #[cfg(test)]
    pub(crate) fn set_scroll_trace_timings_enabled(&mut self, record_timings: bool) {
        self.trace = Some(TranscriptScrollTrace {
            record_timings,
            ..TranscriptScrollTrace::default()
        });
    }

    pub(crate) fn take_scroll_trace_frames(&mut self) -> Vec<TranscriptScrollTraceFrame> {
        self.trace
            .as_mut()
            .map(|trace| std::mem::take(&mut trace.frames))
            .unwrap_or_default()
    }

    pub(crate) fn set_next_scroll_trace_input(&mut self, input: TranscriptScrollTraceRenderInput) {
        if let Some(trace) = self.trace.as_mut() {
            trace.pending_input = Some(input);
        }
    }

    /// Records the input behind the pending projection.
    pub(crate) fn trace_pending_scroll_input(
        &mut self,
        label: String,
        window_scroll_before: RowIndex,
        window_scroll_after_input: RowIndex,
    ) {
        if let Some(pending) = self.view.pending_projection.as_ref() {
            let scroll_intent = pending.intent.clone();
            self.set_next_scroll_trace_input(TranscriptScrollTraceRenderInput {
                input_event_or_tick: label,
                scroll_intent,
                window_scroll_before,
                window_scroll_after_input,
            });
        }
    }

    /// Records the input of a frame no scroll input asked for.
    pub(super) fn trace_render_input(
        &mut self,
        intent: &TranscriptScrollIntent,
        fallback_scroll_top: RowIndex,
    ) {
        if let Some(trace) = self.trace.as_mut() {
            let window_scroll_before = trace
                .last_resolved_scroll_top
                .unwrap_or(fallback_scroll_top);
            trace
                .pending_input
                .get_or_insert_with(|| TranscriptScrollTraceRenderInput {
                    input_event_or_tick: "render_frame".to_string(),
                    scroll_intent: intent.clone(),
                    window_scroll_before,
                    window_scroll_after_input: fallback_scroll_top,
                });
        }
    }

    pub(super) fn trace_resolved_intent(&mut self, intent: &TranscriptScrollIntent) {
        if let Some(input) = self
            .trace
            .as_mut()
            .and_then(|trace| trace.pending_input.as_mut())
        {
            input.scroll_intent = intent.clone();
        }
    }

    pub(super) fn trace_planned_frame(&mut self, target: ScrollTarget) {
        let viewport_anchor_before = self.traced_viewport_anchor();
        let Some(trace) = self.trace.as_mut() else {
            return;
        };
        let projection_target = TranscriptProjectionTargetTrace::from(target);
        let row = projection_target.exact_target_row().unwrap_or(0);
        let window_scroll_before = trace.last_resolved_scroll_top.unwrap_or(row);
        let input =
            trace
                .pending_input
                .take()
                .unwrap_or_else(|| TranscriptScrollTraceRenderInput {
                    input_event_or_tick: "render_frame".to_string(),
                    scroll_intent: projection_target.intent(),
                    window_scroll_before,
                    window_scroll_after_input: row,
                });
        trace.planned = Some(PlannedFrame {
            input,
            viewport_anchor_before,
            projection_target,
            started_at: trace.record_timings.then(Instant::now),
        });
    }

    pub(super) fn trace_applied_frame(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        viewport_rows: u16,
        rows: MaterializedRows,
        retained: bool,
    ) {
        let Some(planned) = self.trace.as_mut().and_then(|trace| trace.planned.take()) else {
            return;
        };
        let top = rows.clamped_scroll;
        let end = top.saturating_add(RowIndex::from(viewport_rows.max(1)));
        let last_row = end.saturating_sub(1).min(rows.total_rows.saturating_sub(1));
        let frame = TranscriptScrollTraceFrame {
            retained,
            input_event_or_tick: planned.input.input_event_or_tick,
            scroll_intent: planned.input.scroll_intent,
            window_scroll_before: planned.input.window_scroll_before,
            window_scroll_after_input: planned.input.window_scroll_after_input,
            viewport_anchor_before: planned.viewport_anchor_before,
            projection_target: planned.projection_target,
            resolved_scroll_top: top,
            viewport_anchor_after: self.traced_viewport_anchor(),
            materialized_range: rows.materialized_range(),
            placeholder_rows_visible: !rows.covers_viewport(top, viewport_rows.max(1)),
            first_visible_content_anchor: self.traced_content_anchor_at_row(lua, width, top),
            last_visible_content_anchor: self.traced_content_anchor_at_row(lua, width, last_row),
            visible_block_ids: self.traced_block_ids(top..end),
            render_or_projection_ms: planned
                .started_at
                .map(|started| u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)),
        };
        if let Some(trace) = self.trace.as_mut() {
            trace.last_resolved_scroll_top = Some(top);
            trace.frames.push(frame);
        }
    }

    /// Records a frame that shows the rows of the one before.
    pub(crate) fn trace_retained_frame(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        viewport_rows: u16,
    ) {
        let Some(state) = self.exact_viewport_rows(lua, width, viewport_rows) else {
            return;
        };
        let rows = state.rows;
        self.trace_planned_frame(ScrollTarget::ExactRow(rows.clamped_scroll));
        self.trace_applied_frame(lua, width, viewport_rows, rows, true);
    }

    fn traced_viewport_anchor(&self) -> Option<TranscriptViewportAnchor> {
        self.view.resolved_anchor.map(|anchor| anchor.top.into())
    }

    fn traced_content_anchor_at_row(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        row: RowIndex,
    ) -> Option<TranscriptVisibleContentAnchor> {
        self.row_anchor_at_row(lua, width, row)
            .map(|anchor| TranscriptVisibleContentAnchor {
                virtual_row: row,
                node_id: anchor.id,
                row_offset: anchor.row_offset,
            })
    }

    fn traced_block_ids(&self, range: Range<RowIndex>) -> Vec<BlockId> {
        self.projection
            .visible_block_layout()
            .filter_map(|(id, first_row, rows)| {
                let end = first_row.saturating_add(rows);
                (first_row < range.end && end > range.start).then_some(id)
            })
            .collect()
    }
}
