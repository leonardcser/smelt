//! Application operations exposed through the scoped Lua capability host.

use crate::app::{NotificationOperation, TuiApp};
use smelt_transcript::transcript_model::ConfirmChoice;

impl TuiApp {
    /// Route a runtime error through Lua while lending the frontend host only
    /// for the notification callback's dynamic extent.
    pub(crate) fn record_lua_error(&mut self, message: String) {
        let lua = self.lua.execution();
        crate::lua::scope_app(self, move || lua.record_error(message));
    }

    /// Run a Lua command line through the shared dispatcher. Bare names (`"btw foo"`)
    /// are normalized to prompt-command syntax so Lua APIs keep their historical shape,
    /// while explicit `:`, `/`, and `!` prefixes keep their typed meaning.
    pub(crate) fn apply_lua_command(&mut self, line: &str) {
        let trimmed = smelt_buffer::text::trim_start_whitespace(line);
        let normalized: std::borrow::Cow<str> =
            if trimmed.starts_with('/') || trimmed.starts_with(':') || trimmed.starts_with('!') {
                std::borrow::Cow::Borrowed(line)
            } else {
                std::borrow::Cow::Owned(format!("/{trimmed}"))
            };
        let ctx = if trimmed.starts_with(':') {
            crate::commands::CommandContext::cmdline()
        } else {
            crate::commands::CommandContext::lua()
        };
        self.run_command_line(&normalized, ctx);
    }

    /// Re-read filesystem-backed inputs that feed the agent's system prompt.
    /// The caller publishes them with the rest of the project context after
    /// every part of the transaction has committed.
    #[cfg(test)]
    pub(crate) fn refresh_agent_inputs(&mut self) {
        let cwd = self.core.env.cwd();
        let outcome = self.core.prompt_inputs.refresh(&cwd);
        self.core.skills = Some(outcome.loader);
        if let Some(err) = outcome.system_prompt_read_error {
            self.notify_workspace_error_sticky(err);
        }
    }

    pub(crate) fn rewind_active_user_turn_if_no_output(
        &mut self,
        restore_vim_insert: bool,
    ) -> bool {
        if !self.prompt.queue_is_empty() {
            return false;
        }
        if let Some(input) = self.preparing_input_for_rewind() {
            self.cancel_turn_work();
            self.working
                .finish(crate::app::working::TurnOutcome::Cancelled);
            self.cancel_pending_turn_submission();
            self.restore_rewind_input(input, restore_vim_insert);
            return true;
        }
        let history_idx = match self.conversation.active() {
            Some(turn) if !turn.assistant_output_started => turn.rewind_history_idx,
            Some(_) => None,
            None => self.pending_turn_rewind_history_index(),
        };
        // A rewind ends the native session with its background work, which a
        // cancel spares.
        let Some(history_idx) =
            history_idx.filter(|_| !self.core.native_session_has_background_work())
        else {
            return false;
        };
        self.rewind_to_history_index(Some(history_idx), restore_vim_insert);
        true
    }

    fn restore_vim_insert_after_rewind(&mut self) {
        let win = self
            .ui
            .win_mut(crate::app::PROMPT_WIN)
            .expect("prompt window");
        self.prompt
            .input
            .set_vim_mode(win, crate::smelt_edit::VimMode::Insert);
    }

    /// Rewind to a user history item, or to before the first turn when the index is `None`.
    pub(crate) fn rewind_to_history_index(
        &mut self,
        history_idx: Option<usize>,
        restore_vim_insert: bool,
    ) {
        self.cancel_live_search(false);
        self.cancel_pending_rewind();
        self.abandon_turn();
        // A rewind restarts the native agent, which stops its background work.
        let native_stopped = self.core.native_background_work_count();
        self.cancel_native_session();
        self.notify_rewind_stopped(native_stopped);
        if let Some(history_idx) = history_idx {
            self.request_rewind(history_idx, restore_vim_insert);
        } else {
            self.clear_prompt_prediction();
            self.rewind_to_start();
            while self.core.engine.try_recv().is_ok() {}
            self.finish_rewind(restore_vim_insert);
        }
    }

    pub(super) fn restore_rewind_input(
        &mut self,
        input: super::rewind::RewindInput,
        restore_vim_insert: bool,
    ) {
        self.clear_prompt_prediction();
        let mut pctx = crate::input::prompt_ctx_mut(&mut self.ui);
        self.prompt
            .input
            .restore_from_rewind(&mut pctx, input.text, input.images, input.placement);
        let _ = self.queue_prompt_text_changed_if_dirty();
        while self.core.engine.try_recv().is_ok() {}
        self.finish_rewind(restore_vim_insert);
    }

    fn finish_rewind(&mut self, restore_vim_insert: bool) {
        self.conversation.runtime.turns.invalidate_callbacks();
        // Existing queued work needs explicit submission against the rewound history.
        self.conversation.runtime.turns.pause =
            (!self.prompt.queue_is_empty()).then_some(crate::app::agent::TurnPause {
                kind: Some(protocol::ModelErrorKind::Cancelled),
                retry_at_ms: None,
            });
        self.save_session();
        if restore_vim_insert {
            self.restore_vim_insert_after_rewind();
        }
    }

    /// Load a saved session by id, refresh screen, and scroll to bottom.
    pub(crate) fn load_session_by_id(&mut self, id: &str) -> bool {
        let width = self.last_width;
        let target_rows = crate::app::transcript::record_tail_target_rows(self.last_height);
        let prepared = crate::app::session_load::prepare_session_load(
            &self.core.sessions,
            id,
            width,
            target_rows,
            &|| false,
        );
        match prepared {
            Ok(prepared) => self.install_prepared_session_load(prepared),
            Err(error) => {
                self.notify_operation_error_sticky(NotificationOperation::SessionLoad, error);
                false
            }
        }
    }

    /// Resolve a Confirm dialog. Cancels the active turn when the choice requires it.
    pub(crate) fn handle_confirm_resolve(
        &mut self,
        choice: ConfirmChoice,
        message: Option<String>,
        entry: &smelt_core::confirms::ConfirmEntry,
    ) {
        let should_cancel = self.resolve_confirm((choice, message), entry);
        if should_cancel {
            self.discard_turn(crate::app::TurnEnd::Cancelled);
        }
    }

    /// Answer the open confirm dialog `handle_id`. Returns false unless that
    /// dialog can take an answer now.
    pub(crate) fn answer_confirm(
        &mut self,
        handle_id: u64,
        choice: ConfirmChoice,
        message: Option<String>,
    ) -> bool {
        let Some(owner) = self.ui.active_modal_owner() else {
            return false;
        };
        if self.overlays.approvals.get(&owner) != Some(&handle_id)
            || self.dialog_keys_guarded()
            || self.lua_candidate_loading()
        {
            return false;
        }
        if matches!(choice, ConfirmChoice::SessionPath)
            && self
                .core
                .confirms
                .get(handle_id)
                .is_none_or(|entry| entry.scope.is_none())
        {
            return false;
        }
        let Some(entry) = self.core.confirms.take(handle_id) else {
            return false;
        };
        self.core.signals.emit_dyn(
            "confirm_resolved",
            std::rc::Rc::new(smelt_core::signals::ConfirmResolved {
                handle_id,
                decision: crate::lua::api::confirm::decision_label(choice).into(),
            }),
        );
        self.handle_confirm_resolve(choice, message, &entry);
        true
    }
}
