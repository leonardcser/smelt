use super::*;

impl TuiApp {
    pub(crate) fn begin_turn(&mut self) {
        self.conversation.begin_turn();
    }

    pub(crate) fn push_block(&mut self, block: Block) {
        let appended = self.try_push_block(block);
        debug_assert!(appended);
    }

    pub(in crate::app) fn try_push_block(&mut self, block: Block) -> bool {
        self.conversation.append_block(block)
    }

    pub(crate) fn flush_streaming_thinking(&mut self) {
        self.conversation.flush_streaming_thinking();
    }

    pub(crate) fn flush_streaming_text(&mut self) {
        self.conversation.flush_streaming_text();
    }

    pub(crate) fn update_compaction_preview(&mut self, summary: String) {
        let follow_tail = self.transcript_win().is_following_tail();
        let existing = self.conversation.transcript().compaction_preview_id();
        let arrived_at = self
            .stream_event_arrived_at
            .unwrap_or_else(|| self.core.clock.instant_now());
        let Some(id) = self
            .conversation
            .update_compaction_preview(summary, arrived_at)
        else {
            return;
        };
        if existing.is_none() {
            let width = self.transcript_width() as u16;
            self.conversation.transcript_mut().fold_node(
                &self.lua,
                width,
                smelt_view::transcript_scene::RenderNodeId::Block(id),
                smelt_view::transcript_buf::FoldAction::Peek,
            );
        }
        if follow_tail {
            self.transcript_win_mut().follow_tail();
        }
        if existing.is_none() {
            self.request_urgent_render();
        } else {
            self.request_continuation_render();
        }
    }

    pub(crate) fn clear_compaction_preview(&mut self) {
        self.conversation.clear_compaction_preview();
    }

    pub(crate) fn start_tool_at(
        &mut self,
        invocation_id: protocol::InvocationId,
        call_id: String,
        name: String,
        summary: ::protocol::StyledLines,
        args: HashMap<String, serde_json::Value>,
        called_at_ms: u64,
    ) {
        self.conversation.start_tool(
            smelt_transcript::content::stream_parser::ToolStart {
                invocation_id,
                call_id,
                name,
                summary,
                args,
                preview_output: None,
                called_at_ms,
            },
            self.core.clock.instant_now(),
        );
    }

    pub(crate) fn start_exec(&mut self, command: String) {
        self.conversation.start_exec(command);
        self.request_urgent_render();
    }

    pub(crate) fn append_exec_output(&mut self, chunk: String) {
        self.transcript_work.push_append_exec_output(chunk);
        self.request_continuation_render();
    }

    pub(crate) fn finish_exec(&mut self, final_output: Option<String>) {
        self.transcript_work.push_finish_exec(final_output);
        self.request_urgent_render();
    }

    /// Show what the running shell job reported.
    pub(crate) fn dispatch_exec_event(&mut self, event: crate::commands::ExecEvent) {
        match event {
            crate::commands::ExecEvent::Output(line) => self.append_exec_output(line),
            crate::commands::ExecEvent::Done(output) => {
                self.overlays.finish_execution();
                self.finish_exec(Some(output));
            }
        }
    }

    pub(crate) fn append_active_output_line(
        &mut self,
        invocation_id: protocol::InvocationId,
        line: String,
    ) {
        if let Some(pending) = self
            .conversation
            .append_tool_output_line(invocation_id, line)
        {
            self.transcript_work.push_front_tool_output(pending);
            self.request_continuation_render();
        }
    }

    pub(crate) fn set_active_status(
        &mut self,
        invocation_id: protocol::InvocationId,
        status: ToolStatus,
    ) {
        let now = self.core.clock.instant_now();
        self.conversation
            .set_tool_status(invocation_id, status, now);
    }

    pub(crate) fn set_active_user_message(
        &mut self,
        invocation_id: protocol::InvocationId,
        msg: String,
    ) {
        self.conversation.set_tool_user_message(invocation_id, msg);
    }

    pub(crate) fn finish_tool(
        &mut self,
        invocation_id: protocol::InvocationId,
        status: ToolStatus,
        output: Option<ToolOutputRef>,
        engine_elapsed: Option<Duration>,
    ) {
        let now = self.core.clock.instant_now();
        self.conversation
            .finish_tool(invocation_id, status, output, engine_elapsed, now);
    }
}

impl TuiApp {
    pub(crate) fn has_transcript_content(&mut self) -> bool {
        !self.conversation.transcript().is_empty()
    }

    /// Explicit loaded transcript materialization for APIs/tests that request the
    /// currently loaded post-render display text. Do not use for normal viewport
    /// rendering.
    pub(crate) fn materialize_loaded_transcript_display_rows(&mut self) -> Arc<Vec<String>> {
        let _perf = smelt_perf::perf::begin("transcript:materialize_rows_loaded:explicit");
        self.sync_transcript_renderer_generation();
        let width = self.transcript_width() as u16;
        let anchors = self.capture_transcript_view_anchors(width, true);
        let theme = self.ui.theme().clone();
        let rows = self
            .conversation
            .transcript_mut()
            .build_rows(&self.lua, width, &theme);
        self.restore_transcript_view_anchors(width, anchors);
        rows
    }

    /// Marks the content of the view, to find it again once rows change. A
    /// view at the tail holds the tail with `keep_tail`, else its cursor.
    pub(super) fn capture_transcript_view_anchors(
        &mut self,
        width: u16,
        keep_tail: bool,
    ) -> TranscriptViewAnchors {
        let win = self.transcript_win();
        let scroll_top = win.scroll_top();
        let marks = win.document_view_state().marks();
        let at_tail = self
            .window_scroll_snapshot(crate::app::TRANSCRIPT_WIN)
            .is_some_and(|scroll| scroll.follow || scroll.is_pinned_to_tail(win));
        let search_current = self
            .overlays
            .search_session()
            .filter(|session| session.target == crate::app::TRANSCRIPT_WIN)
            .and_then(|session| session.transcript_anchor());
        let transcript = self.conversation.transcript_mut();
        let hold = if keep_tail && at_tail {
            TranscriptViewHold::Tail
        } else if let Some(screen_row) = marks.cursor.row.checked_sub(scroll_top) {
            TranscriptViewHold::Cursor { screen_row }
        } else {
            TranscriptViewHold::Top(transcript.mark_position(
                &self.lua,
                width,
                crate::smelt_edit::DocPosition {
                    row: scroll_top,
                    byte_col: 0,
                },
            ))
        };
        TranscriptViewAnchors {
            hold,
            marks: transcript.mark_view(&self.lua, width, marks),
            search_current,
        }
    }

    pub(super) fn restore_transcript_view_anchors(
        &mut self,
        width: u16,
        anchors: TranscriptViewAnchors,
    ) {
        let theme = self.ui.theme().clone();
        let transcript = self.conversation.transcript_mut();
        let marks = transcript.position_of_view_marks(&self.lua, width, anchors.marks);
        let scroll_top = match anchors.hold {
            TranscriptViewHold::Tail => None,
            TranscriptViewHold::Cursor { screen_row } => {
                Some(marks.cursor.row.saturating_sub(screen_row))
            }
            TranscriptViewHold::Top(mark) => {
                Some(transcript.position_of_mark(&self.lua, width, mark).row)
            }
        };
        let search_current = anchors.search_current.map(|anchor| {
            transcript.resolve_search_range_anchor(&self.lua, width, &theme, &anchor)
        });

        if let Some(win) = self.ui.win_mut(crate::app::TRANSCRIPT_WIN) {
            let mut state = win.document_view_state();
            state.set_marks(marks);
            win.set_document_view_state(state);
            match scroll_top {
                Some(row) => win.pin_scroll(row),
                None => win.follow_tail(),
            }
        }

        if let Some(matched) = search_current {
            self.overlays
                .replace_current_transcript_search_match(matched);
        }
    }

    /// Has the next projection show the cursor's content at `screen_row`. The
    /// view follows the tail when it ends there.
    pub(super) fn project_held_transcript_cursor(
        &mut self,
        width: u16,
        screen_row: crate::smelt_edit::RowIndex,
        scroll_before: crate::smelt_edit::RowIndex,
    ) {
        let cursor = self.transcript_win().document_view_state().cursor;
        let anchor = self
            .conversation
            .transcript_mut()
            .viewport_anchor_at_row(&self.lua, width, cursor.row);
        self.record_transcript_scroll_intent_for_projection(
            "fold",
            TranscriptScrollIntent::RevealPosition {
                anchor,
                target_screen_row: screen_row,
                cursor_byte_col: Some(cursor.byte_col),
                follow_at_tail: true,
            },
            scroll_before,
            TranscriptProjectionRestore::default(),
            Some(cursor.row.saturating_sub(screen_row)),
        );
    }
}
