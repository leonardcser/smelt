//! Pointer input, commands and row access for windows backed by a document.

use crate::app::transcript::TranscriptProjectionRestore;
use crate::app::transcript_scroll::{
    signed_row_delta, TranscriptRevealCursor, TranscriptScrollIntent, TranscriptViewportAnchor,
};
use crate::app::transcript_seek::Goal;
use crate::app::TuiApp;
use smelt_core::part::Part;
use smelt_edit::{
    CopyOutput, DisplayDocument, DocPosition, DocumentCommand, DocumentViewExecutor,
    MaterializedRows, ReadDocument, RowIndex, RowsCopy, SpanAction, Status, WinId, Window,
};

impl TuiApp {
    pub(crate) fn win_uses_document_view(&self, win: WinId) -> bool {
        self.transcript_document_is_attached_to(win)
            || self
                .ui
                .win(win)
                .is_some_and(|win| win.has_materialized_rows())
    }

    pub(crate) fn transcript_document_is_attached_to(&self, win: WinId) -> bool {
        self.ui.win(win).and_then(|win| win.document_handle())
            == Some(crate::app::TRANSCRIPT_DOCUMENT)
    }

    pub(crate) fn with_display_document_for_win<R>(
        &mut self,
        win: WinId,
        f: impl FnOnce(&mut dyn DisplayDocument) -> R,
    ) -> Option<R> {
        if self.transcript_document_is_attached_to(win) {
            self.sync_transcript_renderer_generation();
            let width = self.transcript_width() as u16;
            let theme = self.ui.theme().clone();
            return Some(
                self.transcript
                    .with_display_document(&self.lua, width, &theme, f),
            );
        }
        if self.session_preview_is_attached_to(win) {
            return self.with_session_preview_display_document(win, f);
        }
        let mut document = self.ui.display_document(win)?;
        Some(f(document.as_mut()))
    }

    #[cfg(test)]
    pub(crate) fn document_snapshot_for_win(
        &mut self,
        win: WinId,
    ) -> Option<smelt_edit::DisplaySnapshot> {
        self.with_display_document_for_win(win, |document| document.snapshot())
    }

    /// The text of `copy` in `win`, or `None` when the document cannot read all
    /// of it now.
    pub(crate) fn read_document_rows(&mut self, win: WinId, copy: RowsCopy) -> Option<CopyOutput> {
        self.with_display_document_for_win(win, |document| {
            document.copy_range(copy.range, copy.markdown)
        })
        .flatten()
    }

    /// Copies the rows that the mouse selected in `win`, now or once their text
    /// is here.
    pub(super) fn copy_document_rows(&mut self, win: WinId, copy: RowsCopy) {
        let rows = copy.range.start.row..copy.range.last_selected_row().saturating_add(1);
        let unread = self
            .with_display_document_for_win(win, |document| document.unread_row(rows.clone(), true));
        if unread.flatten().is_some() {
            self.wait_for_text(win, rows, Goal::Copy(copy));
            return;
        }
        let text = self.read_document_rows(win, copy);
        if let Some(text) = self.notice_unless_copied(text) {
            self.yank_to_clipboard(text);
        }
    }

    /// Warns when the document could not read what the user copied, rather than
    /// copying part of it.
    fn notice_unless_copied(&mut self, text: Option<CopyOutput>) -> Option<CopyOutput> {
        if text.is_none() {
            self.notify_error("Could not copy the selection: its text cannot be read now".into());
        }
        text
    }

    /// What opens at `pos`: the action a span carries, else the URL, email
    /// address or existing file its text names.
    pub(crate) fn document_action_at(
        &mut self,
        win: WinId,
        pos: DocPosition,
    ) -> Option<SpanAction> {
        use smelt_transcript::content::actions::text_action;

        let cwd = self.lifecycle.workspace.cwd_path().to_owned();
        self.with_display_document_for_win(win, |document| {
            document
                .action_at(pos)
                .or_else(|| text_action(&document.link_text_at(pos)?, Some(&cwd)))
        })
        .flatten()
    }

    /// The action of the span at `pos`, without looking for a link or path in
    /// plain text.
    pub(crate) fn document_span_action_at(
        &mut self,
        win: WinId,
        pos: DocPosition,
    ) -> Option<SpanAction> {
        self.with_display_document_for_win(win, |document| document.action_at(pos))
            .flatten()
    }

    pub(crate) fn document_view_position_at_mouse_for_win(
        &mut self,
        win: WinId,
        event: crossterm::event::MouseEvent,
    ) -> Option<DocPosition> {
        let (view, buf, active) = {
            let win_ref = self.ui.win(win)?;
            (
                win_ref.pointer_view()?,
                win_ref.buf,
                win_ref.has_materialized_rows(),
            )
        };
        if active {
            let (win_ref, buf_ref) = self.ui.win_and_buf_mut(win, buf);
            return win_ref?.viewer_doc_pos_at_mouse(buf_ref?, event);
        }
        self.with_display_document_for_win(win, |document| {
            DocumentViewExecutor::position_at_mouse(document, event, view)
        })
        .flatten()
    }

    pub(crate) fn handle_document_view_mouse_for_win(
        &mut self,
        win: WinId,
        event: crossterm::event::MouseEvent,
        click_count: u8,
        now: std::time::Instant,
    ) -> (Status, Option<CopyOutput>) {
        let (buf, state, vim_mode, view, vim_enabled, cursor) = {
            let Some(win_ref) = self.ui.win(win) else {
                return (Status::Ignored, None);
            };
            let buf = win_ref.buf;
            let Some(view) = win_ref.pointer_view() else {
                return (Status::Ignored, None);
            };
            let Some(cursor) = self
                .ui
                .buf(buf)
                .and_then(|buf| win_ref.viewer_doc_cursor(buf))
            else {
                return (Status::Ignored, None);
            };
            (
                buf,
                win_ref.document_view_state(),
                win_ref.vim_mode(),
                view,
                win_ref.vim_enabled(),
                cursor,
            )
        };
        let scroll_top = view.scroll_top;

        // Once a row document has been rendered, mouse coordinates belong to that
        // materialized buffer slice. Sparse documents may refine their estimated
        // total during `snapshot`; using that estimate for hit testing can make a
        // click land on a different row than the one currently on screen.
        let (status, copied) = if self.transcript_document_is_attached_to(win) {
            self.sync_transcript_renderer_generation();
            let width = self.transcript_width() as u16;
            let theme = self.ui.theme().clone();
            let (win_ref, buf_ref) = self.ui.win_and_buf_mut(win, buf);
            let (Some(win_ref), Some(buf_ref)) = (win_ref, buf_ref) else {
                return (Status::Ignored, None);
            };
            let (status, copied) =
                self.transcript
                    .with_display_document(&self.lua, width, &theme, |document| {
                        win_ref.handle_document_view_mouse(
                            buf_ref,
                            document,
                            event,
                            click_count,
                            now,
                        )
                    });
            (status, copied.map(|copied| copied.text))
        } else if state.active {
            let (win_ref, buf_ref) = self.ui.win_and_buf_mut(win, buf);
            let (Some(win_ref), Some(buf_ref)) = (win_ref, buf_ref) else {
                return (Status::Ignored, None);
            };
            let (status, range) = win_ref.handle_row_mouse(buf_ref, event, click_count, now);
            if let Some(range) = range {
                self.copy_document_rows(win, RowsCopy::selection(range));
            }
            (status, None)
        } else {
            let Some((status, copied, state_after, vim_mode_after, scroll_top_after)) = self
                .with_display_document_for_win(win, |document| {
                    let mut state = state;
                    let mut vim_mode = vim_mode;
                    let mut view = view;
                    let total_rows = document.snapshot().total_rows;
                    state.active = true;
                    state.materialized = MaterializedRows {
                        clamped_scroll: scroll_top,
                        row_base: 0,
                        total_rows,
                        materialized_rows: total_rows,
                    };
                    state.cursor = smelt_edit::DocPosition {
                        row: cursor.row.min(total_rows.saturating_sub(1)),
                        byte_col: cursor.byte_col,
                    };
                    let (status, copied) = DocumentViewExecutor::handle_mouse(
                        &mut state,
                        document,
                        event,
                        &mut view,
                        click_count,
                        vim_enabled,
                        &mut vim_mode,
                        now,
                    );
                    (status, copied, state, vim_mode, view.scroll_top)
                })
            else {
                return (Status::Ignored, None);
            };
            if let Some(win_ref) = self.ui.win_mut(win) {
                win_ref.set_document_view_state(state_after);
                win_ref.set_resolved_scroll(scroll_top_after);
                if win_ref.vim_mode() != vim_mode_after {
                    win_ref.set_vim_mode(vim_mode_after);
                }
            }
            (status, copied.map(|copied| copied.text))
        };
        let copy = copied.and_then(|text| self.notice_unless_copied(text));

        let viewport_rows = view.viewport.rect.height;
        if let (Some(win_ref), Some(buf_ref)) = self.ui.win_and_buf_mut(win, buf) {
            win_ref.reveal_row_cursor(buf_ref, viewport_rows);
        }

        (status, copy)
    }

    fn transcript_anchor_or_approximate_row_seek(
        &mut self,
        viewport_cols: u16,
        row: RowIndex,
    ) -> TranscriptScrollIntent {
        let anchor = self
            .transcript
            .viewport_anchor_at_row(&self.lua, viewport_cols.max(1), row);
        if matches!(anchor, TranscriptViewportAnchor::EstimatedRow(_)) {
            TranscriptScrollIntent::ApproximateRowSeek(row)
        } else {
            TranscriptScrollIntent::ExactContentAnchor(anchor)
        }
    }

    /// Runs `command` in `win` and returns the text it copies, if it goes to
    /// `register` now. It waits for the text of rows that it has to read.
    pub(crate) fn execute_document_view_command_for_win(
        &mut self,
        win: WinId,
        command: DocumentCommand,
        register: Option<char>,
        viewport_rows: u16,
        now: std::time::Instant,
    ) -> Option<CopyOutput> {
        let (
            buf,
            mut state,
            mut vim_mode,
            mut scroll_top,
            mut scroll_left,
            scroll,
            viewport_cols,
            cursor,
        ) = {
            let win = self.ui.win(win)?;
            let buf = win.buf;
            let cursor = self
                .ui
                .buf(buf)
                .and_then(|buf| win.viewer_doc_cursor(buf))?;
            (
                buf,
                win.document_view_state(),
                win.vim_mode(),
                win.scroll_top(),
                win.scroll_left,
                win.scroll_policy(),
                win.viewport
                    .map(|viewport| viewport.columns.text_width)
                    .unwrap_or(0),
                cursor,
            )
        };
        if let DocumentCommand::Move {
            motion: smelt_edit::Motion::Block(motion),
            count,
        } = command
        {
            if win == crate::app::TRANSCRIPT_WIN
                && self.reveal_transcript_block_jump(motion, count.unwrap_or(1))
            {
                return None;
            }
        }
        let local_transcript_command = win == crate::app::TRANSCRIPT_WIN
            && matches!(
                command,
                DocumentCommand::MoveRows(_)
                    | DocumentCommand::PageRows(_)
                    | DocumentCommand::HalfPageRows(_)
                    | DocumentCommand::ScrollRows(_)
            );
        let selection_active_before =
            state.selection_anchor.is_some() || state.pointer_press_active();
        let defer_local_transcript_scroll = local_transcript_command;
        let window_scroll_before = scroll_top;
        if defer_local_transcript_scroll {
            scroll_top = self.transcript.local_command_scroll_top(scroll_top);
        }
        let command_scroll_before = scroll_top;
        let pending_local_scroll_before =
            defer_local_transcript_scroll && self.transcript.has_pending_local_scroll_top();
        let defer_transcript_tail = win == crate::app::TRANSCRIPT_WIN
            && command.goes_to_buffer_end()
            && !selection_active_before
            && state.active
            && viewport_rows > 0;
        if defer_transcript_tail {
            let restore = TranscriptProjectionRestore {
                cursor_screen_row: Some(viewport_rows.saturating_sub(1)),
                cursor_document_position: None,
            };
            self.record_transcript_scroll_intent_for_projection(
                "document_command",
                TranscriptScrollIntent::Tail,
                window_scroll_before,
                restore,
                None,
            );
            return None;
        }
        if defer_local_transcript_scroll && state.active && viewport_rows > 0 {
            if let Some(local_scroll) = self.transcript.local_scroll_for_document_command(
                command,
                viewport_rows,
                scroll_top,
                state.cursor.row,
            ) {
                if !pending_local_scroll_before {
                    self.transcript.prime_local_scroll_base(
                        &self.lua,
                        viewport_cols.max(1),
                        viewport_rows,
                        local_scroll.base_scroll,
                    );
                }
                state.cursor.row = local_scroll.cursor_row;
                if let Some(win_ref) = self.ui.win_mut(win) {
                    win_ref.set_document_view_state(state);
                }
                let restore = TranscriptProjectionRestore {
                    cursor_screen_row: Some(local_scroll.cursor_screen_row),
                    cursor_document_position: None,
                };
                self.record_transcript_scroll_intent_for_projection(
                    "document_command",
                    TranscriptScrollIntent::UserDelta {
                        rows: local_scroll.rows,
                    },
                    window_scroll_before,
                    restore,
                    Some(local_scroll.next_scroll),
                );
                return None;
            }
        }

        let reads_text = command.reads_text()
            && self
                .ui
                .win(win)
                .is_some_and(|win| win.row_source().is_some());
        let mut run = |document: &mut dyn DisplayDocument| {
            let total_rows = document.snapshot().total_rows;
            if !state.active {
                state.active = true;
                state.materialized = MaterializedRows {
                    clamped_scroll: scroll_top,
                    row_base: 0,
                    total_rows,
                    materialized_rows: total_rows,
                };
                state.cursor = smelt_edit::DocPosition {
                    row: cursor.row.min(total_rows.saturating_sub(1)),
                    byte_col: cursor.byte_col,
                };
            }
            DocumentViewExecutor::execute(
                &mut state,
                document,
                command,
                &mut vim_mode,
                &mut scroll_top,
                &mut scroll_left,
                viewport_rows,
                viewport_cols,
                scroll,
                now,
            )
            .map(|copied| copied.text)
        };
        let (copied, unread) = self.with_display_document_for_win(win, |document| {
            if !reads_text {
                return (run(document), None);
            }
            let mut document = ReadDocument::new(document);
            (run(&mut document), document.unread())
        })?;
        if let Some(rows) = unread {
            self.wait_for_text(win, rows, Goal::Command { command, register });
            return None;
        }

        let transcript_scroll_intent =
            if win == crate::app::TRANSCRIPT_WIN && scroll_top != command_scroll_before {
                let rows = signed_row_delta(command_scroll_before, scroll_top);
                let intent = if defer_local_transcript_scroll {
                    TranscriptScrollIntent::UserDelta { rows }
                } else if command.goes_to_buffer_end() {
                    self.transcript_anchor_or_approximate_row_seek(viewport_cols, scroll_top)
                } else if command.goes_to_buffer_start() {
                    match self.transcript.first_block() {
                        Some(block_id) => TranscriptScrollIntent::RevealBlock {
                            block_id,
                            screen_padding_top: 0,
                            cursor: Some(TranscriptRevealCursor::BlockStart {
                                byte_col: state.cursor.byte_col,
                            }),
                        },
                        None => TranscriptScrollIntent::Tail,
                    }
                } else if command.goes_to_row() {
                    // Rows above the target get measured, which moves it. The view
                    // goes along.
                    let row = state.cursor.row;
                    TranscriptScrollIntent::RevealPosition {
                        anchor: self.transcript.viewport_anchor_at_row(
                            &self.lua,
                            viewport_cols.max(1),
                            row,
                        ),
                        target_screen_row: row.saturating_sub(scroll_top),
                        cursor_byte_col: Some(state.cursor.byte_col),
                        follow_at_tail: false,
                    }
                } else {
                    self.transcript_anchor_or_approximate_row_seek(viewport_cols, scroll_top)
                };
                let restore = if defer_local_transcript_scroll
                    || matches!(command, DocumentCommand::ScrollCursor(_))
                {
                    TranscriptProjectionRestore {
                        cursor_screen_row: Some(Window::screen_row_or_edge(
                            state.cursor.row,
                            scroll_top,
                            viewport_rows,
                        )),
                        cursor_document_position: None,
                    }
                } else {
                    TranscriptProjectionRestore::default()
                };
                Some(("document_command", intent, window_scroll_before, restore))
            } else {
                None
            };
        let target_viewport_is_materialized = state
            .materialized
            .covers_viewport(scroll_top, viewport_rows.max(1));
        let defer_transcript_window_scroll = defer_local_transcript_scroll
            || (transcript_scroll_intent.is_some() && !target_viewport_is_materialized);
        if defer_transcript_window_scroll {
            if defer_local_transcript_scroll && !pending_local_scroll_before {
                self.transcript.prime_local_scroll_base(
                    &self.lua,
                    viewport_cols.max(1),
                    viewport_rows,
                    command_scroll_before,
                );
            }
            if let Some((label, intent, before, restore)) = transcript_scroll_intent.as_ref() {
                self.record_transcript_scroll_intent_for_projection(
                    *label,
                    intent.clone(),
                    *before,
                    *restore,
                    Some(scroll_top),
                );
            }
        }

        {
            let (win_ref, buf_ref) = self.ui.win_and_buf_mut(win, buf);
            let win_ref = win_ref?;
            let buf_ref = buf_ref?;
            win_ref.set_document_view_state(state);
            if win_ref.vim_mode() != vim_mode {
                win_ref.set_vim_mode(vim_mode);
            }
            win_ref.scroll_left = scroll_left;
            if !defer_transcript_window_scroll {
                match command {
                    DocumentCommand::ScrollRows(_) => {
                        win_ref.set_scroll(scroll_top, buf_ref);
                        win_ref.update_tail_state(buf_ref, viewport_rows);
                    }
                    DocumentCommand::ScrollCursor(_) => win_ref.pin_scroll(scroll_top),
                    DocumentCommand::PanColumns(_) => {}
                    _ => {
                        win_ref.set_resolved_scroll(scroll_top);
                        win_ref.pin_current_scroll();
                    }
                }
                win_ref.reveal_row_cursor(buf_ref, viewport_rows);
            }
        }
        if !defer_transcript_window_scroll {
            if let Some((label, intent, before, restore)) = transcript_scroll_intent.as_ref() {
                self.transcript.clear_pending_local_scroll_top();
                self.record_transcript_scroll_intent_for_projection(
                    *label,
                    intent.clone(),
                    *before,
                    *restore,
                    None,
                );
            }
        }
        if self.session_preview_is_attached_to(win)
            && (scroll_top != window_scroll_before
                || (!selection_active_before && state.selection_anchor.is_some())
                || command.goes_to_buffer_start()
                || command.goes_to_buffer_end())
        {
            let intent = if command.goes_to_buffer_end() && !selection_active_before {
                TranscriptScrollIntent::Tail
            } else {
                TranscriptScrollIntent::ApproximateRowSeek(scroll_top)
            };
            self.navigate_session_preview(win, intent);
        }
        self.notice_unless_copied(copied?)
    }
}
