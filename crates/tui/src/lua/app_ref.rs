//! Scoped TUI host access for Lua bindings.
//!
//! TUI and Core capabilities use separate scoped slots. The Core slot contains a
//! zero-state bridge that enters the TUI slot only for a synchronous Core
//! callback, so no overlapping mutable frontend and Core borrows are installed.

use crate::app::TuiApp;
use scoped_tls_hkt::scoped_thread_local;
use smelt_buffer::attachment;

pub(crate) struct SessionInfoSnapshot {
    pub(crate) id: String,
    pub(crate) artifact_dir: std::path::PathBuf,
    pub(crate) ephemeral: bool,
    pub(crate) title: Option<String>,
    pub(crate) slug: Option<String>,
    pub(crate) first_user_message: Option<std::sync::Arc<str>>,
    pub(crate) parent_id: Option<String>,
    pub(crate) created_at_ms: u64,
    pub(crate) updated_at_ms: u64,
    pub(crate) session_cwd: Option<String>,
    pub(crate) history_count: usize,
    pub(crate) message_count: usize,
    pub(crate) message_count_approximate: bool,
    pub(crate) turn_count: usize,
    pub(crate) usage: protocol::TokenUsage,
    pub(crate) managed_worktree: bool,
    pub(crate) project: String,
    pub(crate) branch: String,
    pub(crate) worktree: String,
    pub(crate) worktree_path: String,
}

pub(crate) enum DeferredLuaOperation {
    WindowKeymap {
        window: crate::smelt_edit::WinId,
        key: crate::smelt_edit::KeyBind,
        callback_id: u64,
    },
    WindowEvent {
        window: crate::smelt_edit::WinId,
        event: crate::smelt_edit::WinEvent,
        callback_id: u64,
    },
    PaintEvent {
        paint: crate::smelt_edit::layout::PaintId,
        event: crate::smelt_edit::WinEvent,
        callback_id: u64,
    },
}

thread_local! {
    static DEFERRED_LUA_OPERATIONS: std::cell::RefCell<Vec<DeferredLuaOperation>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

pub(crate) fn defer_registered_lua_operation(
    shared: &std::sync::Arc<crate::lua::LuaShared>,
    callback_id: u64,
    operation: DeferredLuaOperation,
) -> bool {
    let registered = shared
        .callbacks
        .lock()
        .is_ok_and(|callbacks| callbacks.contains_key(&callback_id));
    if registered {
        DEFERRED_LUA_OPERATIONS.with(|operations| operations.borrow_mut().push(operation));
    }
    registered
}

pub(crate) struct RuntimeLuaHost<'a> {
    app: &'a mut TuiApp,
}

impl RuntimeLuaHost<'_> {
    pub(crate) fn schedule_runtime_reconcile(&mut self) {
        self.app.schedule_runtime_reconcile();
    }

    pub(crate) fn active_model(&self) -> Option<smelt_core::runtime_state::ActiveModel> {
        self.app.core.config.active_model().cloned()
    }

    pub(crate) fn model_status(&self) -> crate::app::ModelStatusSnapshot {
        self.app.model_status_snapshot()
    }

    pub(crate) fn apply_model_ref(&mut self, name: &str) -> Result<(), String> {
        let key =
            smelt_core::config::resolve_model_ref(&self.app.core.config.available_models, name)
                .map(|model| model.key.clone())
                .map_err(|error| error.to_string())?;
        self.app.apply_model(&key, true);
        Ok(())
    }

    pub(crate) fn setting_value(&self, key: &str) -> Option<smelt_core::config::SettingValue> {
        let decl = smelt_core::config::setting_decl(key)?;
        Some((decl.read)(&self.app.core.config.settings))
    }

    pub(crate) fn show_theme(&mut self, theme: std::sync::Arc<smelt_core::theme::Theme>) {
        self.app.show_theme(theme);
    }

    pub(crate) fn notify_error(&mut self, message: String) {
        self.app.notify_error(message);
    }
}

pub(crate) struct ConversationLuaHost<'a> {
    app: &'a mut TuiApp,
}

impl ConversationLuaHost<'_> {
    pub(crate) fn session_epoch(&self) -> u64 {
        self.app
            .core
            .signals
            .get("session_epoch")
            .unwrap_or_default()
    }

    pub(crate) fn prompt_draft(&self) -> crate::app::prompt_runtime::PromptDraft {
        self.app
            .prompt
            .draft(crate::input::prompt_ctx_ref(&self.app.ui))
    }

    pub(crate) fn replace_prompt_text(&mut self, text: String) {
        {
            let mut context = crate::input::prompt_ctx_mut(&mut self.app.ui);
            self.app.prompt.replace_text(&mut context, text);
        }
        let _ = self.app.queue_prompt_text_changed_if_dirty();
    }

    pub(crate) fn queue_prompt_submit(
        &self,
        text: Option<String>,
        stage: crate::app::QueueStage,
    ) -> Result<(), String> {
        self.app.lua.shared().queue_prompt_submit(text, stage)
    }

    // Lua sees the prompt without its attachment markers: offsets are into
    // that text, and an offset where markers sit names the place after them.

    /// The prompt text without attachment markers, as a Lua string. It is
    /// made once per edit, so every caller until the next edit shares it.
    pub(crate) fn prompt_text(&self, lua: &mlua::Lua) -> mlua::Result<mlua::LuaString> {
        let buf = self.app.prompt_buf();
        let edit = (buf.id(), buf.source_tick());
        if let Some(cached) = lua.app_data_ref::<PromptText>() {
            if cached.edit == edit {
                return lua.registry_value(&cached.text);
            }
        }
        let text = if buf.attachments.is_empty() {
            lua.create_string(buf.source())?
        } else {
            lua.create_string(attachment::visible_text(buf.source()))?
        };
        lua.set_app_data(PromptText {
            edit,
            text: lua.create_registry_value(&text)?,
        });
        Ok(text)
    }

    /// Token prefix plus the character under the cursor, for completion detection.
    /// Offsets in the returned string are relative to its visible byte offset.
    pub(crate) fn prompt_token(&self, lua: &mlua::Lua) -> mlua::Result<(mlua::LuaString, usize)> {
        use smelt_buffer::text;
        let buf = self.app.prompt_buf();
        let source = buf.source();
        let cursor = self.app.prompt_win().cpos();
        // Match Lua's %s, which includes vertical tab.
        let start = text::slice(source, 0..cursor)
            .rfind(|c: char| c.is_ascii_whitespace() || c == '\u{b}')
            .map_or(0, |i| i + 1);
        let after = text::slice(source, cursor..source.len())
            .trim_start_matches(attachment::ATTACHMENT_MARKER);
        let end = text::next_char_boundary(source, source.len() - after.len());
        let token = text::slice(source, start..end);
        if buf.attachments.is_empty() {
            return Ok((lua.create_string(token)?, start));
        }
        Ok((
            lua.create_string(attachment::visible_text(token))?,
            attachment::visible_offset(source, start),
        ))
    }

    pub(crate) fn prompt_first_char(&self) -> Option<char> {
        self.app
            .prompt_buf()
            .source()
            .chars()
            .find(|&c| c != attachment::ATTACHMENT_MARKER)
    }

    pub(crate) fn save_prompt_draft(&mut self, original: &str, text: &str) -> bool {
        let prompt = &mut self.app.prompt;
        if prompt.labelled_text(crate::input::prompt_ctx_ref(&self.app.ui)) != original {
            return false;
        }
        prompt.replace_labelled_text(&mut crate::input::prompt_ctx_mut(&mut self.app.ui), text);
        let _ = self.app.queue_prompt_text_changed_if_dirty();
        true
    }

    pub(crate) fn prompt_cursor(&self) -> i64 {
        let buf = self.app.prompt_buf();
        let cursor = self.app.prompt_win().cpos();
        if buf.attachments.is_empty() {
            cursor as i64
        } else {
            attachment::visible_offset(buf.source(), cursor) as i64
        }
    }

    pub(crate) fn set_prompt_cursor(&mut self, position: i64) -> i64 {
        let context = crate::input::prompt_ctx_mut(&mut self.app.ui);
        let source = context.buf.source();
        let mut requested = position.max(0) as usize;
        if !context.buf.attachments.is_empty() {
            requested = attachment::source_offset(source, requested, true);
        }
        context
            .win
            .set_cpos(smelt_buffer::text::snap_grapheme(source, requested));
        context.win.clear_selection_anchor();
        context.win.clamp_anchors_to_source(source);
        self.prompt_cursor()
    }

    /// Replace each `[start, end)` of `changes`, ranges of the prompt as it
    /// is now, as one undo step, and put the cursor after the text of the
    /// last. A replacement keeps attachments inside it in order, just
    /// before the inserted text. Errors when ranges overlap.
    pub(crate) fn replace_prompt_ranges(
        &mut self,
        changes: Vec<(i64, i64, String)>,
    ) -> Result<i64, String> {
        if changes.is_empty() {
            return Ok(self.prompt_cursor());
        }
        let context = crate::input::prompt_ctx_mut(&mut self.app.ui);
        let ranges = changes
            .into_iter()
            .map(|(start, end, text)| (start.max(0) as usize, end.max(0) as usize, text))
            .collect();
        let cursor = context
            .buf
            .text_mut()
            .replace_visible_ranges(context.win.cpos(), ranges)?;
        context.win.set_cpos(cursor);
        context.win.clear_selection_anchor();
        context.win.clamp_anchors_to_source(context.buf.source());
        let _ = self.app.queue_prompt_text_changed_if_dirty();
        Ok(self.prompt_cursor())
    }

    /// Show `mark`, whose offsets are into the text Lua sees, over the prompt.
    pub(crate) fn add_prompt_mark(
        &mut self,
        ns: smelt_buffer::buffer::NsId,
        mark: smelt_buffer::source_marks::SourceMark,
    ) {
        let context = crate::input::prompt_ctx_mut(&mut self.app.ui);
        let mark = if context.buf.attachments.is_empty() {
            mark
        } else {
            let source = context.buf.source();
            mark.map_bytes(
                |offset| attachment::source_offset(source, offset, true),
                |offset| attachment::source_offset(source, offset, false),
            )
        };
        context.buf.add_source_mark(ns, mark);
    }

    pub(crate) fn clear_prompt_marks(&mut self, ns: smelt_buffer::buffer::NsId) {
        crate::input::prompt_ctx_mut(&mut self.app.ui)
            .buf
            .clear_source_marks(ns);
    }

    pub(crate) fn queued_prompt_rows(&self) -> Vec<crate::app::queue::QueuedRow> {
        self.app.prompt.queued_rows()
    }

    pub(crate) fn prompt_is_empty(&self) -> bool {
        self.app.prompt_is_empty()
    }

    pub(crate) fn edit_prompt(
        &mut self,
        edit: impl FnOnce(
            &mut crate::app::prompt_runtime::PromptRuntime,
            &mut crate::text_edit::EditCtx<'_>,
        ) -> bool,
    ) -> bool {
        let mut ctx = crate::input::prompt_ctx_mut(&mut self.app.ui);
        ctx.win.commit_pending_caret_click(ctx.buf);
        if !edit(&mut self.app.prompt, &mut ctx) {
            return false;
        }
        ctx.win.set_curswant(None);
        self.app.core.clipboard.kill_ring.clear_yank();
        let _ = self.app.queue_prompt_text_changed_if_dirty();
        true
    }

    pub(crate) fn prompt_has_stash(&self) -> bool {
        self.app.prompt.has_stash()
    }

    pub(crate) fn transcript_navigation_block(
        &self,
        session_id: &str,
        navigation_generation: u64,
        anchor: crate::app::transcript::TranscriptSemanticAnchor,
        roles: &[&str],
        direction: crate::app::transcript::TranscriptNavigationDirection,
    ) -> Option<crate::app::transcript::TranscriptNavigationBlock> {
        if self.app.conversation.session().id != session_id
            || self
                .app
                .conversation
                .transcript()
                .history()
                .navigation_generation()
                != navigation_generation
        {
            return None;
        }
        self.app
            .conversation
            .transcript()
            .navigation_block(anchor, roles, direction)
    }

    pub(crate) fn stream_arrival_time(&self) -> std::time::Instant {
        self.app
            .stream_event_arrived_at
            .unwrap_or_else(|| self.app.core.clock.instant_now())
    }

    pub(crate) fn register_transcript_stream(
        &mut self,
        stream: crate::lua::api::transcript::WeakTranscriptStream,
    ) {
        self.app.plugin_streams.push(stream);
    }

    pub(crate) fn render_transcript_stream(
        &mut self,
        buffer_id: crate::smelt_edit::BufId,
        width: Option<u16>,
        projection: &mut smelt_view::transcript_buf::TranscriptProjection,
        history: &mut smelt_transcript::transcript_model::BlockHistory,
    ) {
        let target_width = self
            .app
            .ui
            .iter_wins()
            .filter(|(_, window)| window.buf == buffer_id)
            .filter_map(|(window_id, _)| self.app.ui.win_content_width(window_id))
            .max();
        let width = width
            .or(target_width)
            .unwrap_or_else(|| smelt_view::term_width().saturating_sub(2).max(1) as u16)
            .max(1);
        let theme = self.app.ui.theme().clone();
        let Some(buffer) = self.app.ui.buf_mut(buffer_id) else {
            return;
        };
        projection.project_all(&self.app.lua, buffer, history, width, &theme);
    }

    pub(crate) fn loaded_transcript_text(&mut self) -> String {
        self.app
            .materialize_loaded_transcript_display_rows_expensive()
            .join("\n")
    }

    pub(crate) fn request_loaded_transcript_text(&mut self, callback: mlua::Function) {
        self.app.request_transcript_detail(
            crate::app::transcript_detail::TranscriptDetailKind::LoadedText,
            callback,
        );
    }

    pub(crate) fn request_loaded_transcript_blocks(&mut self, callback: mlua::Function) {
        self.app.request_transcript_detail(
            crate::app::transcript_detail::TranscriptDetailKind::LoadedBlocks,
            callback,
        );
    }

    pub(crate) fn transcript_reference_window(
        &self,
        query: smelt_transcript::content::references::recent::Query,
        cache: smelt_transcript::content::references::recent::Cache,
    ) -> (
        smelt_transcript::content::references::recent::Window,
        Option<smelt_session::SessionStoreAddress>,
    ) {
        let doc = self.app.conversation.transcript();
        let window = smelt_transcript::content::references::recent::Window::capture(
            doc.history(),
            &self.app.conversation.session().id,
            query,
            cache,
        );
        (window, doc.store_address().cloned())
    }

    pub(crate) fn transcript_is_empty(&self) -> bool {
        self.app.conversation.transcript().is_empty()
    }

    pub(crate) fn loaded_transcript_blocks(
        &mut self,
    ) -> Vec<crate::app::transcript::TranscriptBlockSnapshot> {
        self.app.loaded_transcript_block_snapshots()
    }

    pub(crate) fn visible_transcript_blocks(
        &self,
    ) -> Vec<crate::app::transcript::VisibleTranscriptBlock> {
        self.app.visible_transcript_blocks()
    }

    pub(crate) fn transcript_rows(
        &mut self,
        start: crate::smelt_edit::RowIndex,
        count: crate::smelt_edit::RowIndex,
    ) -> Vec<String> {
        self.app.transcript_visible_rows(start, count)
    }

    pub(crate) fn transcript_top_inset(&self) -> crate::smelt_edit::RowIndex {
        self.app.transcript_top_inset()
    }

    pub(crate) fn committed_transcript_view(&self) -> Option<crate::app::CommittedTranscriptView> {
        self.app.conversation.committed_transcript_view()
    }

    pub(crate) fn reveal_transcript_target_at_top(
        &mut self,
        session_id: &str,
        record_index: usize,
        block_id: smelt_transcript::transcript_model::BlockId,
        top_padding: crate::smelt_edit::RowIndex,
        move_cursor: bool,
    ) -> bool {
        self.app.conversation.session().id == session_id
            && self.app.reveal_transcript_target_at_top(
                record_index,
                block_id,
                top_padding,
                move_cursor,
            )
    }

    pub(crate) fn transcript_image_at_cursor(&mut self) -> Option<smelt_view::picture::Image> {
        self.app.transcript_image_at_cursor()
    }

    pub(crate) fn transcript_output_at_row(
        &mut self,
        row: Option<crate::smelt_edit::RowIndex>,
    ) -> Option<crate::app::transcript::TranscriptOutput> {
        self.app.transcript_output_at_row(row)
    }

    pub(crate) fn fold_transcript_node_at_row(
        &mut self,
        row: crate::smelt_edit::RowIndex,
        action: smelt_view::transcript_buf::FoldAction,
        activation: smelt_view::transcript_buf::FoldActivation,
    ) -> bool {
        self.app
            .fold_transcript_node_at_row(row, action, activation)
    }

    pub(crate) fn fold_all_transcript_nodes(
        &mut self,
        action: smelt_view::transcript_buf::FoldAction,
    ) -> bool {
        self.app.fold_all_transcript_nodes(action)
    }

    pub(crate) fn fold_transcript_block_kind(
        &mut self,
        kind: &str,
        action: smelt_view::transcript_buf::FoldAction,
    ) -> bool {
        self.app.fold_transcript_block_kind(kind, action)
    }

    pub(crate) fn prompt_history(&self) -> &crate::input::History {
        self.app.prompt.history()
    }
}

pub(crate) struct AgentLuaHost<'a> {
    app: &'a mut TuiApp,
}

impl AgentLuaHost<'_> {
    pub(crate) fn confirm_preview_request(
        &self,
        handle_id: u64,
    ) -> Option<(
        String,
        std::collections::HashMap<String, serde_json::Value>,
        protocol::InvocationId,
    )> {
        self.app.core.confirms.get(handle_id).map(|entry| {
            (
                entry.req.tool_name.clone(),
                entry.req.args.clone(),
                entry.req.invocation_id,
            )
        })
    }

    pub(crate) fn resolve_confirm(
        &mut self,
        handle_id: u64,
        choice: smelt_transcript::transcript_model::ConfirmChoice,
        message: Option<String>,
    ) -> bool {
        let Some(owner) = self.app.ui.active_modal_owner() else {
            return false;
        };
        if self.app.overlays.approvals.get(&owner) != Some(&handle_id)
            || self.app.dialog_keys_guarded()
            || self.app.lua_candidate_loading()
        {
            return false;
        }
        if matches!(
            choice,
            smelt_transcript::transcript_model::ConfirmChoice::SessionPath
        ) && self
            .app
            .core
            .confirms
            .get(handle_id)
            .is_none_or(|entry| entry.scope.is_none())
        {
            return false;
        }
        let Some(entry) = self.app.core.confirms.take(handle_id) else {
            return false;
        };
        self.app.core.signals.emit_dyn(
            "confirm_resolved",
            std::rc::Rc::new(smelt_core::signals::ConfirmResolved {
                handle_id,
                decision: crate::lua::api::confirm::decision_label(choice).into(),
            }),
        );
        self.app.handle_confirm_resolve(choice, message, &entry);
        true
    }

    pub(crate) fn unqueue_prompt(&mut self) -> bool {
        self.app.drain_queued_inputs_into_prompt()
    }

    pub(crate) fn cancel_engine_work(&mut self) {
        if self.app.cancel_session_handoff() {
            return;
        }
        if self.app.conversation.turn_pause().is_some() {
            self.app.cancel_turn_work();
        } else if self.app.prompt.queue_is_empty() {
            self.app.discard_turn(crate::app::TurnEnd::Cancelled);
        } else {
            self.app.drain_queued_inputs_into_prompt();
        }
    }

    pub(crate) fn reload_lua(&mut self) -> bool {
        self.app.schedule_lua_reload()
    }

    fn command_sent_at_ms(&self) -> u64 {
        smelt_core::lua::current_command_sent_at_ms()
            .unwrap_or_else(|| protocol::clock::unix_time_ms(self.app.core.clock.as_ref()))
    }

    pub(crate) fn submit_custom_command(
        &mut self,
        command: crate::app::custom_commands::CustomCommand,
    ) {
        let sent_at_ms = self.command_sent_at_ms();
        if self.app.prompt_work_state() == crate::app::PromptWorkState::Idle {
            let turn = self.app.begin_custom_command_turn(command, sent_at_ms);
            self.app.conversation.set_active(turn);
        } else {
            self.queue_command_input(crate::app::QueuedInput::custom_command_request(
                command, sent_at_ms,
            ));
        }
    }

    pub(crate) fn prepare_command(
        &mut self,
        display: String,
    ) -> Option<tokio_util::sync::CancellationToken> {
        let preparation = smelt_core::lua::current_task_cancel()?;
        let command = crate::app::queue::PreparingCommand {
            display: format!("/{display}"),
            sent_at_ms: self.command_sent_at_ms(),
            preparation: preparation.clone(),
        };
        if self.app.prompt_work_state() == crate::app::PromptWorkState::Idle {
            self.app.begin_preparing_command_turn(command, false);
        } else if !self.queue_command_input(crate::app::QueuedInput::PreparingCommand(command)) {
            return None;
        }
        Some(preparation)
    }

    fn queue_command_input(&mut self, queued: crate::app::QueuedInput) -> bool {
        let target = smelt_core::lua::current_command_queue_target()
            .map(crate::app::QueueStage::from_command_target)
            .unwrap_or(crate::app::QueueStage::Turn);
        self.app.queue_explicit_submission(queued, target)
    }

    pub(crate) fn finish_command_preparation(
        &mut self,
        preparation: &tokio_util::sync::CancellationToken,
        result: Option<crate::app::custom_commands::CustomCommand>,
    ) {
        self.app.finish_command_preparation(preparation, result);
    }

    pub(crate) fn resume_paused_turn(&mut self, token: u64) -> bool {
        self.app.resume_paused_turn(Some(token))
    }

    pub(crate) fn submit_custom_command_continuation(
        &mut self,
        command: crate::app::custom_commands::CustomCommand,
        continuation_token: u64,
    ) -> bool {
        if self.app.prompt_input_is_busy()
            || self.app.modal_blocks_agent()
            || self.app.conversation.turn_pause().is_some()
            || !self.app.prompt.queue_is_empty()
            || !self
                .app
                .conversation
                .consume_continuation(continuation_token)
        {
            return false;
        }
        let sent_at_ms = self.command_sent_at_ms();
        let turn = self
            .app
            .begin_custom_command_continuation(command, sent_at_ms);
        let started = turn.is_some() || self.app.turn_submission_is_pending();
        self.app.conversation.set_active(turn);
        started
    }

    pub(crate) fn busy_registration(&mut self, label: String) -> smelt_core::lua::reg::LuaReg {
        let token = self.app.busy_stack.push_lua_token(label);
        smelt_core::lua::reg::LuaReg::new(move || token.release())
    }

    pub(crate) fn is_busy(&self) -> bool {
        self.app.busy_stack.is_busy()
    }

    pub(crate) fn focused_vim_mode(&self) -> Option<crate::smelt_edit::VimMode> {
        self.app.focused_vim_mode()
    }

    pub(crate) fn set_focused_vim_mode(&mut self, mode: crate::smelt_edit::VimMode) {
        self.app.set_focused_vim_mode(mode);
    }

    pub(crate) fn set_mode(&mut self, mode: protocol::AgentMode) {
        self.app.set_mode(mode, true);
    }

    pub(crate) fn set_reasoning_effort(
        &mut self,
        effort: protocol::ReasoningEffort,
    ) -> Result<(), String> {
        self.app.set_reasoning_effort(effort, true)
    }

    pub(crate) fn focus_name(&self) -> &'static str {
        match self.app.app_focus {
            crate::app::AppFocus::Content => "transcript",
            crate::app::AppFocus::Prompt => "prompt",
        }
    }

    pub(crate) fn request_quit(&mut self, exit: Option<crate::app::QuitExit>) {
        self.app.pending_quit = true;
        if exit.is_some() {
            self.app.quit_exit = exit;
        }
    }

    pub(crate) fn request_restart(&mut self) -> Result<(), String> {
        if !self.app.agent_session() {
            return Err("a Lua subcommand cannot restart".into());
        }
        if self.app.conversation.restart_argv().is_none() {
            return Err("this session is not saved, so a restart would lose it".into());
        }
        self.app.pending_quit = true;
        if self.app.exit_kind == crate::app::ExitKind::Quit {
            self.app.exit_kind = crate::app::ExitKind::Restart;
        }
        Ok(())
    }
}

pub(crate) struct PlatformLuaHost<'a> {
    app: &'a mut TuiApp,
}

impl PlatformLuaHost<'_> {
    pub(crate) fn open_editor(&mut self, path: &str, line: Option<u32>) -> Result<(), String> {
        self.app.open_file_in_editor(path, line)
    }

    pub(crate) fn run_in_terminal(
        &mut self,
        argv: &[String],
        cwd: Option<&str>,
    ) -> Result<(), String> {
        self.app.run_in_terminal(argv, cwd)
    }

    pub(crate) fn write_terminal_control(&mut self, bytes: &[u8]) -> std::io::Result<bool> {
        self.app.write_terminal_control(bytes)
    }

    pub(crate) fn set_terminal_title(&mut self, bytes: &[u8]) -> std::io::Result<bool> {
        self.app.set_terminal_title(bytes)
    }

    pub(crate) fn clear_terminal_title(&mut self, bytes: &[u8]) -> std::io::Result<bool> {
        self.app.clear_terminal_title(bytes)
    }

    pub(crate) fn terminal_is_focused(&self) -> bool {
        self.app.terminal_is_focused()
    }

    fn idle_since(&self, time: std::time::Instant) -> u64 {
        let idle = self
            .app
            .core
            .clock
            .instant_now()
            .saturating_duration_since(time);
        u64::try_from(idle.as_millis()).unwrap_or(u64::MAX)
    }

    pub(crate) fn input_idle_ms(&self) -> u64 {
        self.idle_since(self.app.timers.last_input)
    }

    pub(crate) fn key_idle_ms(&self) -> Option<u64> {
        self.app
            .timers
            .last_keypress
            .map(|time| self.idle_since(time))
    }

    pub(crate) fn ui_size(&self) -> (u16, u16) {
        (self.app.last_width, self.app.last_height)
    }
}

pub(crate) struct UiLuaHost<'a> {
    app: &'a mut TuiApp,
}

impl UiLuaHost<'_> {
    pub(crate) fn prompt_images(&self) -> Vec<smelt_view::picture::Image> {
        self.app
            .prompt_buf()
            .attachments
            .iter()
            .cloned()
            .map(smelt_view::picture::Image::attachment)
            .collect()
    }

    pub(crate) fn prompt_image_at_cursor(&self) -> Option<smelt_view::picture::Image> {
        self.app
            .prompt_attachment_at_cursor()
            .cloned()
            .map(smelt_view::picture::Image::attachment)
    }

    pub(crate) fn with_ui<R>(
        &mut self,
        callback: impl FnOnce(&mut crate::smelt_edit::Ui) -> R,
    ) -> R {
        callback(&mut self.app.ui)
    }

    pub(crate) fn cancel_shell(&mut self, id: u64) -> bool {
        self.app.overlays.cancel_shell(id)
    }

    pub(crate) fn close_decoration(&mut self, id: crate::smelt_edit::DecorationId) {
        self.app.close_decoration(id);
    }

    pub(crate) fn close_overlay_leaf(&mut self, id: crate::smelt_edit::WinId) {
        self.app.close_overlay_leaf(id);
    }

    pub(crate) fn focus_window(&mut self, id: crate::smelt_edit::WinId) {
        let focused = self.app.focus_window(id);
        let owner = self.app.lua_owner();
        // A source can request focus while its first layout is being built,
        // after the pending refresh was consumed but before the leaf mounts.
        if !focused
            && self.app.ui.active_modal().is_none()
            && (owner.layout_refresh_pending()
                || smelt_core::lua::reg::RegistrationScope::owns("window", id.0))
        {
            owner.request_focus_after_layout(id);
        }
    }

    pub(crate) fn focus_transcript(&mut self) -> bool {
        if !self.app.focus_window(crate::app::TRANSCRIPT_WIN) {
            return false;
        }
        self.app.refocus_content();
        true
    }

    pub(crate) fn is_window_focused(&self, id: crate::smelt_edit::WinId) -> bool {
        self.app.ui.focus() == Some(id)
    }

    pub(crate) fn resize_window(
        &mut self,
        id: crate::smelt_edit::WinId,
        axis: crate::smelt_edit::layout::Axis,
        delta: i32,
    ) -> bool {
        let resized = self.app.ui.resize_window(id, axis, delta);
        if resized {
            self.app.refresh_main_layout();
        }
        resized
    }

    pub(crate) fn validate_view_layout(
        &mut self,
        node: &crate::lua::api::overlay_layout::LayoutNode,
        previous: Option<&crate::lua::api::overlay_layout::LayoutNode>,
    ) -> Result<(), String> {
        use crate::lua::api::overlay_layout::LayoutNode;
        let tree = crate::lua::ui_ops::build_layout_tree(self.app, node, &mut Vec::new())?;
        let replaced: std::collections::HashSet<_> = previous
            .into_iter()
            .flat_map(LayoutNode::nodes)
            .filter_map(|node| match node {
                LayoutNode::Split { split, .. } => Some(split.id()),
                _ => None,
            })
            .collect();
        crate::lua::ui_ops::validate_split_mounts(&tree, self.app.ui.layout_trees(), |id| {
            replaced.contains(&id)
        })
    }

    pub(crate) fn measure_layout(
        &mut self,
        node: &crate::lua::api::overlay_layout::LayoutNode,
        cap: (u16, u16),
    ) -> Result<(u16, u16), String> {
        let tree = crate::lua::ui_ops::build_layout_tree(self.app, node, &mut Vec::new())?;
        Ok(self.app.ui.measure_layout(&tree, cap))
    }

    pub(crate) fn layout_leaves(
        &mut self,
        node: &crate::lua::api::overlay_layout::LayoutNode,
    ) -> Result<Vec<crate::lua::paint::LeafKind>, String> {
        use crate::lua::api::overlay_layout::LayoutNode;
        use crate::lua::paint::LeafKind;
        let mut leaves = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for node in node.nodes() {
            match node {
                LayoutNode::Leaf { raw_id, .. } => {
                    let leaf = self.app.resolve_leaf_id(*raw_id).ok_or_else(|| {
                        format!("layout leaf references missing window/paint id {raw_id}")
                    })?;
                    if seen.insert(*raw_id) {
                        leaves.push(leaf);
                    }
                }
                LayoutNode::DialogStage { id } => {
                    let modal = self
                        .app
                        .ui
                        .docked_surface(*id)
                        .ok_or_else(|| format!("layout references missing docked dialog {}", id.0))?
                        .modal();
                    if let Some(windows) = self.app.ui.modal_leaves(modal) {
                        leaves.extend(
                            windows
                                .iter()
                                .copied()
                                .filter(|win| seen.insert(win.0))
                                .map(LeafKind::Window),
                        );
                    }
                }
                LayoutNode::Slot(..)
                | LayoutNode::Frame { .. }
                | LayoutNode::Split { .. }
                | LayoutNode::Container { .. } => {}
            }
        }
        Ok(leaves)
    }

    pub(crate) fn open_decoration(
        &mut self,
        owner: crate::smelt_edit::WinId,
        options: mlua::Table,
    ) -> mlua::Result<crate::smelt_edit::DecorationId> {
        crate::lua::ui_ops::open_decoration(self.app, owner, options)
    }

    pub(crate) fn declare_leaf_kind(
        &mut self,
        window: crate::smelt_edit::WinId,
        kind: Option<crate::lua::ui_ops::LeafKind>,
        created: bool,
    ) {
        crate::lua::ui_ops::declare_leaf_kind(self.app, window, kind, created);
    }

    pub(crate) fn set_input_text(&mut self, window: crate::smelt_edit::WinId, text: &str) {
        let normalized = crate::line_input::normalize_single_line(text);
        let Some(buffer_id) = self.app.ui.win(window).map(|window| window.buf) else {
            return;
        };
        let placeholder = self.app.prompt.placeholder_text(window).map(str::to_string);
        if let Some(buffer) = self.app.ui.buf_mut(buffer_id) {
            buffer.set_lines(0, buffer.line_count(), vec![normalized.clone()]);
            if normalized.is_empty() {
                if let Some(placeholder) = placeholder {
                    crate::content::prompt_buf::set_placeholder_extmark(buffer, Some(placeholder));
                }
            } else {
                crate::content::prompt_buf::set_placeholder_extmark(buffer, Some(String::new()));
            }
        }
        if let Some(window) = self.app.ui.win_mut(window) {
            window.set_cursor_byte_single_line(&normalized, normalized.len());
            window.clear_selection_anchor();
        }
    }

    /// Run native keymap action `call` as if its key was pressed.
    pub(crate) fn run_native_action(&mut self, call: crate::app::lua_bridge::NativeCall) {
        self.app.run_native_action_now(call);
    }

    pub(crate) fn set_cursor_row(&mut self, window: crate::smelt_edit::WinId, row: u64) {
        crate::lua::ui_ops::set_cursor_row(self.app, window, row);
    }

    pub(crate) fn submit_row(&mut self, window: crate::smelt_edit::WinId) {
        crate::lua::ui_ops::submit_row(self.app, window);
    }

    pub(crate) fn cursor_row(&mut self, window: crate::smelt_edit::WinId) -> Option<u64> {
        crate::lua::ui_ops::cursor_row(self.app, window)
    }

    pub(crate) fn visual_rows(&mut self, window: crate::smelt_edit::WinId) -> Option<(u64, u64)> {
        crate::lua::ui_ops::visual_rows(self.app, window)
    }

    pub(crate) fn move_cursor(&mut self, window: crate::smelt_edit::WinId, delta: isize) {
        crate::lua::ui_ops::move_cursor(self.app, window, delta);
    }

    pub(crate) fn reveal_position(
        &mut self,
        window: crate::smelt_edit::WinId,
        row: u64,
        top_padding: u64,
        bottom_padding: u64,
        cursor: bool,
    ) {
        let transcript_scroll_intent = (window == crate::app::TRANSCRIPT_WIN)
            .then_some(crate::app::reveal::RevealScrollIntent::Position);
        self.app.reveal_position(
            window,
            crate::smelt_edit::DocPosition { row, byte_col: 0 },
            crate::app::reveal::RevealOptions {
                top_padding,
                bottom_padding,
                cursor,
                transcript_scroll_intent,
            },
        );
    }

    pub(crate) fn jump_window(
        &mut self,
        window: crate::smelt_edit::WinId,
        jump: crate::smelt_edit::JumpMove,
    ) -> bool {
        self.app.jump_viewer(window, jump)
    }

    pub(crate) fn record_window_jump(&mut self, window: crate::smelt_edit::WinId) {
        self.app.record_viewer_jump(window);
    }

    pub(crate) fn set_window_keymap(
        &mut self,
        window: crate::smelt_edit::WinId,
        key: crate::smelt_edit::KeyBind,
        callback: crate::smelt_edit::Callback,
    ) {
        let previous = self.app.ui.win_set_keymap(window, key, callback);
        crate::lua::drop_displaced_lua_handle(self.app, previous);
    }

    pub(crate) fn clear_window_keymap(
        &mut self,
        window: crate::smelt_edit::WinId,
        key: crate::smelt_edit::KeyBind,
        callback_id: u64,
    ) -> bool {
        let previous = self.app.ui.win_clear_keymap(window, key, callback_id);
        let removed = previous.is_some();
        crate::lua::drop_displaced_lua_handle(self.app, previous);
        removed
    }

    /// Set `window`'s placeholder text, or clear it with `None`.
    pub(crate) fn set_placeholder(
        &mut self,
        window: crate::smelt_edit::WinId,
        placeholder: Option<String>,
    ) {
        match placeholder {
            Some(text) => self.app.set_placeholder(window, text),
            None => self.app.clear_placeholder(window),
        }
    }

    pub(crate) fn register_window_event(
        &mut self,
        window: crate::smelt_edit::WinId,
        event: crate::smelt_edit::WinEvent,
        callback: crate::smelt_edit::Callback,
    ) {
        self.app.ui.win_on_event(window, event, callback);
    }

    pub(crate) fn clear_window_event(
        &mut self,
        window: crate::smelt_edit::WinId,
        event: crate::smelt_edit::WinEvent,
        callback_id: u64,
    ) -> bool {
        let previous = self
            .app
            .ui
            .win_clear_event_by_id(window, event, callback_id);
        let removed = previous.is_some();
        crate::lua::drop_displaced_lua_handle(self.app, previous);
        removed
    }

    pub(crate) fn register_paint_event(
        &mut self,
        paint: crate::smelt_edit::layout::PaintId,
        event: crate::smelt_edit::WinEvent,
        callback: crate::smelt_edit::Callback,
    ) {
        self.app.ui.leaf_on_event(paint, event, callback);
    }

    pub(crate) fn clear_paint_event(
        &mut self,
        paint: crate::smelt_edit::layout::PaintId,
        event: crate::smelt_edit::WinEvent,
        callback_id: u64,
    ) -> bool {
        let previous = self
            .app
            .ui
            .leaf_clear_event_by_id(paint, event, callback_id);
        let removed = previous.is_some();
        crate::lua::drop_displaced_lua_handle(self.app, previous);
        removed
    }

    /// Repaint after `after`, or on the next frame. `false` for a removed paint.
    pub(crate) fn invalidate_paint(
        &mut self,
        paint: crate::smelt_edit::layout::PaintId,
        after: Option<std::time::Duration>,
    ) -> bool {
        use crate::app::render_loop::FrameUrgency;

        let known = self.app.paint_registry.contains(paint);
        if known {
            let now = self.app.core.clock.instant_now();
            let urgency = after.map_or(FrameUrgency::Urgent, |after| {
                FrameUrgency::Animation(now + after)
            });
            // Frame paints draw over the composed screen, so they only
            // present again. A leaf paints while the screen composes.
            if self.app.paint_registry.leaf(paint).is_some() {
                self.app.frame_scheduler.request(urgency);
            } else {
                self.app.frame_scheduler.request_present(urgency);
            }
        }
        known
    }

    pub(crate) fn remove_paint(&mut self, paint: crate::smelt_edit::layout::PaintId) -> bool {
        self.app.remove_paint(paint)
    }

    pub(crate) fn register_paint(
        &mut self,
        callback_id: u64,
        name: Option<String>,
        options: crate::lua::paint::PaintOptions,
    ) -> crate::smelt_edit::layout::PaintId {
        let (paint_id, previous) = self.app.paint_registry.register(callback_id, name, options);
        self.app.request_urgent_render();
        let stale = self.app.ui.leaf_clear_callbacks(paint_id);
        self.app.release_lua_callbacks(stale);
        self.app
            .release_lua_callbacks(previous.iter().flat_map(|slot| slot.callbacks()));
        paint_id
    }

    pub(crate) fn dialog_height(&self, size: (u16, u16), fit_cap: u16) -> Option<u16> {
        let id = self.app.active_docked_dialog()?;
        self.app.ui.docked_surface_height(id, size, fit_cap)
    }

    pub(crate) fn close_docked_dialog(&mut self, dialog: crate::smelt_edit::ContainerId) {
        self.app.close_docked_dialog(dialog);
    }

    /// Close every modal, docked dialogs and modal overlays alike.
    pub(crate) fn close_modals(&mut self) {
        while self.app.close_active_modal() {}
    }

    /// Whether the user is free for a dialog of the agent, which then opens
    /// next.
    pub(crate) fn claim_agent_dialog(&mut self) -> bool {
        let free = self.app.overlays.deferred_dialog().is_none() && self.app.can_focus_question();
        if free {
            self.app.guard_dialog_keys();
        }
        free
    }

    /// Hold `open` until the user is free for a dialog of the agent.
    pub(crate) fn queue_agent_dialog(&mut self, open: mlua::Function) -> u64 {
        self.app.overlays.deferred_dialogs_mut().push_lua(open)
    }

    pub(crate) fn cancel_agent_dialog(&mut self, id: u64) {
        self.app.overlays.deferred_dialogs_mut().cancel_lua(id);
    }

    pub(crate) fn toggle_docked_dialog_expanded(&mut self, dialog: crate::smelt_edit::ContainerId) {
        self.app.toggle_docked_dialog_expanded(dialog);
    }

    pub(crate) fn open_docked_dialog(
        &mut self,
        layout: crate::lua::api::overlay_layout::LayoutNode,
        height: crate::smelt_edit::Constraint,
        min_height: Option<crate::smelt_edit::Constraint>,
        max_height: Option<crate::smelt_edit::Constraint>,
        blocks_agent: bool,
        resizable: bool,
    ) -> Result<(crate::smelt_edit::ContainerId, crate::smelt_edit::ModalId), String> {
        self.app.open_docked_dialog(
            layout,
            height,
            min_height,
            max_height,
            blocks_agent,
            resizable,
        )
    }

    pub(crate) fn close_overlay(&mut self, overlay: crate::smelt_edit::OverlayId) {
        self.app.close_overlay(overlay);
    }

    pub(crate) fn open_overlay(
        &mut self,
        options: smelt_core::lua::options::LuaOptions,
        layout: &crate::lua::api::overlay_layout::LayoutNode,
    ) -> mlua::Result<crate::smelt_edit::OverlayId> {
        crate::lua::ui_ops::open_overlay(self.app, options, layout)
    }

    pub(crate) fn set_overlay_layout(
        &mut self,
        overlay: crate::smelt_edit::OverlayId,
        layout: &crate::lua::api::overlay_layout::LayoutNode,
    ) -> Result<bool, String> {
        crate::lua::ui_ops::set_overlay_layout(self.app, overlay, layout)
    }

    pub(crate) fn keymap_chain(&self) -> crate::app::lua_bridge::KeymapChain {
        self.app.keymap_chain()
    }

    /// Put `owner` in keymap scope `name`, whose actions are Lua callbacks.
    pub(crate) fn set_scope(
        &mut self,
        owner: crate::smelt_edit::ScopeOwner,
        name: String,
        actions: std::collections::HashMap<String, u64>,
    ) {
        let actions = actions
            .into_iter()
            .map(|(action, id)| (action, crate::smelt_edit::LuaHandle(id)))
            .collect();
        let displaced = self.app.ui.set_scope(owner, name, actions);
        self.app.release_lua_callbacks(displaced);
    }

    pub(crate) fn window_scroll_snapshot(
        &self,
        window_id: crate::smelt_edit::WinId,
    ) -> Option<crate::app::transcript_scroll::WindowScrollSnapshot> {
        self.app.window_scroll_snapshot(window_id)
    }

    pub(crate) fn scroll_window(
        &mut self,
        window: crate::smelt_edit::WinId,
        command: crate::app::transcript_scroll::WindowScrollCommand,
    ) {
        self.app.scroll_window(window, command);
        crate::lua::ui_ops::acknowledge_view(self.app, window);
    }

    pub(crate) fn command_mode(&self) -> bool {
        self.app
            .ui
            .focused_window()
            .is_some_and(|win| win.plain_keys_are_commands() && !win.vim_has_pending_input())
    }

    pub(crate) fn search_active(&self) -> bool {
        self.app
            .ui
            .focus()
            .is_some_and(|win| self.app.search_active(win))
    }

    pub(crate) fn repeat_search(&mut self, reverse: bool) -> bool {
        self.app
            .ui
            .focus()
            .is_some_and(|win| self.app.repeat_search(win, reverse))
    }

    pub(crate) fn search_word(&mut self, backward: bool) -> bool {
        use crate::app::search::SearchDirection;
        let direction = if backward {
            SearchDirection::Backward
        } else {
            SearchDirection::Forward
        };
        self.app
            .ui
            .focus()
            .is_some_and(|win| self.app.search_word_under_cursor(win, direction))
    }

    pub(crate) fn start_search_preview(&mut self, backward: bool) -> Option<u64> {
        self.app.start_search_preview(backward)
    }

    pub(crate) fn preview_search(&mut self, id: u64, query: String) -> bool {
        let Some((target, direction)) = self.app.search_preview_target(id) else {
            return false;
        };
        self.app.update_live_search(target, direction, query);
        true
    }

    pub(crate) fn finish_search_preview(&mut self, id: u64, query: Option<String>) -> bool {
        let Some((target, direction)) = self.app.search_preview_target(id) else {
            return false;
        };
        if let Some(query) = query {
            self.app.confirm_live_search(target, direction, query);
        } else {
            self.app.cancel_live_search(true);
        }
        true
    }

    pub(crate) fn clear_search(&mut self) {
        self.app.clear_search();
    }

    pub(crate) fn move_transcript_block(
        &mut self,
        motion: crate::smelt_edit::BlockMotion,
        count: usize,
    ) -> bool {
        self.app.move_transcript_block(motion, count)
    }
}

impl smelt_core::host::LuaSession for SessionLuaHost<'_> {
    fn session_id(&self) -> String {
        self.app.conversation.session().id.clone()
    }

    fn status(&self) -> smelt_core::host::SessionStatus {
        let app = &*self.app;
        smelt_core::host::SessionStatus {
            mode_pending: app.mode_pending(),
            reasoning_pending: app.reasoning_effort_pending(),
            context_recalculating: app.working.is_compacting()
                || app.busy_stack.context_recalculating(),
            ..smelt_core::host::SessionStatus::read(&app.core, app.conversation.session())
        }
    }

    fn model_messages(&self) -> Result<Vec<protocol::Message>, String> {
        self.app.model_history_messages()
    }

    fn install_checkpoint(
        &mut self,
        kind: String,
        summary: String,
        first_live_message_index: usize,
        tokens_before: Option<u32>,
    ) -> bool {
        self.app
            .install_context_checkpoint(kind, summary, first_live_message_index, tokens_before)
    }

    fn engine_state(&self) -> smelt_core::host::EngineState {
        let conversation = &self.app.conversation;
        smelt_harness::session_host::SessionFrontend::runtime(&*self.app)
            .turns
            .engine_state(
                self.app.turn_lifecycle_is_active(),
                conversation.turn_command().name.clone(),
            )
    }

    fn turn_epoch(&self) -> String {
        smelt_harness::session_host::SessionFrontend::runtime(&*self.app)
            .turns
            .epoch()
    }

    fn ask(
        &mut self,
        system: Option<String>,
        request: smelt_core::lua::ask::AskRequest,
    ) -> Result<(), String> {
        smelt_harness::session_host::ask::send(&mut *self.app, system, request)
    }

    fn begin_context_recalculation(
        &mut self,
        label: String,
    ) -> Box<dyn smelt_core::host::ContextWork> {
        Box::new(self.app.begin_context_recalculation(label))
    }

    fn set_compaction_preview(&mut self, summary: Option<String>) {
        match summary {
            Some(summary) => self.app.update_compaction_preview(summary),
            None => self.app.clear_compaction_preview(),
        }
    }
}

pub(crate) struct SessionLuaHost<'a> {
    app: &'a mut TuiApp,
}

impl SessionLuaHost<'_> {
    pub(crate) fn set_session_title(
        &mut self,
        title: String,
        slug: String,
        history_len: Option<usize>,
    ) {
        self.app.set_session_title(title, slug, history_len);
    }

    pub(crate) fn worktree_paths(&self) -> (std::path::PathBuf, std::path::PathBuf) {
        (
            self.app.workspace.cwd_path().to_owned(),
            std::path::PathBuf::from(&self.app.core.config.settings.worktree_root),
        )
    }

    pub(crate) fn projects(&self) -> &smelt_core::projects::Projects {
        &self.app.core.projects
    }

    pub(crate) fn permissions(&self) -> &smelt_core::permissions::Permissions {
        &self.app.core.permissions
    }

    pub(crate) fn update_workspace(
        &mut self,
        change: smelt_core::projects::WorkspaceChange,
        path: &std::path::Path,
    ) -> Result<(), String> {
        self.app.update_workspace(change, path)
    }

    pub(crate) fn change_cwd(&mut self, path: std::path::PathBuf) -> Result<String, String> {
        self.app.change_cwd(path)
    }

    pub(crate) fn enqueue_delivery(
        &mut self,
        note: protocol::HistoryNote,
    ) -> Result<(), &'static str> {
        self.app.enqueue_delivery(note)
    }

    pub(crate) fn set_context_note(&mut self, name: String, text: Option<String>) {
        self.app.set_context_note(name, text);
    }

    pub(crate) fn context_breakdown(&self) -> Result<serde_json::Value, String> {
        let app = &*self.app;
        let model = app.core.config.active_model();
        let native = model.is_some_and(|m| smelt_llm::BackendKind::is_agent(&m.provider_type));
        let tools_enabled = model.is_none_or(|m| m.config.tool_calling());
        let mut sections = Vec::new();
        let mut accounted = 0usize;
        let mut add = |kind: &str, name: &str, text: &str| {
            if !text.is_empty() {
                accounted += text.len();
                sections
                    .push(serde_json::json!({ "kind": kind, "name": name, "bytes": text.len() }));
            }
        };
        if let Some(prompt) = &app.core.prompt_inputs.system_prompt_override {
            if !native {
                add("system", "System prompt override", prompt);
            }
        } else if !native {
            let base = engine::build_system_prompt(
                engine::SystemPromptBehavior::Interactive,
                engine::SystemPromptCapabilities::from_tool_calling(tools_enabled),
                None,
                None,
            );
            add("system", "Base system prompt", &base);
        }
        if native || app.core.prompt_inputs.system_prompt_override.is_none() {
            let skills = (
                "skills",
                "Skill catalog",
                if native {
                    app.core
                        .skills
                        .as_ref()
                        .and_then(|skills| skills.native_prompt_section())
                } else {
                    app.core.prompt_inputs.skill_section.as_deref()
                },
            );
            let instructions = (
                "instructions",
                "AGENTS.md instructions",
                app.core.prompt_inputs.instructions_text(),
            );
            let extras = if native {
                [instructions, skills]
            } else {
                [skills, instructions]
            };
            for (kind, name, text) in extras {
                if let Some(text) = text.filter(|text| !text.trim().is_empty()) {
                    add(kind, name, if native { text } else { text.trim() });
                }
            }
        }
        for (i, fragment) in app.lua.system_prompt_fragments().iter().enumerate() {
            if !native || !fragment.trim().is_empty() {
                add("plugins", &format!("Plugin guidance {}", i + 1), fragment);
            }
        }
        let system_bytes = app.assemble_system_prompt().len();
        if system_bytes > accounted {
            let separators = serde_json::json!({
                "kind": "system",
                "name": if native { "Native host guidance and separators" } else { "Prompt separators" },
                "bytes": system_bytes - accounted,
            });
            if native {
                sections.insert(0, separators);
            } else {
                sections.push(separators);
            }
        }
        let plugin_tools = if tools_enabled {
            app.lua
                .tool_defs(smelt_core::lua::ToolVisibility::Interactive)
        } else {
            Vec::new()
        };
        let mut tools: Vec<_> = plugin_tools
            .iter()
            .filter(|tool| {
                tool.modes
                    .as_ref()
                    .is_none_or(|modes| modes.contains(&app.core.config.mode))
            })
            .map(|tool| {
                smelt_llm::ToolDefinition::new(smelt_llm::FunctionSchema {
                    name: tool.name.clone(),
                    description: tool.description.clone(),
                    parameters: tool.parameters.clone(),
                })
            })
            .collect();
        if tools_enabled {
            if let Some(mcp) = &app.core.mcp {
                for tool in mcp.tool_defs() {
                    let name = tool.qualified_name();
                    let overridden = plugin_tools
                        .iter()
                        .any(|p| p.override_core && p.name == name);
                    if !overridden {
                        tools.push(smelt_llm::ToolDefinition::new(smelt_llm::FunctionSchema {
                            name,
                            description: tool.description,
                            parameters: tool.input_schema,
                        }));
                    }
                }
            }
        }
        // Count array brackets and commas without serializing the schemas again.
        let mut tool_bytes = 2 + tools.len().saturating_sub(1);
        let tool_rows: Vec<_> = tools
            .iter()
            .map(|tool| {
                let bytes = smelt_kernel::serialized_json_len(tool);
                tool_bytes += bytes;
                serde_json::json!({ "name": tool.function.name, "bytes": bytes })
            })
            .collect();
        let messages = app.model_history_messages()?;
        let history_bytes = smelt_kernel::serialized_json_len(&messages);
        Ok(serde_json::json!({
            "sections": sections,
            "system_bytes": system_bytes,
            "tools": tool_rows,
            "tool_bytes": tool_bytes,
            "history_bytes": history_bytes,
            "message_count": messages.len(),
            "native": native,
        }))
    }

    pub(crate) fn set_fast_mode(&mut self, enabled: bool) {
        self.app.set_fast_mode(enabled);
    }

    /// Whether the active model supports fast mode, and whether it is on.
    pub(crate) fn fast_mode(&self) -> (bool, bool) {
        (self.app.fast_mode_supported(), self.app.fast_mode_active())
    }

    pub(crate) fn session_resume_argv(&self) -> Option<Vec<String>> {
        self.app.conversation.resume_argv()
    }

    pub(crate) fn session_info(&mut self) -> Result<SessionInfoSnapshot, String> {
        let has_live_session = self.app.conversation.has_live_session();
        let turn_count = self.app.conversation.history_navigation().user_turn_count();
        let navigation = self.app.conversation.history_navigation();
        let session = self.app.conversation.session();
        let history_count = self.app.session_history_len();
        let message_count = if has_live_session {
            history_count
        } else {
            navigation.materialized_message_count(history_count)
        };
        Ok(SessionInfoSnapshot {
            id: session.id.clone(),
            artifact_dir: self.app.current_artifact_dir(),
            ephemeral: self.app.ephemeral(),
            title: session.title.clone(),
            slug: session.slug.clone(),
            first_user_message: session.first_user_message.clone(),
            parent_id: session.parent_id.clone(),
            created_at_ms: session.created_at_ms,
            updated_at_ms: session.updated_at_ms,
            session_cwd: session.cwd.clone(),
            history_count,
            message_count,
            message_count_approximate: has_live_session,
            turn_count,
            usage: session.session_usage.clone(),
            managed_worktree: self.app.core.projects.active().managed_worktree,
            project: self.app.core.projects.active().project_name.clone(),
            branch: self.app.core.projects.active().branch.clone(),
            worktree: self
                .app
                .core
                .projects
                .active()
                .worktree_name
                .clone()
                .unwrap_or_default(),
            worktree_path: self.app.worktree_display_path(),
        })
    }

    pub(crate) fn session_history_len(&self) -> usize {
        self.app.session_history_len()
    }

    pub(crate) fn session_history_range_read(
        &self,
        range: std::ops::Range<usize>,
    ) -> smelt_session::live::HistoryRead {
        self.app.conversation.history_range_read(range)
    }

    pub(crate) fn session_history_tail_read(
        &self,
        max_items: usize,
        max_bytes: Option<usize>,
    ) -> Result<smelt_session::live::HistoryRead, String> {
        self.app
            .conversation
            .open()
            .document()
            .history_tail_read(max_items, max_bytes)
    }

    pub(crate) fn rewind_page_request(
        &self,
        before: Option<usize>,
    ) -> crate::app::history::RewindPageRequest {
        self.app.rewind_page_request(before)
    }

    pub(crate) fn rewind_to_history(&mut self, history_idx: usize, restore_vim_insert: bool) {
        self.app
            .rewind_to_history_index(Some(history_idx), restore_vim_insert);
    }

    pub(crate) fn rewind_active_user_turn_if_no_output(
        &mut self,
        restore_vim_insert: bool,
    ) -> bool {
        self.app
            .rewind_active_user_turn_if_no_output(restore_vim_insert)
    }

    pub(crate) fn retry_blocked_persistence(&mut self) -> bool {
        self.app.retry_blocked_persistence()
    }

    pub(crate) fn request_session_load(&mut self, id: &str) {
        self.app.request_session_load(id);
    }

    pub(crate) fn load_session_by_id_now(&mut self, id: &str) {
        self.app.load_session_by_id(id);
    }

    pub(crate) fn clear_session_preview(&mut self, window: crate::smelt_edit::WinId) {
        self.app.clear_session_preview(window);
    }

    pub(crate) fn render_session_preview(
        &mut self,
        request: crate::app::session_preview::SessionPreviewRender,
    ) -> crate::app::session_preview::SessionPreviewRenderOutcome {
        self.app.render_session_preview(request)
    }

    pub(crate) fn session_conversation_text(&self, id: &str) -> Option<String> {
        self.app
            .conversation
            .open()
            .sessions()
            .load_conversation_text(id)
            .ok()
    }

    pub(crate) fn session_storage(&self) -> smelt_session::SessionStorage {
        self.app.conversation.open().sessions().clone()
    }

    pub(crate) fn delete_session(&self, id: &str) -> Result<(), String> {
        let target = self
            .app
            .conversation
            .open()
            .sessions()
            .resolve_prefix(id)
            .map_err(|error| error.to_string())?;
        if target.as_str() == self.app.conversation.session().id {
            return Err("cannot delete the active session".to_owned());
        }
        self.app
            .conversation
            .open()
            .sessions()
            .delete(target.as_str())
            .map_err(|error| error.to_string())
    }

    pub(crate) fn continue_with_archived_history(&mut self, goal: String) -> Result<(), String> {
        self.app.continue_with_archived_history(goal)
    }

    pub(crate) fn fork_session(&mut self) {
        self.app.fork_session();
    }

    pub(crate) fn fork_session_aside(
        &mut self,
        messages: Vec<protocol::Message>,
        title: Option<String>,
        done: impl FnOnce(Result<String, String>) + Send + 'static,
    ) -> Result<(), String> {
        self.app.fork_session_aside(messages, title, done)
    }

    pub(crate) fn reset_session(&mut self) {
        self.app.reset_session();
    }
}

fn drain_deferred_lua_operations(app: &mut TuiApp) {
    let operations =
        DEFERRED_LUA_OPERATIONS.with(|operations| std::mem::take(&mut *operations.borrow_mut()));
    let mut host = UiLuaHost { app };
    for operation in operations {
        match operation {
            DeferredLuaOperation::WindowKeymap {
                window,
                key,
                callback_id,
            } => {
                host.clear_window_keymap(window, key, callback_id);
            }
            DeferredLuaOperation::WindowEvent {
                window,
                event,
                callback_id,
            } => {
                host.clear_window_event(window, event, callback_id);
            }
            DeferredLuaOperation::PaintEvent {
                paint,
                event,
                callback_id,
            } => {
                host.clear_paint_event(paint, event, callback_id);
            }
        }
    }
}

scoped_thread_local!(static mut TUI_APP: for<'a> &'a mut TuiApp);

struct TuiCoreBridge;

struct DeferredLuaDrain;

impl Drop for DeferredLuaDrain {
    fn drop(&mut self) {
        TUI_APP.with(drain_deferred_lua_operations);
        TUI_APP.with(crate::app::host_dispatch::drain_deferred_host_replies);
    }
}

impl smelt_core::host::LuaHost for TuiCoreBridge {
    fn with_core(&mut self, callback: &mut dyn FnMut(&mut smelt_core::Core)) {
        if TUI_APP.is_set() {
            TUI_APP.with(|app| callback(&mut app.core));
        }
    }

    fn with_session(
        &mut self,
        callback: &mut dyn FnMut(&mut dyn smelt_core::host::LuaSession),
    ) -> bool {
        try_with_session_host(|host| callback(host)).is_some()
    }

    fn show_notice(&mut self, notice: smelt_core::messages::Notice) {
        if TUI_APP.is_set() {
            TUI_APP.with(|app| app.show_notice(notice));
        }
    }
}

#[cfg(any(test, feature = "harness"))]
fn harness_async_runtime() -> &'static tokio::runtime::Handle {
    static HANDLE: std::sync::OnceLock<tokio::runtime::Handle> = std::sync::OnceLock::new();
    HANDLE.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("smelt-harness-async".into())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("build harness async runtime");
                tx.send(runtime.handle().clone())
                    .expect("publish harness async runtime");
                runtime.block_on(std::future::pending::<()>());
            })
            .expect("start harness async runtime");
        rx.recv().expect("receive harness async runtime")
    })
}

/// Lend `app` to Lua for the dynamic extent of one Lua entry.
pub(crate) fn scope_app<R>(app: &mut TuiApp, body: impl FnOnce() -> R) -> R {
    #[cfg(any(test, feature = "harness"))]
    let _runtime = tokio::runtime::Handle::try_current()
        .is_err()
        .then(|| harness_async_runtime().enter());
    TUI_APP.set(app, || {
        let mut core = TuiCoreBridge;
        smelt_core::host::scope_host(&mut core, || {
            let drain = DeferredLuaDrain;
            let output = body();
            drop(drain);
            output
        })
    })
}

pub(crate) fn ui_host_available() -> bool {
    TUI_APP.is_set()
}

// Declarations and userdata methods can run without a scoped app. Check here,
// at the borrow, rather than assuming a Lua registration gate ran first.
fn try_with_scoped_app<R>(callback: impl FnOnce(&mut TuiApp) -> R) -> Option<R> {
    TUI_APP.is_set().then(|| {
        TUI_APP.with(|app| {
            drain_deferred_lua_operations(app);
            callback(app)
        })
    })
}

fn missing_ui_host() -> mlua::Error {
    mlua::Error::runtime("operation requires an active terminal UI")
}

pub(crate) fn with_runtime_host<R>(
    callback: impl FnOnce(&mut RuntimeLuaHost<'_>) -> R,
) -> mlua::Result<R> {
    try_with_runtime_host(callback).ok_or_else(missing_ui_host)
}

pub(crate) fn try_with_runtime_host<R>(
    callback: impl FnOnce(&mut RuntimeLuaHost<'_>) -> R,
) -> Option<R> {
    try_with_scoped_app(|app| callback(&mut RuntimeLuaHost { app }))
}

pub(crate) fn with_conversation_host<R>(
    callback: impl FnOnce(&mut ConversationLuaHost<'_>) -> R,
) -> mlua::Result<R> {
    try_with_conversation_host(callback).ok_or_else(missing_ui_host)
}

/// The prompt text Lua last read, and the edit it is from.
struct PromptText {
    edit: (crate::smelt_edit::BufId, u64),
    text: mlua::RegistryKey,
}

pub(crate) fn try_with_conversation_host<R>(
    callback: impl FnOnce(&mut ConversationLuaHost<'_>) -> R,
) -> Option<R> {
    try_with_scoped_app(|app| callback(&mut ConversationLuaHost { app }))
}

pub(crate) fn with_agent_host<R>(
    callback: impl FnOnce(&mut AgentLuaHost<'_>) -> R,
) -> mlua::Result<R> {
    try_with_agent_host(callback).ok_or_else(missing_ui_host)
}

pub(crate) fn try_with_agent_host<R>(
    callback: impl FnOnce(&mut AgentLuaHost<'_>) -> R,
) -> Option<R> {
    try_with_scoped_app(|app| callback(&mut AgentLuaHost { app }))
}

pub(crate) fn with_platform_host<R>(
    callback: impl FnOnce(&mut PlatformLuaHost<'_>) -> R,
) -> mlua::Result<R> {
    try_with_platform_host(callback).ok_or_else(missing_ui_host)
}

pub(crate) fn try_with_platform_host<R>(
    callback: impl FnOnce(&mut PlatformLuaHost<'_>) -> R,
) -> Option<R> {
    try_with_scoped_app(|app| callback(&mut PlatformLuaHost { app }))
}

pub(crate) fn with_ui_host<R>(callback: impl FnOnce(&mut UiLuaHost<'_>) -> R) -> mlua::Result<R> {
    try_with_ui_host(callback).ok_or_else(missing_ui_host)
}

pub(crate) fn try_with_ui_host<R>(callback: impl FnOnce(&mut UiLuaHost<'_>) -> R) -> Option<R> {
    try_with_scoped_app(|app| callback(&mut UiLuaHost { app }))
}

pub(crate) fn with_session_host<R>(
    callback: impl FnOnce(&mut SessionLuaHost<'_>) -> R,
) -> mlua::Result<R> {
    try_with_session_host(callback).ok_or_else(missing_ui_host)
}

pub(crate) fn try_with_session_host<R>(
    callback: impl FnOnce(&mut SessionLuaHost<'_>) -> R,
) -> Option<R> {
    try_with_scoped_app(|app| callback(&mut SessionLuaHost { app }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use smelt_core::host::LuaSession as _;

    #[test]
    fn nested_scope_restores_the_outer_app() {
        let mut outer = crate::app::test_harness::TestApp::builder().build();
        let mut nested = crate::app::test_harness::TestApp::builder().build();
        outer
            .tui
            .conversation
            .set_session_id_for_harness("outer".into());
        outer.tui.core.config.settings.fast_mode = false;
        nested
            .tui
            .conversation
            .set_session_id_for_harness("nested".into());
        nested.tui.core.config.settings.fast_mode = true;

        scope_app(&mut outer.tui, || {
            assert_eq!(
                with_session_host(|host| host.session_id()).unwrap(),
                "outer"
            );
            scope_app(&mut nested.tui, || {
                assert_eq!(
                    with_session_host(|host| host.session_id()).unwrap(),
                    "nested"
                );
                assert!(
                    smelt_core::host::with_core(|core| core.config.settings.fast_mode).unwrap()
                );
            });
            assert_eq!(
                with_session_host(|host| host.session_id()).unwrap(),
                "outer"
            );
            assert!(!smelt_core::host::with_core(|core| core.config.settings.fast_mode).unwrap());
        });
        assert!(try_with_session_host(|_| ()).is_none());
    }

    #[test]
    fn capability_borrow_cannot_alias_itself() {
        let mut app = crate::app::test_harness::TestApp::builder().build();

        scope_app(&mut app.tui, || {
            with_session_host(|host| {
                assert!(!host.session_id().is_empty());
                assert!(try_with_session_host(|_| ()).is_none());
                assert!(smelt_core::host::try_with_core(|_| ()).is_none());
            })
            .unwrap();
            assert!(try_with_session_host(|host| host.session_id()).is_some());
        });
    }
}
