//! Window scrolling and the transcript scroll contract.
//!
//! The transcript scroll model treats user input as semantic intent over
//! content, not as a durable assignment to `Window::scroll_top`.
//!
//! Contract:
//!
//! - Wheel deltas are local content movement. A wheel tick requests movement by
//!   the input policy's row delta from the current visible anchor. Repeated
//!   ticks must not speed up, slow down, or reverse because unloaded extent
//!   estimates refined while the gesture was in flight.
//! - Drag autoscroll is the same local content movement as wheel scrolling,
//!   driven by edge ticks while selection state remains in document
//!   coordinates. Each tick advances by the configured content-row amount until
//!   a real content boundary is reached.
//! - Scrollbar clicks and drags are coarse far-seek intents. They may use stable
//!   unloaded record estimates to choose an initial record window, but
//!   the resolved viewport must be re-anchored to exact materialized content
//!   before text, selection, actions, or hit testing are exposed.
//! - Tail-follow is a mode, not a request for the latest numeric total row. It
//!   remains pinned to the semantic tail while appends and extent observations
//!   update the scrollbar projection.
//! - Resize and reflow preserve the visible content anchor and row bias across
//!   width changes. They do not reinterpret the previous `scroll_top` as a new
//!   exact row in a different layout.
//! - Estimate refinement can update scrollbar totals and coarse seek math, but
//!   it cannot move visible content. Exact observations gathered during a frame
//!   must leave the top visible content anchor stable unless the user supplied a
//!   new intent or the viewport reached a real boundary.

use crate::app::transcript::{TranscriptProjectionRestore, TranscriptSearchAnchor};
use crate::app::TuiApp;
use crate::smelt_edit::{RowIndex, WinId};
use smelt_transcript::transcript_model::BlockId;
use smelt_view::transcript_scene::RenderNodeId;

/// Where a block reveal puts the cursor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TranscriptRevealCursor {
    /// On the block's first row, at `byte_col`.
    BlockStart { byte_col: usize },
    /// At the start of the block's text, past any padding or header chrome.
    TextStart,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TranscriptScrollIntent {
    Tail,
    PreserveViewport,
    UserDelta {
        rows: isize,
    },
    ExactContentAnchor(TranscriptViewportAnchor),
    SearchJump {
        anchor: TranscriptSearchAnchor,
        target_screen_row: RowIndex,
        match_start_byte_col: usize,
        match_end_byte_col: usize,
    },
    RevealBlock {
        record_index: usize,
        block_id: BlockId,
        screen_padding_top: RowIndex,
        cursor: Option<TranscriptRevealCursor>,
    },
    RevealFirstRecord {
        screen_padding_top: RowIndex,
        cursor: Option<TranscriptRevealCursor>,
    },
    ResizeReflow {
        previous_width: u16,
    },
    ScrollbarFraction {
        numerator: u64,
        denominator: u64,
    },
    ApproximateRowSeek(RowIndex),
    RevealPosition {
        anchor: TranscriptViewportAnchor,
        target_screen_row: RowIndex,
        /// Puts the cursor on the anchor, at this byte column.
        cursor_byte_col: Option<usize>,
        /// Follow the tail when the revealed viewport ends on it.
        follow_at_tail: bool,
    },
}

impl TranscriptScrollIntent {
    pub(crate) fn is_explicit_tail_intent(&self) -> bool {
        match self {
            Self::Tail => true,
            Self::ScrollbarFraction {
                numerator,
                denominator,
            } => *numerator >= (*denominator).max(1),
            Self::ApproximateRowSeek(_) => true,
            Self::PreserveViewport
            | Self::UserDelta { .. }
            | Self::ExactContentAnchor(_)
            | Self::RevealPosition { .. }
            | Self::SearchJump { .. }
            | Self::RevealBlock { .. }
            | Self::RevealFirstRecord { .. }
            | Self::ResizeReflow { .. } => false,
        }
    }

    pub(crate) fn may_repin_when_semantic_tail_reached(&self) -> bool {
        match self {
            Self::UserDelta { rows } => *rows > 0,
            Self::RevealPosition { follow_at_tail, .. } => *follow_at_tail,
            _ => self.is_explicit_tail_intent(),
        }
    }

    pub(crate) fn is_downward_local_delta(&self) -> bool {
        match self {
            Self::UserDelta { rows } => *rows > 0,
            _ => false,
        }
    }
}

/// A place in the transcript a viewport can be put at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TranscriptViewportAnchor {
    Tail,
    Content {
        virtual_row: RowIndex,
        record_index: usize,
        block_id: BlockId,
        node_id: RenderNodeId,
        row_offset: RowIndex,
    },
    EstimatedRow(RowIndex),
}

impl TranscriptViewportAnchor {
    /// The row this anchor had when it was taken; the tail has none.
    pub(crate) fn row(&self) -> Option<RowIndex> {
        match self {
            Self::Tail => None,
            Self::Content { virtual_row, .. } => Some(*virtual_row),
            Self::EstimatedRow(row) => Some(*row),
        }
    }
}

pub(crate) enum WindowScrollCommand {
    By { rows: isize, duration_ms: u16 },
    Pin(RowIndex),
    Tail,
}

pub(crate) struct WindowScrollSnapshot {
    pub(crate) top: RowIndex,
    pub(crate) follow: bool,
    pub(crate) total: RowIndex,
    pub(crate) viewport: u16,
    pub(crate) max: RowIndex,
    pub(crate) overflow: bool,
    pub(crate) at_bottom: bool,
    pub(crate) needs_tail_repin: bool,
}

impl WindowScrollSnapshot {
    pub(crate) fn is_pinned_to_tail(&self, window: &crate::smelt_edit::Window) -> bool {
        let document_view = window.document_view_state();
        !self.follow
            && self.viewport > 0
            && self.at_bottom
            && !window.selection_active()
            && document_view.selection_anchor.is_none()
            && !document_view.pointer_press_active()
    }
}

/// The signed distance from `before` to `after`.
pub(crate) fn signed_row_delta(before: RowIndex, after: RowIndex) -> isize {
    let distance = isize::try_from(after.abs_diff(before)).unwrap_or(isize::MAX);
    if after >= before {
        distance
    } else {
        -distance
    }
}

impl TuiApp {
    pub(crate) fn window_scroll_snapshot(&self, window_id: WinId) -> Option<WindowScrollSnapshot> {
        let window = self.ui.win(window_id)?;
        let total = self
            .ui
            .buf(window.buf)
            .map(|buffer| window.scroll_row_total(buffer))
            .unwrap_or(0);
        let viewport = window
            .viewport
            .map(|viewport| viewport.rect.height)
            .unwrap_or(0);
        let max = window.max_scroll_top(total, viewport);
        let top = window.scroll_top().min(max);
        let overflow = total > RowIndex::from(viewport);
        let numeric_at_bottom = top >= crate::smelt_edit::tail_scroll_top(total, viewport);
        let semantic_needs_tail_repin = window_id == crate::app::TRANSCRIPT_WIN
            && self.conversation.transcript().needs_tail_repin();
        let needs_tail_repin = overflow && (semantic_needs_tail_repin || !numeric_at_bottom);
        Some(WindowScrollSnapshot {
            top,
            follow: window.is_following_tail(),
            total,
            viewport,
            max,
            overflow,
            at_bottom: numeric_at_bottom && !semantic_needs_tail_repin,
            needs_tail_repin,
        })
    }

    pub(crate) fn scroll_window(&mut self, win_id: WinId, scroll: WindowScrollCommand) {
        let Some(win) = self.ui.win(win_id) else {
            return;
        };
        let is_transcript = win_id == crate::app::TRANSCRIPT_WIN;
        let window_scroll_before = is_transcript.then(|| self.transcript_scroll_top());
        let buf_id = win.buf;

        match scroll {
            WindowScrollCommand::By { rows, duration_ms } => {
                if rows != 0 && win.viewport.is_some() {
                    let delta = self.scroll.relative(
                        win_id,
                        rows,
                        duration_ms,
                        self.core.clock.instant_now(),
                    );
                    self.pan_window(win_id, delta, "lua_scroll_by");
                    self.request_urgent_render();
                }
            }
            WindowScrollCommand::Pin(target) => {
                self.scroll.cancel_window(win_id);
                let viewport_rows = win.viewport.map(|v| v.rect.height).unwrap_or(0);
                let resolved_scroll = {
                    let (win, buf) = self.ui.win_and_buf_mut(win_id, buf_id);
                    if let (Some(win), Some(buf)) = (win, buf) {
                        win.scroll_to_preserving_cursor_screen_row(target, buf, viewport_rows);
                        win.pin_current_scroll();
                        Some(win.scroll_top())
                    } else {
                        None
                    }
                };
                if let (true, Some(scroll_top), Some(window_scroll_before)) =
                    (is_transcript, resolved_scroll, window_scroll_before)
                {
                    self.record_transcript_scroll_intent(
                        "lua_scroll",
                        TranscriptScrollIntent::ExactContentAnchor(
                            TranscriptViewportAnchor::EstimatedRow(scroll_top),
                        ),
                        window_scroll_before,
                    );
                    self.request_urgent_render();
                }
            }
            WindowScrollCommand::Tail => {
                self.scroll.cancel_window(win_id);
                if let (true, Some(window_scroll_before)) = (is_transcript, window_scroll_before) {
                    self.record_transcript_scroll_intent(
                        "lua_scroll_tail",
                        TranscriptScrollIntent::Tail,
                        window_scroll_before,
                    );
                    self.request_urgent_render();
                    return;
                }

                let (win, buf) = self.ui.win_and_buf_mut(win_id, buf_id);
                if let (Some(win), Some(buf)) = (win, buf) {
                    win.jump_to_bottom(buf);
                }
            }
        }
    }

    pub(crate) fn record_transcript_scroll_intent(
        &mut self,
        label: impl Into<String>,
        intent: TranscriptScrollIntent,
        window_scroll_before: RowIndex,
    ) {
        self.record_transcript_scroll_intent_for_projection(
            label,
            intent,
            window_scroll_before,
            TranscriptProjectionRestore::default(),
            None,
        );
    }

    /// `label` and `window_scroll_before` only describe the input to the scroll trace.
    #[cfg_attr(not(any(test, feature = "harness")), allow(unused_variables))]
    pub(crate) fn record_transcript_scroll_intent_for_projection(
        &mut self,
        label: impl Into<String>,
        mut intent: TranscriptScrollIntent,
        window_scroll_before: RowIndex,
        mut restore: TranscriptProjectionRestore,
        local_scroll_top: Option<RowIndex>,
    ) {
        self.forget_heading();
        if matches!(&intent, TranscriptScrollIntent::UserDelta { .. })
            && restore.cursor_screen_row.is_none()
        {
            restore.cursor_screen_row = self
                .ui
                .win(crate::app::TRANSCRIPT_WIN)
                .filter(|win| {
                    win.selection_active() && !win.document_view_state().pointer_press_active()
                })
                .and_then(|win| {
                    let viewport_rows = win.viewport?.rect.height;
                    let logical_scroll_top = self
                        .conversation
                        .transcript()
                        .local_command_scroll_top(win.scroll_top());
                    let cursor_row = win.document_view_state().cursor.row;
                    Some(crate::smelt_edit::Window::screen_row_or_edge(
                        cursor_row,
                        logical_scroll_top,
                        viewport_rows,
                    ))
                });
        }
        if intent.is_downward_local_delta()
            && self
                .ui
                .win(crate::app::TRANSCRIPT_WIN)
                .is_some_and(|win| win.is_following_tail() && !win.selection_active())
        {
            intent = TranscriptScrollIntent::Tail;
        }
        let keep_tail_follow_until_projection = intent.is_explicit_tail_intent()
            && self
                .ui
                .win(crate::app::TRANSCRIPT_WIN)
                .is_some_and(|win| win.is_following_tail());
        if !matches!(&intent, TranscriptScrollIntent::Tail) && !keep_tail_follow_until_projection {
            if let Some(win) = self.ui.win_mut(crate::app::TRANSCRIPT_WIN) {
                win.pin_current_scroll();
            }
        }
        self.conversation.transcript_mut().set_pending_projection(
            intent,
            restore,
            local_scroll_top,
        );
        #[cfg(any(test, feature = "harness"))]
        {
            let scroll_top = self.transcript_scroll_top();
            self.conversation
                .transcript_mut()
                .trace_pending_scroll_input(label.into(), window_scroll_before, scroll_top);
        }
    }
}
