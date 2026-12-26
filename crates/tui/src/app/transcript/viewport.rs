//! What part of the transcript the viewport shows: the scroll that input asks
//! for, the projection that serves it, and the content that stays in place
//! until the next one.

use super::*;
use smelt_view::transcript_buf::{ExactRowTapeProjection, ExactRowTapeState, ProjectionPlan};

/// Bytes of rendered rows the projection caches: a fixed number of screens of
/// content around the viewport.
fn rendered_rows_budget(width: u16, rows: u16) -> usize {
    const MIN: usize = 1024 * 1024;
    const MAX: usize = 16 * 1024 * 1024;
    /// Generous cache cost of one terminal cell of transcript content.
    const BYTES_PER_CELL: usize = 16;
    const SCREENS: usize = 128;
    usize::from(width.max(1))
        .saturating_mul(usize::from(rows.max(1)))
        .saturating_mul(BYTES_PER_CELL * SCREENS)
        .clamp(MIN, MAX)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TranscriptScrollAnchor {
    Tail,
    Content(TranscriptContentAnchor),
    EstimatedRow(RowIndex),
}

impl From<TranscriptScrollAnchor> for TranscriptViewportAnchor {
    fn from(anchor: TranscriptScrollAnchor) -> Self {
        match anchor {
            TranscriptScrollAnchor::Tail => Self::Tail,
            TranscriptScrollAnchor::Content(anchor) => Self::Content {
                virtual_row: anchor.fallback_row,
                block_id: anchor.block_id,
                node_id: anchor.row_anchor.id,
                row_offset: anchor.row_anchor.row_offset,
            },
            TranscriptScrollAnchor::EstimatedRow(row) => Self::EstimatedRow(row),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PendingTranscriptProjection {
    pub(super) intent: TranscriptScrollIntent,
    restore: TranscriptProjectionRestore,
    local_scroll_top: Option<RowIndex>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TranscriptExactViewport {
    tape: smelt_view::transcript_buf::ExactRowTapeHandle,
    width: u16,
    total_rows: RowIndex,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TranscriptResolvedViewportAnchor {
    pub(super) top: TranscriptScrollAnchor,
    offset_rows: isize,
    scroll_top: RowIndex,
}

/// Node anchors of the rows the last frame presented, by their row in that
/// frame. Window scroll and cursor rows keep that frame's numbering until the
/// next one, even after the layout behind it is invalidated or re-estimated.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct TranscriptPresentedRows {
    first_row: RowIndex,
    anchors: Vec<Option<TranscriptRowAnchor>>,
}

impl TranscriptPresentedRows {
    pub(super) fn anchor_at(&self, row: RowIndex) -> Option<TranscriptRowAnchor> {
        let index = usize::try_from(row.checked_sub(self.first_row)?).ok()?;
        self.anchors.get(index).copied().flatten()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ViewportState {
    pub(super) resolved_anchor: Option<TranscriptResolvedViewportAnchor>,
    /// First content row at or after the viewport top.
    pub(super) navigation_anchor: Option<TranscriptSemanticAnchor>,
    at_tail: bool,
    pub(super) pending_projection: Option<PendingTranscriptProjection>,
    exact_viewport: Option<TranscriptExactViewport>,
    pub(super) presented_rows: TranscriptPresentedRows,
    needs_tail_repin: bool,
}

impl Default for ViewportState {
    fn default() -> Self {
        Self {
            resolved_anchor: None,
            navigation_anchor: None,
            at_tail: true,
            pending_projection: None,
            exact_viewport: None,
            presented_rows: TranscriptPresentedRows::default(),
            needs_tail_repin: false,
        }
    }
}

pub(crate) struct AppliedTranscriptViewport {
    pub(crate) materialized_rows: MaterializedRows,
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
enum TranscriptCursorTarget {
    Search {
        anchor: NodeRowAnchor,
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
    ExactRowTape(ExactRowTapeProjection),
    Projection(ProjectionPlan),
}

pub(crate) struct TranscriptProjectionPlan {
    materialization: TranscriptMaterializationPlan,
    repin_at_tail: bool,
    cursor_target: Option<TranscriptCursorTarget>,
    scroll_anchor: TranscriptScrollAnchor,
    width: u16,
    viewport_rows: u16,
}

impl TranscriptDocument {
    pub(crate) fn set_pending_scroll_intent(&mut self, intent: TranscriptScrollIntent) {
        self.set_pending_projection(intent, TranscriptProjectionRestore::default(), None);
    }

    pub(crate) fn set_pending_projection(
        &mut self,
        mut intent: TranscriptScrollIntent,
        mut restore: TranscriptProjectionRestore,
        mut local_scroll_top: Option<RowIndex>,
    ) {
        let pending = self.view.pending_projection.take();
        if let (TranscriptScrollIntent::UserDelta { rows }, Some(pending)) = (&mut intent, pending)
        {
            local_scroll_top = local_scroll_top.or_else(|| {
                pending
                    .local_scroll_top
                    .map(|scroll_top| add_signed_row(scroll_top, *rows))
            });
            let newer = std::mem::replace(&mut restore, pending.restore);
            restore.merge(newer);
            if let TranscriptScrollIntent::UserDelta { rows: pending } = pending.intent {
                *rows = pending.saturating_add(*rows);
            }
        }
        match intent {
            TranscriptScrollIntent::Tail => self.view.needs_tail_repin = false,
            TranscriptScrollIntent::UserDelta { rows } => {
                self.view.needs_tail_repin |= rows < 0;
            }
            TranscriptScrollIntent::PreserveViewport | TranscriptScrollIntent::ResizeReflow => {}
            _ => self.view.needs_tail_repin |= !intent.is_explicit_tail_intent(),
        }
        self.view.at_tail = matches!(intent, TranscriptScrollIntent::Tail);
        self.view.pending_projection = Some(PendingTranscriptProjection {
            intent,
            restore,
            local_scroll_top,
        });
    }

    pub(crate) fn local_command_scroll_top(&self, fallback: RowIndex) -> RowIndex {
        self.view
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
                    smelt_edit::scroll_to_show(base_scroll, cursor_row, viewport_rows);
                (
                    cursor_row,
                    next_scroll,
                    Window::screen_row_or_edge(cursor_row, next_scroll, viewport_rows),
                )
            }
            DocumentCommand::PageRows(pages) => {
                let cursor_row =
                    add_signed_row(cursor_row, (viewport_rows as isize).saturating_mul(pages));
                let next_scroll =
                    smelt_edit::scroll_to_show(base_scroll, cursor_row, viewport_rows);
                (
                    cursor_row,
                    next_scroll,
                    Window::screen_row_or_edge(cursor_row, next_scroll, viewport_rows),
                )
            }
            DocumentCommand::HalfPageRows(pages) => {
                let rows = (viewport_rows as isize / 2).max(1).saturating_mul(pages);
                let cursor_row = add_signed_row(cursor_row, rows);
                let next_scroll =
                    smelt_edit::scroll_to_show(base_scroll, cursor_row, viewport_rows);
                (
                    cursor_row,
                    next_scroll,
                    Window::screen_row_or_edge(cursor_row, next_scroll, viewport_rows),
                )
            }
            DocumentCommand::ScrollRows(rows) if rows != 0 => (
                cursor_row,
                add_signed_row(base_scroll, rows),
                Window::screen_row_or_edge(cursor_row, base_scroll, viewport_rows),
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

    /// Whether the next frame moves the view.
    pub(crate) fn has_pending_projection(&self) -> bool {
        self.view.pending_projection.is_some()
    }

    pub(crate) fn has_pending_local_scroll_top(&self) -> bool {
        self.view
            .pending_projection
            .as_ref()
            .and_then(|pending| pending.local_scroll_top)
            .is_some()
    }

    pub(crate) fn pending_cursor_row(&self) -> Option<RowIndex> {
        match &self.view.pending_projection.as_ref()?.intent {
            TranscriptScrollIntent::RevealPosition {
                anchor,
                cursor_byte_col: Some(_),
                ..
            } => anchor.row(),
            _ => None,
        }
    }

    /// Whether a pending projection moves the view or cursor to a target
    /// that later input cannot build on until it resolves. Row deltas are
    /// not: further deltas add to them, so key-repeat bursts project once.
    pub(crate) fn has_pending_target_projection(&self) -> bool {
        self.view
            .pending_projection
            .as_ref()
            .is_some_and(|pending| {
                !matches!(pending.intent, TranscriptScrollIntent::UserDelta { .. })
            })
    }

    /// The block a pending reveal moves the cursor to, for navigation that
    /// starts before the reveal lands.
    pub(crate) fn pending_cursor_block(&self) -> Option<TranscriptSemanticAnchor> {
        match &self.view.pending_projection.as_ref()?.intent {
            TranscriptScrollIntent::RevealBlock {
                block_id,
                cursor: Some(_),
                ..
            } => Some(TranscriptSemanticAnchor {
                block_id: *block_id,
                row_offset: 0,
            }),
            _ => None,
        }
    }

    /// Reflow can change both the row and byte columns of the nth match.
    /// Resolve it before planning so scroll and cursor use the same target.
    pub(crate) fn prepare_search_jump(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        theme: &Theme,
        search: &mut TranscriptSearchCurrent,
    ) {
        if self.size.is_none_or(|(shown, _)| shown == width)
            && self.node_row_at_row(lua, width, search.matched.range.start.row)
                == Some(search.matched.anchor)
        {
            return;
        }
        let Some(matched) = self.current_search_match(lua, width, theme, search) else {
            return;
        };
        if let Some(PendingTranscriptProjection {
            intent:
                TranscriptScrollIntent::SearchJump {
                    anchor,
                    match_start_byte_col,
                    match_end_byte_col,
                    ..
                },
            ..
        }) = &mut self.view.pending_projection
        {
            *anchor = matched.anchor;
            *match_start_byte_col = matched.range.start.byte_col;
            *match_end_byte_col = matched.range.end.byte_col;
            search.matched = matched;
        }
    }

    pub(crate) fn has_pending_search_projection(&self) -> bool {
        self.view
            .pending_projection
            .as_ref()
            .is_some_and(|pending| {
                // Restoring a preview places a cursor, not a search match.
                matches!(pending.intent, TranscriptScrollIntent::SearchJump {
                    match_start_byte_col, match_end_byte_col, ..
                } if match_start_byte_col < match_end_byte_col)
            })
    }

    pub(crate) fn needs_tail_repin(&self) -> bool {
        self.view.needs_tail_repin || self.lacks_end
    }

    pub(crate) fn clear_pending_local_scroll_top(&mut self) {
        if let Some(pending) = self.view.pending_projection.as_mut() {
            pending.local_scroll_top = None;
        }
    }

    pub(crate) fn take_pending_projection_restore(&mut self) -> TranscriptProjectionRestore {
        self.view
            .pending_projection
            .take()
            .map(|pending| pending.restore)
            .unwrap_or_default()
    }

    pub(super) fn exact_viewport_rows(
        &self,
        lua: &LuaRuntime,
        width: u16,
        viewport_rows: u16,
    ) -> Option<ExactRowTapeState> {
        let exact = self.view.exact_viewport?;
        let mut state = self.projection.exact_row_tape_state(
            lua,
            &self.history,
            exact.tape,
            width,
            viewport_rows,
        )?;
        state.rows.total_rows = exact.total_rows;
        Some(state)
    }

    pub(crate) fn projected_view_is_current(
        &self,
        lua: &LuaRuntime,
        buf: &Buffer,
        width: u16,
        viewport_rows: u16,
        scroll_top: RowIndex,
        window_rows: Option<MaterializedRows>,
    ) -> bool {
        if self.view.pending_projection.is_some()
            || self.view.needs_tail_repin
            || self
                .next_refresh_at()
                .is_some_and(|deadline| deadline <= lua.transcript_instant_now())
        {
            return false;
        }
        let Some((exact, state)) =
            self.view
                .exact_viewport
                .zip(self.exact_viewport_rows(lua, width, viewport_rows))
        else {
            return false;
        };
        let expected = state.rows;
        if scroll_top != expected.clamped_scroll
            || !self
                .projection
                .exact_row_tape_matches_buffer(exact.tape, buf)
            || !expected.covers_viewport(scroll_top, viewport_rows.max(1))
        {
            return false;
        }
        window_rows.map_or_else(
            || expected.row_base == 0 && expected.materialized_rows >= expected.total_rows,
            |rows| rows == expected,
        )
    }

    pub(crate) fn prime_local_scroll_base(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        viewport_rows: u16,
        scroll_top: RowIndex,
    ) {
        if matches!(
            self.view.resolved_anchor,
            Some(TranscriptResolvedViewportAnchor {
                top: TranscriptScrollAnchor::Content(_),
                scroll_top: anchored_scroll,
                ..
            }) if anchored_scroll == scroll_top
        ) {
            return;
        }
        let shown = self.exact_viewport_rows(lua, width, viewport_rows);
        if shown.is_none_or(|state| state.rows.clamped_scroll != scroll_top) {
            self.view.exact_viewport = None;
            return;
        }
        let fallback = TranscriptScrollAnchor::EstimatedRow(scroll_top);
        self.capture_viewport_anchor(lua, width, scroll_top, viewport_rows, fallback);
    }

    pub(crate) fn reanchor_retained_viewport(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        viewport_rows: u16,
        scroll_top: RowIndex,
    ) {
        let exact = self.view.exact_viewport;
        let Some(mut exact) = exact.filter(|exact| exact.width == width) else {
            return;
        };
        let tape = self.projection.retarget_exact_row_tape(
            lua,
            &self.history,
            exact.tape,
            width,
            viewport_rows,
            scroll_top,
        );
        self.view.exact_viewport = tape.map(|tape| {
            exact.tape = tape;
            exact
        });
        let fallback = TranscriptScrollAnchor::EstimatedRow(scroll_top);
        self.capture_viewport_anchor(lua, width, scroll_top, viewport_rows, fallback);
    }

    pub(crate) fn viewport_anchor_at_row(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        row: RowIndex,
    ) -> TranscriptViewportAnchor {
        self.content_anchor_at_row(lua, width, row)
            .map_or(
                TranscriptScrollAnchor::EstimatedRow(row),
                TranscriptScrollAnchor::Content,
            )
            .into()
    }

    fn content_anchor_at_or_after_row(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        top_row: RowIndex,
        viewport_rows: u16,
    ) -> Option<(TranscriptContentAnchor, isize)> {
        (0..RowIndex::from(viewport_rows.max(1))).find_map(|offset| {
            let row = top_row.saturating_add(offset);
            let anchor = self.content_anchor_at_row(lua, width, row)?;
            Some((anchor, -(offset as isize)))
        })
    }

    fn stable_row_anchor_for_content_anchor(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        anchor: TranscriptContentAnchor,
    ) -> Option<smelt_view::transcript_buf::StableRowAnchor> {
        if anchor.row_anchor.id.as_block_id().is_none() {
            let stable_anchor = anchor.row_anchor.into();
            if self.projection.stable_anchor_is_present(
                lua,
                &mut self.history,
                width,
                stable_anchor,
            ) {
                return Some(stable_anchor);
            }
        }
        self.block_row_anchor_for_content_anchor(lua, width, anchor)
            .map(Into::into)
    }

    /// Takes the text position of the viewport's anchor from the layout at
    /// `width`, before anything lays out another width.
    pub(super) fn keep_viewport_text(&mut self, width: u16) {
        if let Some(TranscriptResolvedViewportAnchor {
            top: TranscriptScrollAnchor::Content(anchor),
            ..
        }) = self.view.resolved_anchor.as_mut()
        {
            if anchor.text_position.is_none() {
                anchor.text_position = self.projection.block_row_position(
                    width,
                    anchor.block_id,
                    anchor.block_row_offset,
                );
            }
        }
    }

    /// Moves the viewport's content anchor to the row that holds its text at
    /// `width`, by the text position [`Self::begin_width_change`] took. The
    /// anchor keeps it, so consecutive reflows never re-derive it from a
    /// wrapped row start.
    fn reflow_viewport_anchor(&mut self, lua: &LuaRuntime, width: u16) {
        let Some(TranscriptResolvedViewportAnchor {
            top: TranscriptScrollAnchor::Content(mut anchor),
            ..
        }) = self.view.resolved_anchor
        else {
            return;
        };
        if let Some(row) = anchor.text_position.and_then(|position| {
            self.projection.block_row_for_position(
                lua,
                &mut self.history,
                width,
                anchor.block_id,
                position,
            )
        }) {
            anchor.block_row_offset = row;
        }
        if let Some(resolved) = self.view.resolved_anchor.as_mut() {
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
    ) -> Option<RowIndex> {
        if anchor.row_anchor.id.as_block_id().is_none() {
            let row = self
                .projection
                .materialized_row_for_anchor(anchor.row_anchor);
            if row.is_some() {
                return row;
            }
        }
        let row_anchor = self.block_row_anchor_for_content_anchor(lua, width, anchor)?;
        self.projection.materialized_row_for_anchor(row_anchor)
    }

    /// `anchor` and its distance from `top_row`, while the viewport is around
    /// it.
    fn capture_fallback_content_anchor(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        top_row: RowIndex,
        viewport_rows: u16,
        mut anchor: TranscriptContentAnchor,
    ) -> Option<(TranscriptScrollAnchor, isize)> {
        let anchor_row = self
            .materialized_row_for_content_anchor(lua, width, anchor)
            .or_else(|| self.row_for_content_anchor(lua, width, anchor))?;
        if anchor_row.abs_diff(top_row) >= RowIndex::from(viewport_rows.max(1)) {
            return None;
        }
        anchor.fallback_row = anchor_row;
        Some((
            TranscriptScrollAnchor::Content(anchor),
            signed_row_delta(anchor_row, top_row),
        ))
    }

    fn capture_viewport_anchor(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        top_row: RowIndex,
        viewport_rows: u16,
        fallback: TranscriptScrollAnchor,
    ) {
        let captured = match fallback {
            TranscriptScrollAnchor::Tail => Some((TranscriptScrollAnchor::Tail, 0)),
            TranscriptScrollAnchor::Content(anchor) => {
                self.capture_fallback_content_anchor(lua, width, top_row, viewport_rows, anchor)
            }
            TranscriptScrollAnchor::EstimatedRow(_) => None,
        };
        let (top, offset_rows) = captured
            .or_else(|| {
                self.content_anchor_at_or_after_row(lua, width, top_row, viewport_rows)
                    .filter(|(anchor, _)| self.history.is_stable_scroll_anchor(anchor.block_id))
                    .map(|(anchor, offset)| (TranscriptScrollAnchor::Content(anchor), offset))
            })
            .unwrap_or((fallback, 0));
        self.view.at_tail = matches!(top, TranscriptScrollAnchor::Tail);
        self.view.resolved_anchor = Some(TranscriptResolvedViewportAnchor {
            top,
            offset_rows,
            scroll_top: top_row,
        });
    }

    fn viewport_intent(&self, follow_tail: bool, width_changed: bool) -> TranscriptScrollIntent {
        if let Some(pending) = self.view.pending_projection.as_ref() {
            return pending.intent.clone();
        }
        if follow_tail {
            TranscriptScrollIntent::Tail
        } else if width_changed {
            TranscriptScrollIntent::ResizeReflow
        } else {
            TranscriptScrollIntent::PreserveViewport
        }
    }

    fn scrollbar_fraction_scroll_top(
        numerator: u64,
        denominator: u64,
        total_rows: RowIndex,
        viewport_rows: u16,
    ) -> RowIndex {
        let denominator = denominator.max(1);
        let total_rows = total_rows.max(RowIndex::from(viewport_rows.max(1)));
        let max_scroll = smelt_edit::tail_scroll_top(total_rows, viewport_rows);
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

    fn row_for_intent_anchor(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        anchor: TranscriptViewportAnchor,
    ) -> Option<RowIndex> {
        match anchor {
            TranscriptViewportAnchor::Tail => None,
            TranscriptViewportAnchor::EstimatedRow(row) => Some(row),
            TranscriptViewportAnchor::Content {
                node_id,
                row_offset,
                ..
            } => {
                let anchor = TranscriptRowAnchor {
                    id: node_id,
                    row_offset,
                };
                self.row_for_anchor(lua, width, anchor)
            }
        }
    }

    fn local_delta_scroll_target(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        viewport_rows: u16,
        scroll_top: RowIndex,
        rows: isize,
    ) -> ScrollTarget {
        let shown = self
            .exact_viewport_rows(lua, width, viewport_rows)
            .filter(|state| state.rows.clamped_scroll == scroll_top);
        if shown.is_some() {
            let fallback = TranscriptScrollAnchor::EstimatedRow(scroll_top);
            self.capture_viewport_anchor(lua, width, scroll_top, viewport_rows, fallback);
        }
        let semantic = match self.view.resolved_anchor {
            Some(TranscriptResolvedViewportAnchor {
                top: TranscriptScrollAnchor::Content(anchor),
                offset_rows,
                scroll_top: anchored,
            }) if anchored == scroll_top => Some((
                self.stable_row_anchor_for_content_anchor(lua, width, anchor)
                    .unwrap_or_else(|| anchor.row_anchor.into()),
                Self::clamp_viewport_anchor_offset(offset_rows, viewport_rows),
            )),
            _ => None,
        };
        let exact = shown.and_then(|state| state.top_anchor);
        let present = exact.filter(|anchor| {
            anchor.block_id().is_some()
                && self
                    .projection
                    .stable_anchor_is_present(lua, &mut self.history, width, *anchor)
        });
        match (semantic, present) {
            (Some((anchor, offset)), present) if offset != 0 || present.is_none() => {
                ScrollTarget::StableRowDelta {
                    row: add_signed_row(scroll_top, offset.saturating_neg()),
                    anchor: Some(anchor),
                    delta: rows.saturating_add(offset),
                }
            }
            (_, present) => ScrollTarget::StableRowDelta {
                row: scroll_top,
                anchor: present.or(exact),
                delta: rows,
            },
        }
    }

    /// Where the content at the top of the viewport is now.
    fn preserved_scroll_target(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        viewport_rows: u16,
        scroll_top: RowIndex,
    ) -> ScrollTarget {
        let shown = self
            .exact_viewport_rows(lua, width, viewport_rows)
            .filter(|state| state.rows.clamped_scroll == scroll_top)
            .and_then(|state| state.top_anchor);
        if shown.is_some() {
            return ScrollTarget::StableRowDelta {
                row: scroll_top,
                anchor: shown,
                delta: 0,
            };
        }
        self.resolved_scroll_target(lua, width, viewport_rows, scroll_top)
    }

    fn resolved_scroll_target(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        viewport_rows: u16,
        scroll_top: RowIndex,
    ) -> ScrollTarget {
        let Some(anchor) = self.view.resolved_anchor else {
            return ScrollTarget::ExactRow(scroll_top);
        };
        let offset = Self::clamp_viewport_anchor_offset(anchor.offset_rows, viewport_rows);
        match anchor.top {
            TranscriptScrollAnchor::Tail => {
                ScrollTarget::ExactRow(add_signed_row(scroll_top, offset))
            }
            TranscriptScrollAnchor::EstimatedRow(row) => {
                ScrollTarget::ExactRow(add_signed_row(row, offset))
            }
            TranscriptScrollAnchor::Content(content) => ScrollTarget::StableRowDelta {
                row: self
                    .row_for_content_anchor(lua, width, content)
                    .unwrap_or(content.fallback_row),
                anchor: Some(
                    self.stable_row_anchor_for_content_anchor(lua, width, content)
                        .unwrap_or_else(|| content.row_anchor.into()),
                ),
                delta: offset,
            },
        }
    }

    fn scroll_target_for_intent(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        viewport_rows: u16,
        fallback_scroll_top: RowIndex,
        intent: &TranscriptScrollIntent,
    ) -> (ScrollTarget, Option<TranscriptCursorTarget>) {
        let last_screen_row = RowIndex::from(viewport_rows.saturating_sub(1));
        match intent {
            TranscriptScrollIntent::Tail => (ScrollTarget::Tail, None),
            TranscriptScrollIntent::PreserveViewport => (
                self.preserved_scroll_target(lua, width, viewport_rows, fallback_scroll_top),
                None,
            ),
            TranscriptScrollIntent::ResizeReflow => (
                self.resolved_scroll_target(lua, width, viewport_rows, fallback_scroll_top),
                None,
            ),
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
            TranscriptScrollIntent::ExactContentAnchor(anchor) => {
                let row = self.row_for_intent_anchor(lua, width, *anchor);
                let target = row.map_or(ScrollTarget::Tail, |row| {
                    ScrollTarget::stable_row_delta(row, None, 0)
                });
                (target, None)
            }
            TranscriptScrollIntent::RevealPosition {
                anchor,
                target_screen_row,
                cursor_byte_col,
                ..
            } => {
                let Some(row) = self.row_for_intent_anchor(lua, width, *anchor) else {
                    return (ScrollTarget::Tail, None);
                };
                let screen_row = (*target_screen_row).min(last_screen_row);
                let row = anchor.row().unwrap_or(row);
                let TranscriptViewportAnchor::Content {
                    node_id,
                    row_offset,
                    ..
                } = *anchor
                else {
                    return (
                        ScrollTarget::ExactRow(row.saturating_sub(screen_row)),
                        cursor_byte_col.map(|byte_col| TranscriptCursorTarget::ResolvedPosition {
                            row,
                            byte_col,
                        }),
                    );
                };
                let row_anchor = TranscriptRowAnchor {
                    id: node_id,
                    row_offset,
                };
                (
                    ScrollTarget::stable_row_delta(row, Some(row_anchor), -(screen_row as isize)),
                    cursor_byte_col.map(|byte_col| TranscriptCursorTarget::BlockPosition {
                        row_anchor,
                        planned_row: row,
                        byte_col,
                    }),
                )
            }
            TranscriptScrollIntent::SearchJump {
                anchor,
                target_screen_row,
                match_start_byte_col,
                match_end_byte_col,
            } => {
                let Some(row) = self.row_for_node_row(lua, width, *anchor) else {
                    return (ScrollTarget::Tail, None);
                };
                let screen_row = (*target_screen_row).min(last_screen_row);
                (
                    ScrollTarget::stable_row_delta(
                        row,
                        Some(anchor.row_anchor),
                        -(screen_row as isize),
                    ),
                    Some(TranscriptCursorTarget::Search {
                        anchor: *anchor,
                        start_byte_col: *match_start_byte_col,
                        end_byte_col: *match_end_byte_col,
                    }),
                )
            }
            TranscriptScrollIntent::RevealBlock {
                block_id,
                screen_padding_top,
                cursor,
            } => {
                let Some((start, block)) = self.block_target_row(lua, width, *block_id, 0) else {
                    return (ScrollTarget::Tail, None);
                };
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
                            row_offset: block.row_offset.saturating_add(at.row),
                            ..block
                        },
                        planned_row: start.saturating_add(at.row),
                        byte_col: at.byte_col,
                    }
                });
                let screen_padding_top = (*screen_padding_top).min(isize::MAX as RowIndex) as isize;
                (
                    ScrollTarget::stable_row_delta(start, Some(block), -screen_padding_top),
                    cursor,
                )
            }
            TranscriptScrollIntent::ScrollbarFraction {
                numerator,
                denominator,
            } if numerator < denominator => {
                let total_rows = self.total_rows(lua, width);
                let row = Self::scrollbar_fraction_scroll_top(
                    *numerator,
                    *denominator,
                    total_rows,
                    viewport_rows,
                );
                (ScrollTarget::ExactRow(row), None)
            }
            TranscriptScrollIntent::ScrollbarFraction { .. } => (ScrollTarget::Tail, None),
            TranscriptScrollIntent::ApproximateRowSeek(row) => (ScrollTarget::ExactRow(*row), None),
        }
    }

    fn resolve_cursor_target(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        target: TranscriptCursorTarget,
    ) -> Option<DocRange> {
        let (row, start_byte_col, end_byte_col) = match target {
            TranscriptCursorTarget::Search {
                anchor,
                start_byte_col,
                end_byte_col,
            } => (
                self.row_for_node_row(lua, width, anchor)?,
                start_byte_col,
                end_byte_col,
            ),
            TranscriptCursorTarget::ResolvedPosition { row, byte_col } => (row, byte_col, byte_col),
            TranscriptCursorTarget::BlockPosition {
                row_anchor,
                planned_row,
                byte_col,
            } => (
                self.row_for_anchor(lua, width, row_anchor)
                    .unwrap_or(planned_row),
                byte_col,
                byte_col,
            ),
        };
        (start_byte_col <= end_byte_col).then_some(DocRange {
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

    /// Scrolls within the rows that are already laid out.
    fn plan_exact_local_delta(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        viewport_rows: u16,
        scroll_top: RowIndex,
        rows: isize,
    ) -> Option<TranscriptProjectionPlan> {
        let exact = self.view.exact_viewport?;
        self.exact_viewport_rows(lua, width, viewport_rows)
            .filter(|state| state.rows.clamped_scroll == scroll_top)?;
        let inner = self.projection.plan_exact_row_tape_scroll(
            lua,
            &self.history,
            exact.tape,
            width,
            rows,
            viewport_rows,
        )?;
        let planned = inner.rows();
        let target = planned.clamped_scroll;
        let viewport_end = target.saturating_add(RowIndex::from(viewport_rows.max(1)));
        #[cfg(any(test, feature = "harness"))]
        self.trace_planned_frame(ScrollTarget::ExactRow(target));
        Some(TranscriptProjectionPlan {
            materialization: TranscriptMaterializationPlan::ExactRowTape(inner),
            repin_at_tail: rows > 0 && viewport_end >= planned.total_rows,
            cursor_target: None,
            scroll_anchor: TranscriptScrollAnchor::EstimatedRow(target),
            width,
            viewport_rows,
        })
    }

    pub(crate) fn plan_viewport_projection(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        viewport_rows: u16,
        window_scroll_top: RowIndex,
        follow_tail: bool,
    ) -> TranscriptProjectionPlan {
        let _perf = smelt_perf::perf::begin("transcript:plan_viewport_projection");
        #[cfg(test)]
        {
            self.projection_count = self.projection_count.saturating_add(1);
        }
        let width_changed = self.begin_width_change(width);
        if self.size != Some((width, viewport_rows)) {
            self.size = Some((width, viewport_rows));
            let budget = rendered_rows_budget(width, viewport_rows);
            self.projection.set_memory_budget(budget);
        }
        let previous_top = self.view.resolved_anchor.map(|anchor| anchor.top);
        let intent = self.viewport_intent(follow_tail, width_changed);
        #[cfg(any(test, feature = "harness"))]
        self.trace_resolved_intent(&intent);
        if matches!(intent, TranscriptScrollIntent::ResizeReflow) {
            self.reflow_viewport_anchor(lua, width);
        }
        let local_delta = match &intent {
            TranscriptScrollIntent::PreserveViewport => Some(0),
            TranscriptScrollIntent::UserDelta { rows } => Some(*rows),
            _ => None,
        };
        let pending = self.view.pending_projection.as_ref();
        let scroll_top = pending
            .and_then(|pending| pending.local_scroll_top)
            .zip(local_delta)
            .map_or(window_scroll_top, |(target, rows)| {
                add_signed_row(target, rows.saturating_neg())
            });
        let exact = local_delta.and_then(|rows| {
            self.plan_exact_local_delta(lua, width, viewport_rows, scroll_top, rows)
        });
        let scrolled = matches!(intent, TranscriptScrollIntent::UserDelta { .. });
        let keeps_anchor = matches!(
            intent,
            TranscriptScrollIntent::PreserveViewport | TranscriptScrollIntent::ResizeReflow
        ) || (scrolled && exact.is_none());
        let mut plan = match exact {
            Some(plan) => plan,
            None => {
                let (target, cursor_target) =
                    self.scroll_target_for_intent(lua, width, viewport_rows, scroll_top, &intent);
                #[cfg(any(test, feature = "harness"))]
                self.trace_render_input(&intent, window_scroll_top);
                let repin = intent.may_repin_when_semantic_tail_reached();
                let mut plan = self.plan_projection(lua, width, target, viewport_rows, repin);
                plan.cursor_target = cursor_target;
                plan
            }
        };
        if keeps_anchor {
            let top = self.view.resolved_anchor.map(|anchor| anchor.top);
            if let Some(anchor @ TranscriptScrollAnchor::Content(_)) = top.or(previous_top) {
                plan.scroll_anchor = anchor;
            }
        }
        plan
    }

    pub(super) fn plan_projection(
        &mut self,
        lua: &LuaRuntime,
        width: u16,
        scroll_target: ScrollTarget,
        viewport_rows: u16,
        repin_at_tail: bool,
    ) -> TranscriptProjectionPlan {
        let _perf = smelt_perf::perf::begin("transcript:plan_projection");
        let mut plan = |target| {
            self.projection
                .plan_projection(lua, &mut self.history, width, target, viewport_rows)
        };
        let mut inner = plan(scroll_target);
        if let ScrollTarget::ExactRow(row) = scroll_target {
            let last_top = inner
                .total_rows()
                .saturating_sub(RowIndex::from(viewport_rows.max(1)));
            if repin_at_tail && row >= last_top {
                inner = plan(ScrollTarget::Tail);
            }
        }
        #[cfg(any(test, feature = "harness"))]
        self.trace_planned_frame(scroll_target);
        TranscriptProjectionPlan {
            materialization: TranscriptMaterializationPlan::Projection(inner),
            repin_at_tail,
            cursor_target: None,
            scroll_anchor: match scroll_target {
                ScrollTarget::Tail => TranscriptScrollAnchor::Tail,
                ScrollTarget::ExactRow(row) => TranscriptScrollAnchor::EstimatedRow(row),
                ScrollTarget::StableRowDelta { row, delta, .. } => {
                    TranscriptScrollAnchor::EstimatedRow(add_signed_row(row, delta))
                }
            },
            width,
            viewport_rows,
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
            repin_at_tail,
            cursor_target,
            scroll_anchor,
            width,
            viewport_rows,
        } = plan;
        let projected = match materialization {
            TranscriptMaterializationPlan::ExactRowTape(exact) => self
                .projection
                .apply_exact_row_tape_scroll(buf, exact)
                .expect("exact transcript row tape changed before frame application"),
            TranscriptMaterializationPlan::Projection(inner) => {
                self.projection
                    .project_planned(lua, buf, &mut self.history, theme, inner)
            }
        };
        // Placing the marks measures their blocks, so it comes before the view
        // takes its rows. The view counts rows as the document does then.
        self.measure_marks(lua, width, self.marks);
        let mut rows = self.projection.follow_measured_rows(projected);
        let tape = self
            .projection
            .exact_row_tape_handle(rows)
            .expect("projected transcript rows must belong to the current exact row tape");
        let viewport_end = rows
            .clamped_scroll
            .saturating_add(RowIndex::from(viewport_rows.max(1)));
        rows.total_rows = rows.total_rows.max(rows.row_base);
        if rows.clamped_scroll > 0 {
            rows.total_rows = rows.total_rows.max(viewport_end);
        }
        debug_assert!(
            rows.covers_viewport(rows.clamped_scroll, viewport_rows.max(1)),
            "planned transcript viewport {}..{viewport_end} escaped exact backing {:?}",
            rows.clamped_scroll,
            rows.materialized_range(),
        );
        let cursor_range = cursor_target
            .and_then(|target| self.resolve_cursor_target(lua, width, target))
            .filter(|range| rows.contains_abs_row(range.start.row));
        self.capture_viewport_anchor(
            lua,
            width,
            rows.clamped_scroll,
            viewport_rows,
            scroll_anchor,
        );
        self.view.navigation_anchor = self
            .content_anchor_at_or_after_row(lua, width, rows.clamped_scroll, viewport_rows)
            .map(|(anchor, _)| anchor.into());
        self.view.exact_viewport = Some(TranscriptExactViewport {
            tape,
            width,
            total_rows: rows.total_rows,
        });
        let (first_row, anchors) = self.projection.materialized_row_anchors();
        self.view.presented_rows = TranscriptPresentedRows { first_row, anchors };
        self.view.pending_projection = None;
        let at_tail = !self.lacks_end
            && (self.view.at_tail
                || (repin_at_tail && viewport_end >= self.total_rows(lua, width)));
        if at_tail {
            self.view.needs_tail_repin = false;
        }
        #[cfg(any(test, feature = "harness"))]
        self.trace_applied_frame(lua, width, viewport_rows, rows, false);
        AppliedTranscriptViewport {
            materialized_rows: rows,
            scroll_state: if at_tail {
                VerticalScroll::Tail
            } else {
                VerticalScroll::Pinned
            },
            cursor_range,
        }
    }
}
