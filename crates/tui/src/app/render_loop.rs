//! Per-frame render loop: resolves the Lua-composed layout, commits transcript
//! projection and observers, dispatches per-window Lua renderers, synchronizes
//! prompt input, then paints the prepared frame.

use crate::app::TuiApp;
use crate::content::layout;
use protocol::TurnEvent;

pub(super) fn is_engine_continuation(event: &protocol::EngineEvent) -> bool {
    matches!(
        event,
        protocol::EngineEvent::Turn(TurnEvent::ReasoningPartDelta { .. })
            | protocol::EngineEvent::Turn(TurnEvent::TextDelta { .. })
            | protocol::EngineEvent::Turn(TurnEvent::ToolCallDraftDelta { .. })
            | protocol::EngineEvent::Turn(TurnEvent::ToolOutput { .. })
            | protocol::EngineEvent::EngineAskDelta { .. }
    )
}

pub(crate) const CONTINUATION_FRAME_INTERVAL: std::time::Duration =
    std::time::Duration::from_millis(16);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FrameUrgency {
    /// The next frame on the frame grid.
    Continuation,
    /// A frame at this instant, or on the frame grid if that is later.
    Animation(std::time::Instant),
    Urgent,
}

/// How often a terminal that takes no output is looked at again.
const STALLED_TERMINAL_RETRY: std::time::Duration = std::time::Duration::from_millis(250);

impl FrameUrgency {
    /// When the frame is due after a frame at `last`; `None` is now.
    fn due_at(self, last: Option<std::time::Instant>) -> Option<std::time::Instant> {
        let grid = last.map(|last| last + CONTINUATION_FRAME_INTERVAL);
        match self {
            Self::Urgent => None,
            Self::Continuation => grid,
            Self::Animation(at) => Some(grid.map_or(at, |grid| grid.max(at))),
        }
    }

    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Urgent, _) | (_, Self::Urgent) => Self::Urgent,
            (Self::Animation(left), Self::Animation(right)) => Self::Animation(left.min(right)),
            // The grid is never later than an animation deadline clamped to it.
            (Self::Continuation, _) | (_, Self::Continuation) => Self::Continuation,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct PendingFrameTrace {
    id: u64,
    requested_at_us: u64,
    urgency: FrameUrgency,
    /// Streamed output is waiting to be painted.
    streamed: bool,
    /// UI state changed, so the frame is composed again. Otherwise only
    /// present-time effects changed and the last composed frame is reused.
    compose: bool,
}

#[derive(Debug)]
pub(crate) struct FrameScheduler {
    pending: Option<PendingFrameTrace>,
    next_id: u64,
    last_frame_at: Option<std::time::Instant>,
}

impl Default for FrameScheduler {
    fn default() -> Self {
        Self {
            pending: None,
            next_id: 1,
            last_frame_at: None,
        }
    }
}

impl FrameScheduler {
    pub(crate) fn request(&mut self, urgency: FrameUrgency) {
        self.request_pending(urgency, false, true);
    }

    /// Request a frame that only presents again: present-time effects such
    /// as frame paints and the stream reveal changed, and nothing they draw
    /// over did.
    pub(crate) fn request_present(&mut self, urgency: FrameUrgency) {
        self.request_pending(urgency, false, false);
    }

    /// Request a frame that paints streamed output: engine deltas or queued
    /// transcript work. Such a frame is painted before the next engine event,
    /// which may finish or replace that output.
    pub(crate) fn request_stream(&mut self) {
        self.request_pending(FrameUrgency::Continuation, true, true);
    }

    fn request_pending(&mut self, urgency: FrameUrgency, streamed: bool, compose: bool) {
        if let Some(pending) = &mut self.pending {
            pending.urgency = pending.urgency.merge(urgency);
            pending.streamed |= streamed;
            pending.compose |= compose;
            return;
        }
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let requested_at_us = smelt_perf::perf::timestamp_us();
        self.pending = Some(PendingFrameTrace {
            id,
            requested_at_us,
            urgency,
            streamed,
            compose,
        });
        smelt_perf::perf::record_value("frame:requested:id", id);
        smelt_perf::perf::record_value("frame:requested:at_us", requested_at_us);
    }

    pub(crate) fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    #[cfg(test)]
    pub(crate) fn needs_composition(&self) -> bool {
        self.pending.is_some_and(|frame| frame.compose)
    }

    pub(crate) fn has_pending_stream(&self) -> bool {
        self.pending.is_some_and(|pending| pending.streamed)
    }

    pub(crate) fn is_due(&self, now: std::time::Instant) -> bool {
        let Some(pending) = self.pending else {
            return false;
        };
        pending
            .urgency
            .due_at(self.last_frame_at)
            .is_none_or(|due| now >= due)
    }

    pub(crate) fn next_delay(&self, now: std::time::Instant) -> Option<std::time::Duration> {
        let pending = self.pending?;
        Some(
            pending
                .urgency
                .due_at(self.last_frame_at)
                .map_or(std::time::Duration::ZERO, |due| {
                    due.saturating_duration_since(now)
                }),
        )
    }

    fn begin_frame(&mut self, now: std::time::Instant) -> Option<PendingFrameTrace> {
        self.last_frame_at = Some(now);
        self.pending.take()
    }

    fn record_flushed(trace: PendingFrameTrace) {
        let flushed_at_us = smelt_perf::perf::timestamp_us();
        smelt_perf::perf::record_value("frame:flushed:id", trace.id);
        smelt_perf::perf::record_value(
            "frame:request_to_flush:us",
            flushed_at_us.saturating_sub(trace.requested_at_us),
        );
        smelt_perf::perf::record_value("frame:flushed:at_us", flushed_at_us);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EngineOutputDrainOutcome {
    Drained,
    FrameBoundary,
}

fn record_transcript_projection_pending(
    pending: crate::app::transcript::TranscriptProjectionPending,
) {
    use crate::app::transcript::TranscriptProjectionPending;

    let metric = match pending {
        TranscriptProjectionPending::CommandTarget => {
            "transcript:projection_pending:command_target"
        }
        TranscriptProjectionPending::LocalDelta => "transcript:projection_pending:local_delta",
        TranscriptProjectionPending::PreserveViewport => {
            "transcript:projection_pending:preserve_viewport"
        }
        TranscriptProjectionPending::TailRecordWindow => {
            "transcript:projection_pending:tail_record_window"
        }
        TranscriptProjectionPending::FarSeek => "transcript:projection_pending:far_seek",
    };
    smelt_perf::perf::record_value(metric, 1);
}

fn sync_retained_transcript_window(
    ui: &mut crate::smelt_edit::Ui,
    request: crate::smelt_edit::MaterializeRequest,
) {
    // Reveal the cursor only in frames that resolve the tail. A selection or a
    // scrollbar or pointer capture holds the viewport, as in
    // `resolve_tail_scrolls`, so a reveal would move it with nothing to undo it.
    let follow_tail = ui.should_follow_tail(request.win);
    let (win, buf) = ui.win_and_buf_mut(request.win, request.buf);
    let (Some(win), Some(buf)) = (win, buf) else {
        return;
    };
    if win.has_materialized_rows() {
        let viewport_rows = win
            .materialized_rows()
            .map_or(request.rect.height, |materialized| {
                if materialized.covers_viewport(win.scroll_top(), request.rect.height) {
                    request.rect.height
                } else {
                    win.retain_prepared_viewport_height()
                        .unwrap_or(request.rect.height)
                        .min(request.rect.height)
                }
            });
        if follow_tail {
            win.reveal_row_cursor(buf, viewport_rows);
        }
        if let Some(materialized) = win.materialized_rows() {
            if let Some(retained_scroll) =
                materialized.nearest_backed_scroll_top(win.scroll_top(), viewport_rows)
            {
                if retained_scroll != win.scroll_top() {
                    win.set_resolved_scroll(retained_scroll);
                }
            }
            debug_assert!(
                materialized.covers_viewport(win.scroll_top(), viewport_rows),
                "retained transcript viewport {:?} escaped exact backing {:?} (projected_scroll={}, following_tail={})",
                materialized.viewport_range(win.scroll_top(), viewport_rows),
                materialized.materialized_range(),
                materialized.clamped_scroll,
                win.is_following_tail()
            );
        }
    } else {
        let text = buf.text();
        win.clamp_anchors_to_source(&text);
    }
    win.scroll_left = 0;
}

/// Keeps the view's marks on their content: they follow rows that get
/// measured. Run it before the projection, so windows keep the selection
/// start's record, and after it, so the marks match the rows the projection
/// measured. After a width change, the projection places them by their text.
/// A cursor that ends no selection keeps its screen row instead.
fn keep_transcript_marks(
    transcript: &mut crate::app::transcript::TranscriptDocument,
    lua: &smelt_core::lua::runtime::LuaRuntime,
    ui: &mut crate::smelt_edit::Ui,
    win: crate::smelt_edit::WinId,
    width: u16,
) {
    let Some(shown) = ui.win(win).map(|win| win.document_view_state().marks()) else {
        return;
    };
    let keep_cursor = shown.selection_anchor.is_some();
    let kept = transcript.keep_marks(lua, width, shown, keep_cursor);
    if kept == shown {
        return;
    }
    if let Some(win) = ui.win_mut(win) {
        let mut state = win.document_view_state();
        state.set_marks(kept);
        win.set_document_view_state(state);
    }
}

fn prepare_transcript_window(
    transcript: &mut crate::app::transcript::TranscriptDocument,
    lua: &smelt_core::lua::runtime::LuaRuntime,
    theme: &std::sync::Arc<crate::smelt_edit::Theme>,
    ui: &mut crate::smelt_edit::Ui,
    request: crate::smelt_edit::MaterializeRequest,
    search: Option<crate::app::transcript::TranscriptSearchRangeAnchor>,
) -> Option<crate::app::transcript::TranscriptSearchMatch> {
    if request.document_handle != Some(crate::app::TRANSCRIPT_DOCUMENT) {
        return None;
    }
    let viewport_rows = request.rect.height;
    let pending_restore;
    let fallback_cursor_screen_row = ui
        .win(request.win)
        .and_then(|win| win.cursor_screen_row(viewport_rows));
    let transcript_cursor_range;
    let settled_search_match;
    {
        let _p = smelt_perf::perf::begin("compositor:project_transcript");
        let width = request.content_width.max(1);
        let previous_content_width = ui
            .win(request.win)
            .and_then(|win| win.viewport.map(|viewport| viewport.content_width));
        let width_changed = previous_content_width.is_some_and(|previous| previous != width);
        let mut search_anchor = search.filter(|_| !request.follow_tail);
        if let Some(search) = &mut search_anchor {
            transcript.prepare_search_jump(lua, width, theme, width_changed, search);
        }
        keep_transcript_marks(transcript, lua, ui, request.win, width);
        let plan = transcript.plan_viewport_projection_measured(
            lua,
            width,
            crate::app::transcript::TranscriptViewportProjectionInput {
                fallback_scroll_top: request.scroll_top,
                follow_tail: request.follow_tail,
                width_changed,
                previous_width: previous_content_width,
            },
            viewport_rows,
        );
        let plan = match plan {
            Ok(plan) => plan,
            Err(error) => {
                record_transcript_projection_pending(error);
                sync_retained_transcript_window(ui, request);
                return None;
            }
        };
        pending_restore = transcript.take_pending_projection_restore();
        let buf = ui.buf_mut(request.buf)?;
        let applied = transcript.project_applied_viewport(lua, buf, theme, plan);
        let desired_scroll_state = applied.scroll_state;
        transcript_cursor_range = applied.cursor_range.filter(|range| {
            search_anchor.as_ref().is_none_or(|anchor| {
                super::search::projected_match_is_intact(
                    buf,
                    applied.materialized_rows,
                    *range,
                    &anchor.query,
                )
            })
        });
        settled_search_match = search_anchor.and_then(|mut anchor| {
            anchor.matched.range = transcript_cursor_range?;
            Some(anchor.matched)
        });
        let tdata = applied.materialized_rows;
        let backing_lines_tick = buf.lines_tick();
        debug_assert!(
            applied.has_exact_backing(viewport_rows),
            "interactive transcript projection escaped exact backing"
        );
        // Before the window takes the new total, which clamps its cursor.
        keep_transcript_marks(transcript, lua, ui, request.win, width);
        if let Some(win) = ui.win_mut(request.win) {
            debug_assert!(tdata.total_rows >= tdata.row_base);
            debug_assert!(
                tdata.clamped_scroll <= tdata.total_rows.saturating_sub(viewport_rows as _)
            );
            win.apply_materialized_rows_at_tick(tdata, backing_lines_tick);
            win.apply_projected_scroll(tdata.clamped_scroll, desired_scroll_state);
        }
    }
    let (win, buf) = ui.win_and_buf_mut(request.win, request.buf);
    let mut placed = None;
    if let (Some(win), Some(buf)) = (win, buf) {
        let mut restore = crate::smelt_edit::DocumentViewScreenRowRestore {
            cursor: pending_restore.cursor_screen_row,
            cursor_selection: crate::smelt_edit::CursorScreenRowSelection::RestoreActiveSelection,
        };
        if settled_search_match.is_some() {
            restore.cursor = None;
            restore.cursor_selection =
                crate::smelt_edit::CursorScreenRowSelection::SkipActiveSelection;
        } else if restore.cursor.is_none() && pending_restore.cursor_document_position.is_none() {
            restore.cursor = fallback_cursor_screen_row;
            restore.cursor_selection =
                crate::smelt_edit::CursorScreenRowSelection::SkipActiveSelection;
        }
        win.restore_document_view_screen_rows(buf, restore);
        if let Some(cursor) = pending_restore.cursor_document_position {
            let mut state = win.document_view_state();
            state.cursor = cursor;
            win.set_document_view_state(state);
        }
        win.follow_pointer_drag(buf);
        if let Some(range) = transcript_cursor_range {
            if win.set_viewer_doc_cursor(buf, range.start) {
                placed = settled_search_match;
            }
        }
    }
    sync_retained_transcript_window(ui, request);
    placed
}

impl TuiApp {
    fn prepare_committed_transcript_view(
        &mut self,
        focused: bool,
    ) -> Option<crate::smelt_edit::PreparedWindowRequest> {
        self.complete_pending_transcript_details();
        let theme = self.ui.theme().clone();
        let mut transcript_search_anchor = self
            .overlays
            .search_session()
            .filter(|session| session.target == crate::app::TRANSCRIPT_WIN)
            .filter(|_| {
                self.conversation
                    .transcript()
                    .has_pending_search_projection()
            })
            .and_then(|session| session.transcript_anchor());
        let mut transcript_search_match_after_projection = None;
        let lua = self.lua.execution();
        let prepared_transcript = {
            let core = &mut self.core;
            let conversation = &mut self.conversation;
            let ui = &mut self.ui;
            smelt_core::host::scope_core(core, || {
                ui.prepare_split_window_with(crate::app::TRANSCRIPT_WIN, |ui, request| {
                    let projection_is_current = ui
                        .win(request.win)
                        .and_then(|win| {
                            ui.buf(request.buf).map(|buf| {
                                conversation.transcript().projected_view_is_current(
                                    &lua,
                                    buf,
                                    request.content_width.max(1),
                                    request.rect.height,
                                    request.scroll_top,
                                    win.materialized_rows(),
                                )
                            })
                        })
                        .unwrap_or(false);
                    if projection_is_current {
                        if !request.follow_tail {
                            conversation.transcript_mut().prime_local_scroll_base(
                                &lua,
                                request.content_width.max(1),
                                request.rect.height,
                                request.scroll_top,
                            );
                        }
                        #[cfg(any(test, feature = "harness"))]
                        if !conversation.transcript().window_load_is_pending() {
                            conversation.transcript_mut().trace_retained_frame(
                                &lua,
                                request.content_width.max(1),
                                request.rect.height,
                            );
                        }
                        sync_retained_transcript_window(ui, request);
                    } else {
                        transcript_search_match_after_projection = prepare_transcript_window(
                            conversation.transcript_mut(),
                            &lua,
                            &theme,
                            ui,
                            request,
                            transcript_search_anchor.take(),
                        );
                    }
                })
            })
        };
        if let Some(prepared) = prepared_transcript {
            let adjusted_scroll = self
                .ui
                .win_mut(prepared.win)
                .and_then(crate::smelt_edit::Window::sync_materialized_scroll_top);
            if let Some(scroll_top) = adjusted_scroll {
                self.conversation
                    .transcript_mut()
                    .reanchor_retained_viewport(
                        &lua,
                        prepared.content_width.max(1),
                        prepared.viewport_rect.height,
                        scroll_top,
                    );
            }
        }
        self.sync_transcript_scrollbar_displays();
        let transcript_visible = prepared_transcript.is_some();
        if let Some(matched) = transcript_search_match_after_projection {
            self.overlays
                .replace_current_transcript_search_match(matched);
        }
        {
            let _perf = smelt_perf::perf::begin("compositor:capture_committed_transcript_view");
            self.capture_committed_transcript_view(
                focused && transcript_visible,
                transcript_visible,
            );
        }
        self.dispatch_pending_transcript_window_load();
        prepared_transcript
    }

    /// Paint each transcript-backed thumb where a pending scrollbar seek is
    /// headed while its record window loads, and among the entries that this
    /// UI does not have yet.
    fn sync_transcript_scrollbar_displays(&mut self) {
        let windows = [
            Some(crate::app::TRANSCRIPT_WIN),
            self.session_preview_window(),
        ];
        for window in windows.into_iter().flatten() {
            let pending = self
                .ui
                .win(window)
                .and_then(|window| window.viewport)
                .and_then(|viewport| viewport.scrollbar)
                .and_then(|bar| {
                    self.transcript_document_for_window(window)?
                        .pending_scrollbar_display_scroll_top(bar.total_rows, bar.viewport_rows)
                });
            if let Some(window) = self.ui.win_mut(window) {
                window.set_scrollbar_display_scroll_top(pending);
            }
        }
        let rows_above = self.estimated_rows_above_transcript();
        self.transcript_win_mut()
            .set_scrollbar_rows_above(rows_above);
    }

    fn transcript_document_for_window(
        &self,
        window: crate::smelt_edit::WinId,
    ) -> Option<&crate::app::transcript::TranscriptDocument> {
        if window == crate::app::TRANSCRIPT_WIN {
            Some(self.conversation.transcript())
        } else {
            self.session_preview_document(window)
        }
    }

    fn dispatch_pending_transcript_window_load(&mut self) {
        self.fetch_earlier_entries();
        let context_id = self.conversation.transcript().load_context_id();
        if let Some(loader) = self.transcript_window_loader.as_ref() {
            loader.set_context(context_id);
        }
        let Some(request) = self
            .conversation
            .transcript_mut()
            .take_pending_window_request()
        else {
            return;
        };
        let loader = self.transcript_window_loader.get_or_insert_with(|| {
            crate::app::transcript_record_loader::TranscriptWindowLoader::spawn(
                self.platform.app_event_sender(),
            )
        });
        loader.request(request);
    }

    fn capture_committed_transcript_view(&mut self, focused: bool, visible: bool) {
        let (width, height, content_width, scrollable, following_tail, at_top, at_bottom, cursor) = {
            let win = self.transcript_win();
            let viewport = visible.then_some(win.viewport).flatten();
            let width = viewport.map(|viewport| viewport.rect.width).unwrap_or(0);
            let height = viewport.map(|viewport| viewport.rect.height).unwrap_or(0);
            let content_width = viewport.map(|viewport| viewport.content_width).unwrap_or(0);
            let total = self
                .ui
                .buf(win.buf)
                .map(|buf| win.scroll_row_total(buf))
                .unwrap_or(0);
            let max = total.saturating_sub(height as u64);
            let top = win.scroll_top().min(max);
            let cursor = if focused {
                win.cursor_screen_row(height)
            } else {
                None
            };
            (
                width,
                height,
                content_width,
                viewport.is_some() && total > height as u64,
                win.is_following_tail(),
                viewport.is_some() && top == 0,
                viewport.is_some() && top >= max,
                cursor,
            )
        };
        let state = crate::app::TranscriptViewState {
            session_id: self.conversation.session().id.clone(),
            navigation_generation: self
                .conversation
                .transcript()
                .history()
                .navigation_generation(),
            anchor: self.conversation.transcript().current_navigation_anchor(),
            width,
            height,
            content_width,
            scrollable,
            following_tail,
            at_top,
            at_bottom,
            focused,
            cursor_viewport_row: cursor,
        };
        self.conversation.commit_transcript_view(state);
    }

    fn dispatch_committed_transcript_view(&mut self) -> bool {
        let Some(view) = self.conversation.committed_transcript_view() else {
            return false;
        };
        let callbacks = self
            .lua
            .shared()
            .transcript_view_watchers
            .pending_callbacks(self.lua.lua(), view.revision);
        let prepared: Vec<(mlua::Function, mlua::AnyUserData)> = callbacks
            .into_iter()
            .filter_map(|callback| {
                self.lua
                    .lua()
                    .create_userdata(crate::lua::api::transcript::LuaTranscriptView::new(
                        view.clone(),
                    ))
                    .ok()
                    .map(|payload| (callback, payload))
            })
            .collect();
        let invoked = !prepared.is_empty();
        let lua = self.lua.execution();
        crate::lua::scope_app(self, move || {
            for (callback, payload) in prepared {
                if let Err(error) = callback.call::<()>(payload) {
                    lua.record_error(format!("transcript view watcher: {error}"));
                }
            }
        });
        invoked
    }

    pub(crate) fn render_normal(&mut self) {
        self.render_normal_to(&mut smelt_term::Output);
    }

    /// Drain one bounded batch from a continuously-ready engine output queue.
    /// `FrameBoundary` tells the caller to paint before processing more output.
    pub(crate) fn drain_ready_engine_outputs_for_frame_to<W: std::io::Write>(
        &mut self,
        out: &mut W,
    ) -> EngineOutputDrainOutcome {
        let drain_started_at = self.core.clock.instant_now();
        let mut drained_outputs = 0;
        while drained_outputs < crate::app::READY_QUEUE_DRAIN_MAX_ITEMS_PER_FRAME
            && (drained_outputs == 0
                || self
                    .core
                    .clock
                    .instant_now()
                    .saturating_duration_since(drain_started_at)
                    < crate::app::READY_QUEUE_DRAIN_MAX_DURATION)
        {
            let output = match self.core.engine.try_recv_output() {
                Ok(output) => output,
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                    return EngineOutputDrainOutcome::Drained;
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                    protocol::log::entry(
                        protocol::log::Level::Warn,
                        "engine_stop",
                        &serde_json::json!({
                            "reason": "channel_disconnected",
                            "source": "try_recv_drain",
                        }),
                    );
                    self.conversation.runtime.questions_disconnected();
                    self.discard_turn(crate::app::TurnEnd::Errored {
                        kind: None,
                        retry_at_ms: None,
                    });
                    return EngineOutputDrainOutcome::Drained;
                }
            };
            drained_outputs += 1;
            if !self.dispatch_engine_output_in_render_loop_to(output, out) {
                return EngineOutputDrainOutcome::FrameBoundary;
            }
        }
        EngineOutputDrainOutcome::FrameBoundary
    }

    pub(crate) fn drain_ready_engine_outputs_for_frame(&mut self) -> EngineOutputDrainOutcome {
        self.drain_ready_engine_outputs_for_frame_to(&mut smelt_term::Output)
    }

    pub(crate) fn render_requested_transient_frame_to<W: std::io::Write>(
        &mut self,
        out: &mut W,
    ) -> bool {
        if !self.scheduled_frame_is_due() {
            return false;
        }
        self.render_scheduled_to(out);
        true
    }

    pub(crate) fn render_pending_transient_frame_to<W: std::io::Write>(
        &mut self,
        out: &mut W,
    ) -> bool {
        if !self.frame_scheduler.has_pending() {
            return false;
        }
        self.render_scheduled_to(out);
        true
    }

    pub(crate) fn dispatch_engine_output_in_render_loop(
        &mut self,
        output: engine::EngineOutput,
    ) -> bool {
        self.dispatch_selected_engine_output_in_render_loop_to(output, &mut smelt_term::Output)
    }

    pub(crate) fn dispatch_selected_engine_output_in_render_loop_to<W: std::io::Write>(
        &mut self,
        output: engine::EngineOutput,
        out: &mut W,
    ) -> bool {
        let keep_streaming = self.dispatch_engine_output_in_render_loop_to(output, out);
        // Selected outputs bypass the ready-queue drain, so honor render
        // requests raised during dispatch before waiting for more input.
        self.render_requested_transient_frame_to(out);
        keep_streaming
    }

    pub(crate) fn dispatch_engine_output_in_render_loop_to<W: std::io::Write>(
        &mut self,
        output: engine::EngineOutput,
        out: &mut W,
    ) -> bool {
        match output {
            engine::EngineOutput::Event(event) => {
                self.dispatch_engine_event_in_render_loop_to(event, out)
            }
            engine::EngineOutput::HostCall(call) => {
                self.render_requested_transient_frame_to(out);
                self.dispatch_host_call(call);
                true
            }
        }
    }

    pub(crate) fn dispatch_engine_event_in_render_loop_to<W: std::io::Write>(
        &mut self,
        ev: protocol::EngineEvent,
        out: &mut W,
    ) -> bool {
        let arrived_at = self.core.clock.instant_now();
        self.render_transient_frame_before_engine_event_to(&ev, out);
        let continuation_started = match &ev {
            protocol::EngineEvent::EngineAskDelta { id, .. } => {
                self.continuing_engine_ask_ids.contains(id)
            }
            _ => self.conversation.has_live_transcript_blocks(),
        };
        if is_engine_continuation(&ev) && continuation_started {
            self.queue_engine_continuation_at(ev, arrived_at);
            self.frame_scheduler.request_stream();
            return true;
        }
        let keep_streaming = self.dispatch_engine_event_at(ev, arrived_at);
        // Engine output is machine-paced: coalesce it with streaming frames
        // instead of painting once per event.
        self.request_continuation_render();
        keep_streaming
    }

    /// Paint streamed output that has not reached the screen before an event
    /// that may finish or replace it, so every streamed state is shown.
    pub(crate) fn render_transient_frame_before_engine_event_to<W: std::io::Write>(
        &mut self,
        ev: &protocol::EngineEvent,
        out: &mut W,
    ) -> bool {
        if is_engine_continuation(ev) || !self.frame_scheduler.has_pending_stream() {
            return false;
        }
        self.render_pending_transient_frame_to(out)
    }

    pub(crate) fn refresh_main_layout(&mut self) -> (layout::Rect, u16) {
        self.lua.shared().request_layout_refresh();
        self.ensure_main_layout()
    }

    /// Measure the same retained prompt projection and wrapping used for paint.
    fn measure_prompt_input_rows(&mut self, width: u16) -> u16 {
        let placeholder_is_empty = self
            .prompt
            .placeholders
            .text(crate::app::PROMPT_WIN)
            .is_none_or(str::is_empty);
        let ctx = crate::input::prompt_ctx_mut(&mut self.ui);
        let usable = ctx.win.config().gutters.content_width(width);
        ctx.buf.ensure_rendered_at(usable);
        ctx.win.wrap_cursor_padding = !ctx.buf.source().is_empty() || placeholder_is_empty;
        ctx.win.ensure_layout(ctx.buf, usable);
        ctx.win.layout().visual_count().clamp(1, u16::MAX as usize) as u16
    }

    /// Rows of the prompt input. The automatic height keeps the transcript
    /// usable; a dragged one can claim more room for prompt review without
    /// taking the full screen. Letting go at one row returns to the automatic
    /// height.
    fn prompt_input_rows(&self, wrapped_rows: u16, term_height: u16) -> u16 {
        let dragged = self
            .prompt_win()
            .height_override
            .filter(|rows| *rows > 1 || self.prompt_resizing());
        match dragged {
            Some(rows) => {
                let max = u32::from(term_height) * 7 / 10;
                rows.clamp(1, max.max(1) as u16)
            }
            None => wrapped_rows.clamp(1, (term_height / 2).max(1)),
        }
    }

    /// Mount the session's root layout. A Lua subcommand has no session
    /// screen, so its root stays empty.
    fn ensure_main_layout(&mut self) -> (layout::Rect, u16) {
        if !self.shows_session() {
            return (self.layout.prompt, self.layout.viewport_rows());
        }
        if smelt_core::host::host_access_active() {
            self.lua.shared().request_layout_refresh();
            return (self.layout.prompt, self.layout.viewport_rows());
        }
        let applying_deferred_layout = self.lua.shared().take_layout_refresh();
        let (term_w, term_h) = self.ui.terminal_size();
        // Reuse the last solved width. A sidebar or frame can make the
        // editor much narrower than the terminal, even on an unchanged screen.
        let width = match self.layout.prompt.width {
            0 => term_w,
            width => width,
        };
        let wrapped_rows = self.measure_prompt_input_rows(width);
        let input_rows = self.prompt_input_rows(wrapped_rows, term_h);
        let dialog = self.active_docked_dialog();
        let dialog_buffers = dialog
            .and_then(|id| self.ui.docked_surface_buffer_revisions(id))
            .unwrap_or_default();
        let layout_inputs = crate::app::MainLayoutInputs {
            terminal_width: term_w,
            terminal_height: term_h,
            prompt_input_rows: input_rows,
            prompt_has_stash: self.prompt.input.has_stash(),
            prompt_queue_revision: self.queue_revision(),
            dialog,
            dialog_buffers,
        };
        if !applying_deferred_layout && self.main_layout_inputs.as_ref() == Some(&layout_inputs) {
            return (self.layout.prompt, self.layout.viewport_rows());
        }
        let tree = self
            .invoke_lua_layout_composer(term_w, term_h, input_rows)
            .unwrap_or_else(|| self.fallback_main_layout(input_rows));
        let previous_transcript_rect = self.layout.transcript;
        let transcript_was_pinned_to_tail = self
            .window_scroll_snapshot(crate::app::TRANSCRIPT_WIN)
            .is_some_and(|scroll| {
                self.ui
                    .win(crate::app::TRANSCRIPT_WIN)
                    .is_some_and(|win| scroll.is_pinned_to_tail(win))
            });
        self.ui.set_layout(tree);
        let next_layout = layout::LayoutState::from_ui(&self.ui);
        let transcript_viewport_resized = next_layout.transcript.width
            != previous_transcript_rect.width
            || next_layout.transcript.height != previous_transcript_rect.height;
        if transcript_was_pinned_to_tail && transcript_viewport_resized {
            self.transcript_win_mut().follow_tail();
        }
        self.layout = next_layout;
        let solved_width = self.layout.prompt.width;
        if solved_width > 0 && solved_width != width {
            let wrapped = self.measure_prompt_input_rows(solved_width);
            if self.prompt_input_rows(wrapped, term_h) != input_rows {
                self.lua.shared().request_layout_refresh();
            }
        }
        self.main_layout_inputs = Some(layout_inputs);
        if let Some(focus) = self.lua.shared().take_focus_after_layout() {
            self.focus_window(focus);
        }
        if applying_deferred_layout && self.ui.focus().is_none() && self.ui.active_modal().is_none()
        {
            self.focus_window(self.app_focus.win());
        }
        let prompt_rect = if self.has_docked_dialog() {
            // Keep the hidden prompt's parser/cursor projection current without
            // mounting it in the root layout. This makes restoration lossless.
            layout::Rect::new(0, 0, term_w, input_rows)
        } else {
            self.layout.prompt
        };
        (prompt_rect, self.layout.viewport_rows())
    }

    /// Render variant parameterised by the output sink. Production passes
    /// `smelt_term::Output`; the fuzz harness passes `std::io::sink()` so
    /// every code path under `content/*` and `compositor:*` runs without
    /// dumping megabytes of ANSI per scenario into libFuzzer's log file.
    ///
    /// A frame composes the UI into a grid, then presents it: present-time
    /// effects (the stream reveal, then frame paints) draw over a copy and the
    /// copy is flushed. Rendering on demand always composes, since the caller
    /// may have changed anything.
    pub(crate) fn render_normal_to<W: std::io::Write>(&mut self, out: &mut W) {
        self.render_frame_to(out, true);
    }

    /// Render the frame the scheduler asked for. When only present-time
    /// effects asked, the last composed grid is presented again.
    pub(crate) fn render_scheduled_to<W: std::io::Write>(&mut self, out: &mut W) {
        self.render_frame_to(out, false);
    }

    pub(crate) fn render_scheduled(&mut self) {
        self.render_scheduled_to(&mut smelt_term::Output);
    }

    fn render_frame_to<W: std::io::Write>(&mut self, out: &mut W, compose: bool) {
        self.drive_woken_lua_tasks();
        // A Lua subcommand shows nothing but its view. Before the view opens
        // and after it closes, the last frame stays until smelt quits.
        if self.standalone_without_view() {
            return;
        }
        // Streaming output can paint before the next animation deadline.
        let now = self.core.clock.instant_now();
        let shown = self.screen.visible();
        if !shown || !self.terminal_takes_output() {
            self.frame_scheduler.begin_frame(now);
            self.settle_frame();
            if shown {
                self.request_animation_render(STALLED_TERMINAL_RETRY);
            }
            return;
        }
        let compose = self.advance_scroll(now) || compose;
        let frame_trace = self.frame_scheduler.begin_frame(now);
        let _perf = smelt_perf::perf::begin("app:tick_compositor");
        let size = self.ui.terminal_size();
        let composed_stale = self
            .composed
            .as_ref()
            .is_none_or(|composed| (composed.grid().width(), composed.grid().height()) != size);
        let compose = compose || frame_trace.is_none_or(|trace| trace.compose) || composed_stale;
        let clock = if compose {
            Some(self.compose_frame())
        } else {
            None
        };
        self.present_frame(out, clock);
        if let Some(trace) = frame_trace {
            FrameScheduler::record_flushed(trace);
        }
    }

    /// Apply what waited for this frame, whether or not anyone sees it.
    fn settle_frame(&mut self) {
        self.apply_pending_transcript_work();
        self.conversation.sync_pending_transcript();
        // Published after queued work is applied: it can end the turn, and
        // renderers must paint that state rather than the previous one.
        self.publish_diff_signals();
        self.plugin_streams
            .retain(|stream| stream.strong_count() > 0);
        self.refresh_pending_tool_draft_summaries();
        if !self.transcript_work.is_empty() {
            self.frame_scheduler.request_stream();
        }
        // Signal subscribers drive retained window and layout invalidation. Drain
        // them before querying dirty state so each frame observes one coherent
        // semantic update rather than repainting a frame late.
        self.drain_signals_pending();
    }

    /// Bring the UI up to date and paint it into [`TuiApp::composed`].
    /// Returns the paint clock its leaf paints saw.
    fn compose_frame(&mut self) -> crate::lua::paint::PaintClock {
        let _perf = smelt_perf::perf::begin("compositor:compose");
        self.settle_frame();

        self.ui.resolve_tail_scrolls();
        self.ui.sync_scroll_links();
        self.sync_program_focus();

        // Hidden is the right baseline; sync paths below set Block when focus owns the caret.
        self.ui
            .set_cursor_shape(crate::smelt_edit::CursorShape::Hidden);

        let prepared_transcript = if self.shows_session() {
            self.compose_session_layout()
        } else {
            self.compose_tool_layout();
            None
        };

        // Late cursor-shape fill-ins. Each sync layer above sets `cursor_shape` for
        // the focus context it owns (transcript / prompt). Two cross-cutting cases
        // are decided here, after the layers have spoken, by forcing `Block` only
        // if no layer has already claimed the cursor:
        //   - Focused overlay leaf (dialog / picker) - leaf's own `cursor_screen_row`
        //     paints the block via `Window::render`.
        //   - Active mouse drag anywhere - `Ui::active_cursor_leaf` routes the block
        //     to the dragging leaf so the cursor visibly follows the drag, even on a
        //     non-focusable leaf like a notification.
        if matches!(
            self.ui.cursor_shape(),
            crate::smelt_edit::CursorShape::Hidden
        ) {
            let transient_focus =
                self.ui.focused_overlay().is_some() || self.ui.focused_modal().is_some();
            if transient_focus || self.ui.any_drag_active() {
                self.ui
                    .set_cursor_shape(prompt_block_cursor(self.ui.theme()));
            }
        }

        // Transcript content was materialized by the committed-view phase. The
        // prepare pass still materializes other row-backed windows and applies search.
        let prepared_frame = {
            let _p = smelt_perf::perf::begin("compositor:prepare");
            let search_session = self
                .overlays
                .search_session()
                .map(crate::app::search::SearchRenderSession::from);
            let preview_search = self.session_preview.search();
            self.ui.prepare_frame(
                prepared_transcript,
                |_, _| {},
                |ui, request| {
                    let (win, buf) = ui.win_and_buf_mut(request.win, request.buf);
                    let (Some(win), Some(buf)) = (win, buf) else {
                        return;
                    };
                    win.clear_search_ranges();
                    if let Some(search) = search_session
                        .iter()
                        .chain(&preview_search)
                        .find(|s| s.target == request.win)
                    {
                        search.apply_to_window(win, buf, request.viewport_rect.height);
                    }
                },
            )
        };

        // Lua paint callbacks need a scoped app host, which cannot alias the UI
        // borrow. The frame owns its grid and borrows the UI only while painting
        // built-in commands, so each Lua leaf paints directly into the frame in
        // its layer order.
        let clock = self
            .paint_timeline
            .advance(self.core.monotonic_ms(), self.screen.focused());
        let mut frame = self.ui.begin_frame(prepared_frame);
        while let Some(leaf) = frame.paint_to_next_leaf(&self.ui) {
            let Some(slot) = self.paint_registry.leaf(leaf.id) else {
                continue;
            };
            self.run_paint(
                slot,
                &mut frame.grid_mut().slice_mut(leaf.rect),
                &leaf.context,
                &crate::lua::paint::PaintClock {
                    resizing: leaf.resizing,
                    ..clock
                },
                None,
            );
        }
        let composed = frame.finish();
        self.measure_stream_reveals(&composed);
        if self
            .paint_registry
            .frame_paints()
            .iter()
            .any(|slot| slot.options.history())
        {
            let areas = self.scroll_areas(composed.windows());
            self.paint_timeline.compose_history(areas);
        } else {
            self.paint_timeline.drop_history();
        }
        if let Some(previous) = self.composed.replace(composed) {
            self.ui.recycle_frame(previous);
        }
        clock
    }

    /// Lay out the session's screen: the transcript, the prompt and the
    /// chrome Lua composes around them. Returns the transcript prepared for
    /// this frame.
    fn compose_session_layout(&mut self) -> Option<crate::smelt_edit::PreparedWindowRequest> {
        let (has_prompt_cursor, has_transcript_cursor) = self.compute_cursor_ownership();

        // Resolve widths before retained renderers run, then measure their
        // updated content before preparing the transcript or painting a frame.
        let (prompt_rect, _) = {
            let _p = smelt_perf::perf::begin("compositor:layout");
            self.ensure_main_layout()
        };

        // Freeze timer/spinner while a blocking dialog is up. Done before
        // Lua renderers run so the prompt top-bar indicator they paint
        // this frame already reflects the pause.
        self.set_agent_blocked_paused(self.ui.active_modal_blocks_agent());
        self.sync_tool_calls_in_background();
        let now = self.core.clock.instant_now();
        self.conversation.sync_active_tool_elapsed(now);
        self.sync_transcript_renderer_generation();

        let prepared_transcript =
            self.reconcile_main_layout(prompt_rect, has_prompt_cursor, has_transcript_cursor);
        let notified = {
            let _perf = smelt_perf::perf::begin("compositor:dispatch_committed_transcript_view");
            self.dispatch_committed_transcript_view()
        };
        if notified {
            // Observers can populate overlay renderers for this frame. Root
            // geometry changes apply next frame, not to the view just delivered.
            self.drain_signals_pending();
            let dirty = self
                .lua
                .shared()
                .win_renderers
                .lock()
                .is_ok_and(|renderers| renderers.values().any(|renderer| renderer.dirty));
            if dirty {
                self.dispatch_lua_renderers(None);
            }
            if self.lua.shared().layout_refresh_pending() {
                self.request_continuation_render();
            }
        }
        if has_transcript_cursor {
            self.ui
                .set_cursor_shape(prompt_block_cursor(self.ui.theme()));
        }

        self.finalize_layer_rects();
        prepared_transcript
    }

    /// Lay out a Lua subcommand's screen. Its view, a modal overlay that
    /// fills the terminal, is all there is, so only window renderers run.
    fn compose_tool_layout(&mut self) {
        self.settle_layout(|app, _| {
            app.lua.shared().take_layout_refresh();
            if let Some(focus) = app.lua.shared().take_focus_after_layout() {
                app.focus_window(focus);
            }
            {
                let _perf = smelt_perf::perf::begin("compositor:lua_renderers");
                app.dispatch_lua_renderers(None);
            }
            app.drain_signals_pending();
        });
    }

    /// Run `pass` until window renderers stop asking for a new layout. Each
    /// pass lays out the frame and runs the renderers; `pass` learns whether
    /// it is the first. After `MAX_LAYOUT_PASSES` passes the last result
    /// stands and the loop is reported as a Lua error.
    fn settle_layout<T>(&mut self, mut pass: impl FnMut(&mut Self, bool) -> T) -> T {
        const MAX_LAYOUT_PASSES: usize = 8;
        let mut result = pass(self, true);
        for _ in 1..MAX_LAYOUT_PASSES {
            if !self.lua.shared().layout_refresh_pending() {
                return result;
            }
            result = pass(self, false);
        }
        if self.lua.shared().take_layout_refresh() {
            self.record_lua_error(format!("UI layout did not settle after {MAX_LAYOUT_PASSES} passes; check layout composer and window renderers"));
        }
        result
    }

    /// Count what each stream reveal gained on the frame just composed.
    fn measure_stream_reveals(&mut self, composed: &crate::smelt_edit::ComposedFrame) {
        let now = self.core.clock.instant_now();
        let painted = |shows: &dyn Fn(&crate::smelt_edit::PaintedWindow) -> bool| {
            composed
                .windows()
                .iter()
                .find(|painted| shows(painted))
                .copied()
        };
        if self.conversation.reveal_mut().is_tracking() {
            let layout: std::collections::HashMap<u64, _> = self
                .conversation
                .transcript()
                .visible_block_layout()
                .map(|(block, start, rows)| (block.get(), (start, rows)))
                .collect();
            let window = painted(&|painted| painted.win == crate::app::TRANSCRIPT_WIN);
            self.conversation.reveal_mut().measure(
                composed,
                window,
                |id| layout.get(&id).copied(),
                now,
            );
        }
        for stream in self
            .plugin_streams
            .iter()
            .filter_map(std::rc::Weak::upgrade)
        {
            let mut stream = stream.borrow_mut();
            if !stream.reveal_mut().is_tracking() {
                continue;
            }
            // The stream's buffer is its one segment.
            let buf = stream.buf();
            let window = painted(&|painted| painted.buf == buf);
            let rows = self
                .ui
                .buf(buf)
                .map_or(0, |buf| buf.line_count() as crate::smelt_edit::RowIndex);
            stream
                .reveal_mut()
                .measure(composed, window, |_| Some((0, rows)), now);
        }
    }

    /// Present the composed frame: hide unrevealed stream glyphs, run frame
    /// paints over a copy and flush it. `clock` is the composing frame's when
    /// this frame composed, so leaf and frame paints share one frame.
    fn present_frame<W: std::io::Write>(
        &mut self,
        out: &mut W,
        clock: Option<crate::lua::paint::PaintClock>,
    ) {
        let Some(composed) = self.composed.take() else {
            return;
        };
        let _perf = smelt_perf::perf::begin("compositor:present");
        let now = self.core.clock.instant_now();
        let mut frame = self.ui.begin_present(&composed);
        let grid = frame.grid_mut();
        let mut revealing = self.conversation.reveal_mut().present(grid, &composed, now);
        for stream in self
            .plugin_streams
            .iter()
            .filter_map(std::rc::Weak::upgrade)
        {
            revealing |= stream
                .borrow_mut()
                .reveal_mut()
                .present(grid, &composed, now);
        }
        if revealing {
            self.frame_scheduler
                .request_present(FrameUrgency::Continuation);
        }
        let clock = clock.unwrap_or_else(|| {
            self.paint_timeline
                .advance(self.core.monotonic_ms(), self.screen.focused())
        });
        let frame_paints = self.paint_registry.frame_paints();
        let changes = frame_paints
            .iter()
            .any(|slot| slot.options.history())
            .then(|| self.paint_timeline.present_history(grid));
        crate::lua::paint::scope_composed(&composed, || {
            self.run_frame_paints(&frame_paints, grid, &clock, changes.as_ref());
        });
        let _ = self.ui.flush_present(out, frame, &composed);
        self.composed = Some(composed);
    }

    /// Where each painted window's content sat, so frame paints can tell
    /// scrolling from change.
    fn scroll_areas(
        &self,
        windows: &[crate::smelt_edit::PaintedWindow],
    ) -> Vec<crate::lua::paint::ScrollArea> {
        windows
            .iter()
            .map(|painted| {
                let origin = |row: crate::smelt_edit::RowIndex| {
                    i64::from(painted.text.y) + row as i64 - painted.scroll_top as i64
                };
                let anchors = if painted.win == crate::app::well_known::TRANSCRIPT_WIN {
                    self.conversation
                        .transcript()
                        .visible_block_layout()
                        .map(|(block, first_row, _)| (block.get(), origin(first_row)))
                        .collect()
                } else {
                    vec![(0, origin(0))]
                };
                crate::lua::paint::ScrollArea {
                    win: painted.win,
                    area: painted.text,
                    anchors,
                }
            })
            .collect()
    }

    /// Run frame-stage paints over the finished screen, in order.
    fn run_frame_paints(
        &mut self,
        paints: &[crate::lua::paint::PaintSlot],
        frame: &mut crate::smelt_edit::Grid,
        clock: &crate::lua::paint::PaintClock,
        changes: Option<&crate::lua::paint::FrameChanges>,
    ) {
        if paints.is_empty() {
            return;
        }
        let clock = crate::lua::paint::PaintClock {
            cursor: frame.terminal_cursor_position(),
            ..*clock
        };
        let area = crate::smelt_edit::Rect::new(0, 0, frame.width(), frame.height());
        let context = crate::smelt_edit::DrawContext {
            terminal_width: frame.width(),
            terminal_height: frame.height(),
            theme: std::sync::Arc::clone(self.ui.theme()),
            ..Default::default()
        };
        for slot in paints {
            self.run_paint(*slot, &mut frame.slice_mut(area), &context, &clock, changes);
        }
    }

    fn run_paint(
        &mut self,
        slot: crate::lua::paint::PaintSlot,
        slice: &mut crate::smelt_edit::GridSlice<'_>,
        context: &crate::smelt_edit::DrawContext,
        clock: &crate::lua::paint::PaintClock,
        changes: Option<&crate::lua::paint::FrameChanges>,
    ) {
        let lua = self.lua.execution();
        let result = crate::lua::scope_app(self, || {
            crate::lua::paint::paint(&lua, slot, slice, context, clock, changes)
        });
        if let Err(error) = result {
            self.fail_paint(slot.id, &error);
        }
    }

    /// Remove a paint whose callback raised `error`. It would raise it again
    /// on every frame, so it is reported once; `/reload` restores it.
    pub(crate) fn fail_paint(
        &mut self,
        paint: crate::smelt_edit::layout::PaintId,
        error: &mlua::Error,
    ) {
        if self.remove_paint(paint) {
            self.record_notice(
                smelt_core::messages::MessageKind::Error,
                "lua".into(),
                format!("smelt.paint removed after error: {error}"),
            );
        }
    }

    /// Repaint after `after`, or on the next frame. `false` for a removed paint.
    pub(crate) fn invalidate_paint(
        &mut self,
        paint: crate::smelt_edit::layout::PaintId,
        after: Option<std::time::Duration>,
    ) -> bool {
        let known = self.paint_registry.contains(paint);
        if known {
            let now = self.core.clock.instant_now();
            let urgency = after.map_or(FrameUrgency::Urgent, |after| {
                FrameUrgency::Animation(now + after)
            });
            // Frame paints draw over the composed screen, so they only
            // present again. A leaf paints while the screen composes.
            if self.paint_registry.leaf(paint).is_some() {
                self.frame_scheduler.request(urgency);
            } else {
                self.frame_scheduler.request_present(urgency);
            }
        }
        known
    }

    pub(crate) fn register_paint(
        &mut self,
        callback_id: u64,
        name: Option<String>,
        options: crate::lua::paint::PaintOptions,
    ) -> crate::smelt_edit::layout::PaintId {
        let (paint_id, previous) = self.paint_registry.register(callback_id, name, options);
        self.request_urgent_render();
        let stale = self.ui.leaf_clear_callbacks(paint_id);
        self.release_lua_callbacks(stale);
        self.release_lua_callbacks(previous.iter().flat_map(|slot| slot.callbacks()));
        paint_id
    }

    pub(crate) fn remove_paint(&mut self, paint: crate::smelt_edit::layout::PaintId) -> bool {
        self.request_urgent_render();
        let released = self.ui.leaf_clear_callbacks(paint);
        self.release_lua_callbacks(released);
        let Some(slot) = self.paint_registry.unregister(paint) else {
            return false;
        };
        self.release_lua_callbacks(slot.callbacks());
        true
    }

    /// Compute which pane owns the cursor this frame.
    /// Modal or overlay focus steals it; terminal-unfocused suppresses it.
    fn compute_cursor_ownership(&self) -> (bool, bool) {
        let suppress = self.ui.focused_overlay().is_some() || self.ui.focused_modal().is_some();
        let has_prompt_cursor = !suppress
            && self.screen.focused()
            && matches!(self.app_focus, crate::app::AppFocus::Prompt);
        let has_transcript_cursor = !suppress
            && self.screen.focused()
            && matches!(self.app_focus, crate::app::AppFocus::Content);
        (has_prompt_cursor, has_transcript_cursor)
    }

    /// Populate the input-leaf buffer, cursor, and viewport. Cursor positions are content-local;
    /// the leaf's gutter shift is applied by `Window::render`.
    fn sync_input_layer(&mut self, prompt_rect: crate::smelt_edit::Rect, has_prompt_cursor: bool) {
        let gutters = self
            .ui
            .win(crate::app::PROMPT_WIN)
            .map(|w| w.config().gutters)
            .unwrap_or_default();
        // Use the same content width the auto-attach pre-pass will use - both pad
        // gutters AND the reserved scrollbar column. PromptBufferParser now
        // emits unwrapped display rows; Window::ensure_layout owns wrapping at
        // this exact width so cursor projection and paint agree.
        let content_width = gutters.content_width(prompt_rect.width);

        {
            let now = self.core.clock.instant_now();
            let mut pctx = crate::input::prompt_ctx_mut(&mut self.ui);
            pctx.buf.ensure_rendered_at(content_width);
            crate::text_edit::sync_overlays(pctx.buf, pctx.win, now);
            pctx.win.ensure_layout(pctx.buf, content_width);
            crate::text_edit::sync_display_coords(&mut pctx, prompt_rect.height);
            pctx.win.scroll_left = 0;
            pctx.win.pending_recenter = false;
            pctx.win.set_last_render_cpos(Some(pctx.win.cpos()));
            // A docked dialog takes the prompt out of the layout. The layout above
            // was built at zero width, so drop the viewport from its last frame.
            if prompt_rect.width == 0 {
                pctx.win.viewport = None;
            }
        }

        if has_prompt_cursor {
            let screen_row = self.prompt_win().cursor_screen_row(prompt_rect.height);
            if screen_row.is_some() {
                self.ui
                    .set_cursor_shape(prompt_block_cursor(self.ui.theme()));
            } else {
                // Cursor is off-screen - hide it so a stale shape from the prior frame
                // doesn't draw a stray glyph.
                self.ui
                    .set_cursor_shape(crate::smelt_edit::CursorShape::Hidden);
            }
        }
    }

    fn fallback_main_layout(&mut self, prompt_input_rows: u16) -> crate::smelt_edit::LayoutTree {
        if let Some(id) = self.active_docked_dialog() {
            self.ui
                .docked_surface_layout(id)
                .unwrap_or_else(|| crate::smelt_edit::LayoutTree::leaf(crate::app::TRANSCRIPT_WIN))
        } else {
            layout::seed_layout_tree(prompt_input_rows)
        }
    }

    /// Ask the active runtime to compose the screen. Reject invalid trees
    /// before committing the new views, then use [`Self::fallback_main_layout`].
    fn invoke_lua_layout_composer(
        &mut self,
        term_w: u16,
        term_h: u16,
        prompt_input_rows: u16,
    ) -> Option<crate::smelt_edit::LayoutTree> {
        let dialog = self.active_docked_dialog();
        let lua = self.lua.lua();
        let func =
            smelt_core::lua::module::internal_api_function(lua, "smelt.ui", "compose_screen")
                .ok()?;
        let state = lua.create_table().ok()?;
        let _ = state.set("term_w", term_w);
        let _ = state.set("term_h", term_h);
        let _ = state.set("prompt_input_rows", prompt_input_rows);
        if let Some(id) = dialog {
            let layout = lua
                .create_userdata(crate::lua::api::overlay_layout::LuaUiLayout(
                    crate::lua::api::overlay_layout::LayoutNode::DialogStage { id },
                ))
                .ok()?;
            state.set("dialog", layout).ok()?;
            let surface = self.ui.docked_surface(id)?;
            state.set("dialog_expanded", surface.expanded()).ok()?;
            state
                .set(
                    "dialog_blocks_agent",
                    self.ui.modal_blocks_agent(surface.modal()),
                )
                .ok()?;
        }
        let result: mlua::Result<(mlua::AnyUserData, mlua::Function)> =
            crate::lua::scope_app(self, || func.call(state.clone()));
        match result {
            Ok((ud, finish)) => {
                let tree = self.resolve_main_layout(ud, dialog);
                if let Err(e) = crate::lua::scope_app(self, || finish.call::<()>(tree.is_some())) {
                    self.record_lua_error(format!("screen cleanup: {e}"));
                }
                if tree.is_some() {
                    return tree;
                }
            }
            Err(e) => self.record_lua_error(format!("screen composer: {e}")),
        }
        // Bypass user composition so a rejected layout can't strand an approval.
        let fallback = smelt_core::lua::module::internal_api_function(
            self.lua.lua(),
            "smelt.ui",
            "fallback_screen",
        )
        .ok()?;
        let ud = crate::lua::scope_app(self, || fallback.call(state)).ok()?;
        self.resolve_main_layout(ud, dialog)
    }

    fn resolve_main_layout(
        &mut self,
        ud: mlua::AnyUserData,
        dialog: Option<crate::smelt_edit::ContainerId>,
    ) -> Option<crate::smelt_edit::LayoutTree> {
        let node = ud
            .borrow::<crate::lua::api::overlay_layout::LuaUiLayout>()
            .ok()?
            .0
            .clone();
        if let Err(e) = node.validate_screen(dialog) {
            self.record_lua_error(format!("{e}; using the safe fallback layout"));
            return None;
        }

        let mut window_leaves: Vec<crate::smelt_edit::WinId> = Vec::new();
        let layout = crate::lua::ui_ops::build_layout_tree(self, &node, &mut window_leaves)
            .and_then(|tree| {
                crate::lua::ui_ops::validate_split_mounts(
                    &tree,
                    self.ui.layout_trees().skip(1),
                    |_| false,
                )?;
                if let Some(id) = dialog {
                    let (width, height) = self.ui.terminal_size();
                    let screen = layout::Rect::new(0, 0, width, height);
                    if width > 0
                        && height > 0
                        && !tree
                            .resolve(screen, &self.ui)
                            .containers()
                            .any(|(key, rect)| key == id && rect.width > 0 && rect.height > 0)
                    {
                        return Err("screen composer must leave room for the active dialog".into());
                    }
                }
                Ok(tree)
            });
        match layout {
            Ok(tree) => Some(tree),
            Err(e) => {
                self.record_lua_error(format!("screen composer tree: {e}"));
                None
            }
        }
    }

    /// Resolve renderer-driven sizing before notifying committed-view observers.
    fn reconcile_main_layout(
        &mut self,
        mut prompt_rect: layout::Rect,
        has_prompt_cursor: bool,
        has_transcript_cursor: bool,
    ) -> Option<crate::smelt_edit::PreparedWindowRequest> {
        let dialog_windows = self.active_docked_dialog().and_then(|id| {
            let modal = self.ui.docked_surface(id)?.modal();
            self.ui.modal_leaves(modal).map(<[_]>::to_vec)
        });
        if let Some(windows) = dialog_windows {
            let _perf = smelt_perf::perf::begin("compositor:lua_renderers");
            self.dispatch_lua_renderers(Some(&windows));
            (prompt_rect, _) = self.ensure_main_layout();
        }
        self.settle_layout(|app, first| {
            if !first {
                (prompt_rect, _) = app.ensure_main_layout();
            }
            {
                let _perf = smelt_perf::perf::begin("compositor:input");
                app.sync_input_layer(prompt_rect, has_prompt_cursor);
            }
            let prepared = {
                let _perf = smelt_perf::perf::begin("compositor:prepare_committed_transcript_view");
                app.prepare_committed_transcript_view(has_transcript_cursor)
            };
            app.publish_view_signals(has_prompt_cursor);
            app.drain_signals_pending();
            let _perf = smelt_perf::perf::begin("compositor:lua_renderers");
            app.dispatch_lua_renderers(None);
            prepared
        })
    }

    /// Invoke dirty Lua renderers registered via `Win:set_renderer(fn)`.
    /// Each callback owns retained backing-buffer content and runs after
    /// registration, invalidation, or a change in resolved content size. Unmounted
    /// windows stay dirty; destroyed windows release their renderer callbacks.
    /// Dispatching every window answers the pending repaint request.
    fn dispatch_lua_renderers(&mut self, windows: Option<&[crate::smelt_edit::WinId]>) {
        let lua = self.lua.lua();
        let shared = self.lua.shared();
        if windows.is_none() {
            shared.take_frame_request();
        }
        // Snapshot dirty callbacks so the registry mutex is not held across Lua
        // calls. Mark them clean first so a callback can invalidate itself for a
        // later frame without that request being overwritten.
        let entries: Vec<(crate::smelt_edit::WinId, mlua::Function)> = {
            let mut guard = match shared.win_renderers.lock() {
                Ok(guard) => guard,
                Err(_) => return,
            };
            if guard.is_empty() {
                return;
            }
            let bounds = self.ui.resolved_win_geometry();
            let mut entries = Vec::new();
            for (&raw_id, renderer) in guard.iter_mut() {
                let win_id = crate::smelt_edit::WinId(raw_id);
                let Some(&(width, rect)) = bounds.get(&win_id) else {
                    renderer.dirty = true;
                    renderer.rendered_geometry = None;
                    continue;
                };
                if windows.is_some_and(|windows| !windows.contains(&win_id)) {
                    continue;
                }
                let geometry = [width, rect.x, rect.y, rect.width, rect.height];
                if !renderer.dirty && renderer.rendered_geometry == Some(geometry) {
                    let missing_rows = self.ui.win(win_id).is_some_and(|win| {
                        win.row_source().is_none()
                            && win.materialized_rows().is_some_and(|rows| {
                                !rows.covers_viewport(win.scroll_top(), rect.height)
                            })
                    });
                    if !missing_rows {
                        continue;
                    }
                }
                renderer.dirty = false;
                renderer.rendered_geometry = Some(geometry);
                if let Ok(function) = lua.registry_value::<mlua::Function>(&renderer.handle.key) {
                    entries.push((win_id, function));
                }
            }
            entries
        };
        for (win_id, function) in entries {
            if self.ui.win(win_id).is_none() {
                continue;
            }
            let win_ud = crate::lua::api::win::LuaWin { id: win_id };
            let result = crate::lua::scope_app(self, move || function.call::<()>((win_ud,)));
            if let Err(error) = result {
                self.record_lua_error(format!("win renderer for {win_id:?}: {error}"));
            }
        }
    }

    fn finalize_layer_rects(&mut self) {
        // Keep the primary pane in step with `app_focus`. Any other window,
        // such as an overlay, a split or a decoration leaf, keeps its focus.
        if self.focused_pane().is_some() && self.ui.active_modal().is_none() {
            self.ui.set_focus(self.app_focus.win());
        }
    }
}

fn prompt_block_cursor(theme: &crate::smelt_edit::Theme) -> crate::smelt_edit::CursorShape {
    let (fg, bg) = if theme.is_light() {
        (
            smelt_core::style::Color::White,
            smelt_core::style::Color::Black,
        )
    } else {
        (
            smelt_core::style::Color::Black,
            smelt_core::style::Color::White,
        )
    };
    crate::smelt_edit::CursorShape::Block {
        glyph: ' ',
        style: crate::smelt_edit::Style {
            fg: Some(fg),
            bg: Some(bg),
            ..Default::default()
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unchanged_large_prompt_height_reuses_projection_and_wrapping_without_allocating() {
        use crate::app::test_harness::{SourceEvent, TestApp};

        for input in ["x".repeat(65_537), "界".repeat(32_768)] {
            let mut app = TestApp::builder().with_vim(false).build();
            app.set_terminal_size(100, 32);
            app.feed_one(SourceEvent::Term(crossterm::event::Event::Paste(input)));
            app.render_silent();
            let expected = app.tui.measure_prompt_input_rows(100);
            assert!(expected > 600);
            let enabled = smelt_perf::alloc::enabled();
            smelt_perf::alloc::set_enabled(true);
            let before = smelt_perf::alloc::thread_snapshot();
            for _ in 0..10 {
                assert_eq!(app.tui.measure_prompt_input_rows(100), expected);
            }
            let after = smelt_perf::alloc::thread_snapshot();
            smelt_perf::alloc::set_enabled(enabled);
            assert_eq!(after, before, "unchanged height measurement allocated");
        }
    }

    #[test]
    fn prompt_height_tracks_the_width_of_its_column() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.set_terminal_size(100, 32);
        app.run_lua_result(
            r#"
            smelt.prompt.set_text(string.rep('x', 88))
            side = smelt.ui.source('screen.right', 'notes', function()
                return smelt.ui.text({text = 'notes'})
            end, {height = 'fill'})
        "#,
        )
        .unwrap();
        app.render_silent();
        assert_eq!(app.split_rect(crate::app::PROMPT_WIN).unwrap().height, 2);
        app.run_lua_result("side:remove()").unwrap();
        app.render_silent();
        assert_eq!(app.split_rect(crate::app::PROMPT_WIN).unwrap().height, 1);
    }

    #[test]
    fn prompt_height_and_paint_share_cursor_padding_and_gutter_width() {
        use crate::app::test_harness::{SourceEvent, TestApp};

        let mut app = TestApp::builder().with_vim(false).build();
        let width = 80;
        let usable = app
            .tui
            .ui
            .win(crate::app::PROMPT_WIN)
            .unwrap()
            .config()
            .gutters
            .content_width(width);
        let text = "x".repeat(usable as usize);
        app.tui
            .set_placeholder(crate::app::PROMPT_WIN, text.clone());
        assert_eq!(app.tui.measure_prompt_input_rows(width), 1);
        assert!(
            !app.tui
                .ui
                .win(crate::app::PROMPT_WIN)
                .unwrap()
                .wrap_cursor_padding
        );
        app.feed_one(SourceEvent::Term(crossterm::event::Event::Paste(text)));
        assert_eq!(app.tui.measure_prompt_input_rows(width), 2);
        assert!(
            app.tui
                .ui
                .win(crate::app::PROMPT_WIN)
                .unwrap()
                .wrap_cursor_padding
        );
        app.press(crossterm::event::KeyCode::Backspace);
        assert_eq!(app.tui.measure_prompt_input_rows(width), 1);
        app.tui
            .ui
            .win_mut(crate::app::PROMPT_WIN)
            .unwrap()
            .configure(|c| c.gutters.pad_left += 2);
        assert_eq!(app.tui.measure_prompt_input_rows(width), 2);
        assert_eq!(
            app.tui
                .ui
                .win(crate::app::PROMPT_WIN)
                .unwrap()
                .layout()
                .visual_count(),
            2
        );
    }

    #[test]
    fn prompt_height_saturates_instead_of_wrapping_at_terminal_row_limit() {
        use crate::app::test_harness::{SourceEvent, TestApp};

        let mut app = TestApp::builder().with_vim(false).build();
        app.feed_one(SourceEvent::Term(crossterm::event::Event::Paste(
            "\n".repeat(u16::MAX as usize),
        )));
        assert_eq!(app.tui.measure_prompt_input_rows(80), u16::MAX);
    }

    #[test]
    fn continuation_requests_wait_for_frame_interval() {
        let start = std::time::Instant::now();
        let mut scheduler = FrameScheduler::default();
        scheduler.begin_frame(start);
        scheduler.request(FrameUrgency::Continuation);

        assert!(!scheduler.is_due(start + std::time::Duration::from_millis(15)));
        assert_eq!(
            scheduler.next_delay(start + std::time::Duration::from_millis(15)),
            Some(std::time::Duration::from_millis(1))
        );
        assert!(scheduler.is_due(start + CONTINUATION_FRAME_INTERVAL));
    }

    #[test]
    fn urgent_request_promotes_pending_continuation_frame() {
        let start = std::time::Instant::now();
        let mut scheduler = FrameScheduler::default();
        scheduler.begin_frame(start);
        scheduler.request(FrameUrgency::Continuation);
        scheduler.request(FrameUrgency::Urgent);

        assert!(scheduler.is_due(start + std::time::Duration::from_millis(2)));
        let trace = scheduler
            .begin_frame(start + std::time::Duration::from_millis(2))
            .expect("promoted frame");
        assert_eq!(trace.id, 1);
        assert_eq!(trace.urgency, FrameUrgency::Urgent);
    }

    #[test]
    fn animation_and_continuation_share_earliest_deadline() {
        let start = std::time::Instant::now();
        let mut scheduler = FrameScheduler::default();
        scheduler.begin_frame(start);
        scheduler.request(FrameUrgency::Animation(
            start + std::time::Duration::from_millis(40),
        ));
        scheduler.request(FrameUrgency::Continuation);

        assert!(!scheduler.is_due(start + std::time::Duration::from_millis(15)));
        assert!(scheduler.is_due(start + CONTINUATION_FRAME_INTERVAL));
    }

    #[test]
    fn animation_deadlines_wait_for_the_frame_grid() {
        let start = std::time::Instant::now();
        let mut scheduler = FrameScheduler::default();
        scheduler.begin_frame(start);
        scheduler.request_present(FrameUrgency::Animation(
            start + std::time::Duration::from_millis(1),
        ));

        assert!(!scheduler.is_due(start + std::time::Duration::from_millis(15)));
        assert!(scheduler.is_due(start + CONTINUATION_FRAME_INTERVAL));
    }

    #[test]
    fn animation_deadlines_count_from_the_request_not_the_last_frame() {
        let start = std::time::Instant::now();
        let mut scheduler = FrameScheduler::default();
        scheduler.begin_frame(start);
        let requested = start + std::time::Duration::from_millis(500);
        scheduler.request_present(FrameUrgency::Animation(
            requested + std::time::Duration::from_millis(100),
        ));

        assert!(!scheduler.is_due(requested));
        assert_eq!(
            scheduler.next_delay(requested),
            Some(std::time::Duration::from_millis(100))
        );
        assert!(scheduler.is_due(requested + std::time::Duration::from_millis(100)));
    }

    #[test]
    fn repeated_continuation_requests_coalesce_into_one_trace() {
        let start = std::time::Instant::now();
        let mut scheduler = FrameScheduler::default();
        scheduler.request(FrameUrgency::Continuation);
        for _ in 1..100 {
            scheduler.request(FrameUrgency::Continuation);
        }

        let trace = scheduler.begin_frame(start).expect("coalesced frame");
        assert_eq!(trace.id, 1);
        assert!(!scheduler.has_pending());
    }

    #[test]
    fn continuation_mutations_apply_together_at_the_frame_boundary() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.start_turn(1);
        let mut sink = std::io::sink();

        app.tui.dispatch_engine_event_in_render_loop_to(
            protocol::EngineEvent::Turn(TurnEvent::TextDelta {
                delta: "first".into(),
            }),
            &mut sink,
        );
        app.tui.render_pending_transient_frame_to(&mut sink);

        app.tui.dispatch_engine_event_in_render_loop_to(
            protocol::EngineEvent::Turn(TurnEvent::TextDelta {
                delta: " second".into(),
            }),
            &mut sink,
        );
        app.tui.dispatch_engine_event_in_render_loop_to(
            protocol::EngineEvent::Turn(TurnEvent::TextDelta {
                delta: " third".into(),
            }),
            &mut sink,
        );

        fn streamed_text(app: &crate::app::test_harness::TestApp) -> String {
            let id = app
                .tui
                .conversation
                .transcript()
                .history()
                .last_transcript_block_id()
                .expect("streamed text block");
            let smelt_transcript::transcript_model::Block::Text { content } = app
                .tui
                .conversation
                .transcript()
                .history()
                .block(id)
                .expect("streamed text")
            else {
                panic!("last block is streamed text");
            };
            content.snapshot()
        }
        assert_eq!(streamed_text(&app), "first");

        app.clock.advance(6 * CONTINUATION_FRAME_INTERVAL);
        assert!(app.tui.render_pending_transient_frame_to(&mut sink));
        assert_eq!(streamed_text(&app), "first second third");
        assert!(
            !app.tui.frame_scheduler.needs_composition(),
            "revealing the composed text only needs a presentation"
        );
        let screen = app.tui.ui.flushed_snapshot().text();
        assert!(
            screen.contains('f') && !screen.contains("first second third"),
            "the new text types in over later frames: {screen}"
        );
        app.clock.advance(crate::app::stream_reveal::MAX_SPREAD);
        assert!(app.tui.render_pending_transient_frame_to(&mut sink));
        let screen = app.tui.ui.flushed_snapshot().text();
        assert!(screen.contains("first second third"), "{screen}");
    }

    #[test]
    fn response_draft_rejection_waits_for_queued_stream_continuations() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.start_turn(1);
        app.dispatch_engine_event(protocol::EngineEvent::Turn(TurnEvent::TextDelta {
            delta: "rejected first".into(),
        }));
        app.tui
            .queue_engine_continuation(protocol::EngineEvent::Turn(TurnEvent::TextDelta {
                delta: " rejected queued".into(),
            }));
        app.dispatch_engine_event(protocol::EngineEvent::Turn(
            TurnEvent::ResponseDraftRejected,
        ));
        app.tui
            .queue_engine_continuation(protocol::EngineEvent::Turn(TurnEvent::TextDelta {
                delta: "valid answer".into(),
            }));
        app.tui.apply_pending_transcript_work();
        app.render_to_frame();
        app.clock.advance(crate::app::stream_reveal::MAX_SPREAD);
        let frame = app.render_to_frame().text();
        assert!(frame.contains("valid answer"));
        assert!(!frame.contains("rejected"));
        app.assert_invariants();
    }

    #[test]
    fn response_draft_acceptance_waits_for_queued_stream_continuations() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.start_turn(1);
        app.dispatch_engine_event(protocol::EngineEvent::Turn(TurnEvent::TextDelta {
            delta: "accepted first".into(),
        }));
        app.tui
            .queue_engine_continuation(protocol::EngineEvent::Turn(TurnEvent::TextDelta {
                delta: " accepted queued".into(),
            }));
        app.dispatch_engine_event(protocol::EngineEvent::Turn(
            TurnEvent::ResponseDraftAccepted,
        ));
        app.tui
            .queue_engine_continuation(protocol::EngineEvent::Turn(TurnEvent::TextDelta {
                delta: "rejected next".into(),
            }));
        app.dispatch_engine_event(protocol::EngineEvent::Turn(
            TurnEvent::ResponseDraftRejected,
        ));
        app.tui.apply_pending_transcript_work();
        let frame = app.render_to_frame().text();
        assert!(frame.contains("accepted first accepted queued"));
        assert!(!frame.contains("rejected"));
        app.assert_invariants();
    }

    #[test]
    fn every_engine_continuation_uses_the_shared_classification() {
        let events = [
            protocol::EngineEvent::Turn(TurnEvent::ReasoningPartDelta {
                id: "reasoning".into(),
                kind: protocol::ReasoningKind::Raw,
                delta: "delta".into(),
                title: None,
            }),
            protocol::EngineEvent::Turn(TurnEvent::TextDelta {
                delta: "delta".into(),
            }),
            protocol::EngineEvent::Turn(TurnEvent::ToolCallDraftDelta {
                stream_id: "draft".into(),
                call_id: None,
                tool_name: Some("read_file".into()),
                delta: "delta".into(),
            }),
            protocol::EngineEvent::Turn(TurnEvent::ToolOutput {
                invocation_id: protocol::InvocationId::new(1),
                call_id: "call".into(),
                line: "delta".into(),
            }),
            protocol::EngineEvent::EngineAskDelta {
                id: 1,
                delta: "delta".into(),
            },
        ];

        assert!(events.iter().all(is_engine_continuation));
        assert!(!is_engine_continuation(&protocol::EngineEvent::Turn(
            TurnEvent::ReasoningPartStarted {
                id: "reasoning".into(),
                kind: protocol::ReasoningKind::Raw,
            }
        )));
    }

    #[test]
    fn engine_ask_keeps_only_its_first_delta_urgent() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        let mut sink = std::io::sink();

        app.tui.dispatch_engine_event_in_render_loop_to(
            protocol::EngineEvent::EngineAskDelta {
                id: 7,
                delta: "first".into(),
            },
            &mut sink,
        );
        assert!(app.tui.continuing_engine_ask_ids.contains(&7));
        assert!(app.tui.transcript_work.is_empty());
        assert!(app.tui.render_pending_transient_frame_to(&mut sink));

        for delta in [" second", " third"] {
            app.tui.dispatch_engine_event_in_render_loop_to(
                protocol::EngineEvent::EngineAskDelta {
                    id: 7,
                    delta: delta.into(),
                },
                &mut sink,
            );
        }
        assert_eq!(app.tui.transcript_work.len(), 2);

        app.tui.dispatch_engine_event_in_render_loop_to(
            protocol::EngineEvent::EngineAskResponse {
                id: 7,
                message: None,
                error: None,
            },
            &mut sink,
        );
        assert!(app.tui.transcript_work.is_empty());
        assert!(!app.tui.continuing_engine_ask_ids.contains(&7));
    }

    #[test]
    fn cancellation_discards_queued_text_reasoning_and_draft_continuations() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.start_turn(1);
        let mut sink = std::io::sink();

        app.tui.dispatch_engine_event_in_render_loop_to(
            protocol::EngineEvent::Turn(TurnEvent::TextDelta {
                delta: "visible before cancellation".into(),
            }),
            &mut sink,
        );
        app.tui.render_pending_transient_frame_to(&mut sink);
        app.tui.dispatch_engine_event_in_render_loop_to(
            protocol::EngineEvent::Turn(TurnEvent::ReasoningPartStarted {
                id: "reasoning".into(),
                kind: protocol::ReasoningKind::Raw,
            }),
            &mut sink,
        );
        app.tui.dispatch_engine_event_in_render_loop_to(
            protocol::EngineEvent::Turn(TurnEvent::ToolCallDraftStarted {
                stream_id: "draft".into(),
                call_id: None,
                tool_name: Some("read_file".into()),
                native: false,
            }),
            &mut sink,
        );
        app.tui.dispatch_engine_event_in_render_loop_to(
            protocol::EngineEvent::Turn(TurnEvent::TextDelta {
                delta: " queued text".into(),
            }),
            &mut sink,
        );
        app.tui.dispatch_engine_event_in_render_loop_to(
            protocol::EngineEvent::Turn(TurnEvent::ReasoningPartDelta {
                id: "reasoning".into(),
                kind: protocol::ReasoningKind::Raw,
                delta: "queued reasoning".into(),
                title: None,
            }),
            &mut sink,
        );
        app.tui.dispatch_engine_event_in_render_loop_to(
            protocol::EngineEvent::Turn(TurnEvent::ToolCallDraftDelta {
                stream_id: "draft".into(),
                call_id: None,
                tool_name: Some("read_file".into()),
                delta: "queued draft".into(),
            }),
            &mut sink,
        );
        assert_eq!(app.tui.transcript_work.len(), 3);

        app.tui.discard_turn(crate::app::TurnEnd::Cancelled);
        assert!(app.tui.transcript_work.is_empty());
        let frame = app.render_to_frame();
        assert!(frame.text().contains("visible before cancellation"));
        assert!(!frame.text().contains("queued text"));
        assert!(!frame.text().contains("queued reasoning"));
        assert!(!frame.text().contains("queued draft"));
    }

    #[test]
    fn exec_continuations_share_the_frame_boundary_queue() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.tui.start_exec("printf test".into());
        let block_id = app
            .tui
            .conversation
            .transcript()
            .history()
            .last_transcript_block_id()
            .expect("exec block");

        app.tui.append_exec_output("first".into());
        app.tui.append_exec_output(" second".into());
        let smelt_transcript::transcript_model::Block::Exec { output, .. } = app
            .tui
            .conversation
            .transcript()
            .history()
            .block(block_id)
            .expect("exec block")
        else {
            panic!("last block is exec output");
        };
        assert!(output.is_empty());

        app.tui.finish_exec(None);
        assert!(app
            .tui
            .render_pending_transient_frame_to(&mut std::io::sink()));

        let history = app.tui.conversation.transcript().history();
        let smelt_transcript::transcript_model::Block::Exec { output, .. } =
            history.block(block_id).expect("completed exec block")
        else {
            panic!("last block is exec output");
        };
        assert_eq!(output.snapshot(), "first\n second");
        assert_eq!(
            history.status(block_id),
            Some(smelt_transcript::transcript_model::Status::Done)
        );
    }

    #[test]
    fn working_clock_keeps_animation_frames_present_only_between_seconds() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.start_turn(1);
        app.settle_frame();
        app.tui.schedule_lua_frame();
        app.render_normal_to(&mut std::io::sink());

        app.clock.advance(CONTINUATION_FRAME_INTERVAL);
        app.tui.publish_diff_signals();
        app.tui.drain_signals_pending();
        app.tui.schedule_lua_frame();
        assert!(!app.tui.frame_scheduler.needs_composition());

        app.clock.advance(std::time::Duration::from_secs(1));
        app.tui.tick_runtime();
        app.tui.schedule_lua_frame();
        assert!(app
            .tui
            .render_requested_transient_frame_to(&mut std::io::sink()));
        assert!(app.presented_frame().text().contains("1s"));
    }

    #[test]
    fn animation_only_frames_refresh_prompt_top_without_reprojecting_transcript() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.start_turn(1);
        app.dispatch_engine_event(protocol::EngineEvent::Turn(TurnEvent::Text {
            content: "retained transcript".into(),
        }));
        app.run_lua_result(
            r#"
            _G.animation_renderer_calls = 0
            smelt.prompt.top.win:set_renderer(function(win)
              _G.animation_renderer_calls = _G.animation_renderer_calls + 1
              win:buf():set_lines({ tostring(smelt.signal.get("work_elapsed_ms")) })
              smelt.timer.after(16, function() win:invalidate() end)
            end)
            "#,
        )
        .expect("install animation renderer probe");

        app.render_normal_to(&mut std::io::sink());
        let projection_count = app
            .tui
            .conversation
            .transcript()
            .projection_count_for_harness();
        assert_eq!(projection_count, 1, "initial frame must project once");
        let initial_renderer_calls = app
            .lua_int_global("animation_renderer_calls")
            .expect("animation renderer call count");

        for _ in 0..3 {
            app.tui
                .request_animation_render(std::time::Duration::from_millis(16));
            app.clock.advance(std::time::Duration::from_millis(16));
            app.tick_timers();
            assert!(app
                .tui
                .render_requested_transient_frame_to(&mut std::io::sink()));
        }

        assert_eq!(
            app.tui
                .conversation
                .transcript()
                .projection_count_for_harness(),
            projection_count,
            "animation-only frames must not plan or project the transcript"
        );
        assert_eq!(
            app.lua_int_global("animation_renderer_calls"),
            Some(initial_renderer_calls + 3),
            "animation frames must repaint the retained prompt bar"
        );
    }

    #[test]
    fn invalidated_renderer_schedules_its_repaint_once() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.run_lua_result(
            r#"
            smelt.prompt.top.win:set_renderer(function(win)
              smelt.timer.after(16, function() win:invalidate() end)
            end)
            "#,
        )
        .expect("install animated renderer");
        app.tui.schedule_lua_frame();
        app.render_normal_to(&mut std::io::sink());
        app.tui.schedule_lua_frame();
        assert_eq!(app.tui.scheduled_frame_delay(), None);

        app.clock.advance(std::time::Duration::from_millis(16));
        app.tui.tick_runtime();
        app.tui.schedule_lua_frame();
        assert!(
            app.tui.scheduled_frame_delay().is_some(),
            "a renderer invalidated outside a frame must schedule its repaint"
        );

        app.render_normal_to(&mut std::io::sink());
        app.tui.schedule_lua_frame();
        assert_eq!(app.tui.scheduled_frame_delay(), None);
    }

    #[test]
    fn lua_task_step_schedules_the_frame_that_paints_it() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        // The task resumes on a process result, not a timer, and changes Lua
        // state only, as a buffer write does: no renderer is invalidated, yet
        // what windows show may have changed.
        app.run_lua_result(
            r#"
            smelt.spawn(function()
              -- A fast process can finish during the initial paint.
              repeat smelt.process.run("true", {}) until painted
              stepped = true
            end)
            "#,
        )
        .expect("spawn task");
        app.tui.tick_runtime();
        app.tui.schedule_lua_frame();
        app.render_normal_to(&mut std::io::sink());
        app.tui.schedule_lua_frame();
        assert_eq!(app.tui.scheduled_frame_delay(), None);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        app.eval_lua::<()>("painted = true").unwrap();
        while !app.eval_lua::<bool>("return stepped == true").unwrap() {
            assert!(
                std::time::Instant::now() < deadline,
                "the task never resumed"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
            app.tui.drive_lua_tasks();
        }
        app.tui.schedule_lua_frame();
        assert!(
            app.tui.scheduled_frame_delay().is_some(),
            "a task step must schedule a frame"
        );
    }

    #[test]
    fn due_declarative_refresh_reprojects_retained_elapsed_header() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.start_turn(1);
        app.tool_started(
            "timer-call",
            "read_file",
            std::collections::HashMap::from([(
                "file_path".to_string(),
                serde_json::json!("timer.rs"),
            )]),
        );

        app.clock.advance(std::time::Duration::from_millis(1_000));
        let initial = app.render_to_frame();
        assert!(initial.text().contains("1.0s"));
        let initial_projection_count = app
            .tui
            .conversation
            .transcript()
            .projection_count_for_harness();

        app.clock.advance(std::time::Duration::from_millis(50));
        let before_deadline = app.render_to_frame();
        assert!(before_deadline.text().contains("1.0s"));
        assert_eq!(
            app.tui
                .conversation
                .transcript()
                .projection_count_for_harness(),
            initial_projection_count,
            "elapsed animation before the declared refresh deadline must reuse the row tape"
        );

        app.clock.advance(std::time::Duration::from_millis(50));
        let at_deadline = app.render_to_frame();
        assert!(at_deadline.text().contains("1.1s"));
        assert_eq!(
            app.tui
                .conversation
                .transcript()
                .projection_count_for_harness(),
            initial_projection_count + 1,
            "a due declarative refresh must rebuild the retained transcript projection"
        );
    }

    #[test]
    fn lua_window_renderers_retain_content_until_invalidated_or_resized() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.run_lua_result(
            r#"
            local buf = smelt.buf.new({ name = "retained-renderer-test" })
            local win = smelt.win.new(buf, { name = "retained-renderer-test" })
            _G.retained_renderer_calls = 0
            win:set_renderer(function()
              _G.retained_renderer_calls = _G.retained_renderer_calls + 1
              buf:set_lines({ tostring(_G.retained_renderer_calls) })
            end)
            _G.retained_renderer_win = win
            _G.retained_renderer_id = tonumber(tostring(win):match("(%d+)$"))
            "#,
        )
        .expect("register retained window renderer");

        app.render_silent();
        assert_eq!(app.lua_int_global("retained_renderer_calls"), Some(0));
        let win_id = app
            .lua_int_global("retained_renderer_id")
            .expect("retained renderer window id") as u64;
        assert!(
            app.tui
                .lua
                .shared()
                .win_renderers
                .lock()
                .expect("renderer registry")
                .get(&win_id)
                .expect("retained renderer")
                .dirty,
            "an unmounted renderer must remain dirty"
        );

        app.run_lua_result(
            r#"
            root = smelt.ui.source('screen', 'root', function()
              return smelt.ui.leaf(retained_renderer_win)
            end)
            "#,
        )
        .expect("mount retained renderer window");
        app.render_silent();
        assert_eq!(app.lua_int_global("retained_renderer_calls"), Some(1));
        app.render_silent();
        assert_eq!(app.lua_int_global("retained_renderer_calls"), Some(1));

        app.run_lua_result("retained_renderer_win:invalidate()")
            .expect("invalidate retained window renderer");
        app.render_silent();
        assert_eq!(app.lua_int_global("retained_renderer_calls"), Some(2));

        let (width, height) = app.ui_probe().terminal_size();
        app.set_terminal_size(width + 10, height);
        app.render_silent();
        assert_eq!(app.lua_int_global("retained_renderer_calls"), Some(3));
        app.run_lua_result("smelt.ui.invalidate()").unwrap();
        app.render_silent();
        assert_eq!(
            app.lua_int_global("retained_renderer_calls"),
            Some(3),
            "recomputing an unchanged layout must retain the rendered content"
        );

        app.run_lua_result("root:remove()").unwrap();
        app.render_silent();
        assert_eq!(app.lua_int_global("retained_renderer_calls"), Some(3));
        app.run_lua_result(
            r#"
            root = smelt.ui.source('screen', 'root', function()
                return smelt.ui.leaf(retained_renderer_win)
            end)
        "#,
        )
        .unwrap();
        app.render_silent();
        assert_eq!(app.lua_int_global("retained_renderer_calls"), Some(4));
    }

    #[test]
    fn lua_prompt_text_replacement_invalidates_prompt_aux() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.run_lua_result(
            r#"
            _G.prompt_aux_renderer_calls = 0
            smelt.prompt.aux.win:set_renderer(function()
              _G.prompt_aux_renderer_calls = _G.prompt_aux_renderer_calls + 1
            end)
            root = smelt.ui.source('screen', 'root', function()
              return smelt.ui.leaf(smelt.prompt.aux.win)
            end)
            "#,
        )
        .expect("install retained prompt text probe");

        app.render_silent();
        assert_eq!(app.lua_int_global("prompt_aux_renderer_calls"), Some(1));
        app.render_silent();
        assert_eq!(app.lua_int_global("prompt_aux_renderer_calls"), Some(1));

        app.run_lua_result(r#"smelt.prompt.set_text("changed")"#)
            .expect("replace prompt text");
        app.render_silent();
        assert_eq!(app.lua_int_global("prompt_aux_renderer_calls"), Some(2));
    }

    #[test]
    fn prompt_queue_revision_invalidates_queue_and_layout() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.start_turn(1);
        app.run_lua_result(
            r#"
            _G.prompt_queue_renderer_calls = 0
            _G.prompt_queue_layout_calls = 0
            smelt.prompt.queue.win:set_renderer(function()
              _G.prompt_queue_renderer_calls = _G.prompt_queue_renderer_calls + 1
            end)
            root = smelt.ui.source('screen', 'root', function()
              _G.prompt_queue_layout_calls = _G.prompt_queue_layout_calls + 1
              return smelt.prompt.queue:node()
            end)
            "#,
        )
        .expect("install retained prompt queue probes");

        app.render_silent();
        assert_eq!(app.lua_int_global("prompt_queue_renderer_calls"), Some(1));
        assert_eq!(app.lua_int_global("prompt_queue_layout_calls"), Some(1));
        app.render_silent();
        assert_eq!(app.lua_int_global("prompt_queue_renderer_calls"), Some(1));
        assert_eq!(app.lua_int_global("prompt_queue_layout_calls"), Some(1));

        assert!(app.tui.queue_mut().try_push(
            crate::app::QueueStage::Turn,
            crate::app::QueuedInput::request_from_text("queued", "queued", 0)
        ));
        app.render_silent();
        assert_eq!(app.lua_int_global("prompt_queue_layout_calls"), Some(2));
        assert_eq!(app.lua_int_global("prompt_queue_renderer_calls"), Some(2));
        app.render_silent();
        assert_eq!(app.lua_int_global("prompt_queue_layout_calls"), Some(2));
        assert_eq!(app.lua_int_global("prompt_queue_renderer_calls"), Some(2));
    }

    #[test]
    fn lua_main_layout_runs_only_after_dimension_change_or_invalidation() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.run_lua_result(
            r#"
            _G.retained_layout_calls = 0
            root = smelt.ui.source('screen', 'root', function()
              _G.retained_layout_calls = _G.retained_layout_calls + 1
              return smelt.ui.leaf(smelt.transcript.win)
            end)
            "#,
        )
        .expect("register retained main layout");

        app.render_silent();
        assert_eq!(app.lua_int_global("retained_layout_calls"), Some(1));
        app.render_silent();
        assert_eq!(app.lua_int_global("retained_layout_calls"), Some(1));

        app.run_lua_result("smelt.ui.invalidate()")
            .expect("invalidate retained main layout");
        app.render_silent();
        assert_eq!(app.lua_int_global("retained_layout_calls"), Some(2));

        app.tui.handle_resize(120, 40);
        assert_eq!(app.lua_int_global("retained_layout_calls"), Some(3));
    }

    #[test]
    fn turn_completing_inside_a_frame_paints_the_finished_work_state() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.start_turn(1);
        app.render_to_frame();
        assert!(app.render_to_frame().text().contains('\u{25CF}'));

        app.dispatch_engine_event(protocol::EngineEvent::Turn(TurnEvent::TextDelta {
            delta: "answer".into(),
        }));
        app.tui
            .queue_engine_continuation(protocol::EngineEvent::Turn(TurnEvent::TextDelta {
                delta: " tail".into(),
            }));
        app.dispatch_engine_event(protocol::EngineEvent::Turn(TurnEvent::TurnComplete {
            turn_id: 1,
            history: None,
            meta: None,
        }));
        assert!(app.agent_running());

        let mut sink = std::io::sink();
        app.render_normal_to(&mut sink);
        assert!(!app.agent_running());
        let state: String = app
            .eval_lua(r#"return smelt.signal.get("work_state")"#)
            .expect("work_state");
        assert_eq!(state, "done");
        assert!(app.tui.ui.flushed_snapshot().text().contains("done"));
    }
}
