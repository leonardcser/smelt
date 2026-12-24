//! The TUI as the frontend a conversation runs from.

use protocol::ToolOutcome;
use smelt_core::lua::{Audience, ToolInvocationContext};
use smelt_harness::session_host::operations::ExitIntent;
use smelt_harness::session_host::{act, SessionFrontend, SessionRuntime};

use super::transcript::TranscriptDocument;
use super::{EventOutcome, QueuedInput, TuiApp};

impl smelt_core::host::SessionOps for TuiApp {
    fn core(&mut self) -> &mut smelt_core::Core {
        &mut self.core
    }

    fn modes(&self) -> smelt_core::modes::Modes {
        self.lua.modes()
    }

    fn engine_state(&self) -> smelt_core::host::EngineState {
        if let Some(viewer) = self.viewer() {
            return viewer.engine_state();
        }
        self.conversation.runtime.turns.engine_state(
            self.turn_lifecycle_is_active(),
            self.conversation.command.name.clone(),
        )
    }

    fn set_model(&mut self, model: smelt_core::ActiveModel) -> Result<(), String> {
        self.apply_resolved_model(model, true);
        Ok(())
    }

    fn set_mode(&mut self, mode: protocol::AgentMode) {
        self.set_mode(mode, true);
    }

    fn set_reasoning(&mut self, effort: protocol::ReasoningEffort) -> Result<(), String> {
        self.set_reasoning_effort(effort, true)
    }

    fn fast_mode(&self) -> bool {
        self.fast_mode()
    }

    fn set_fast_mode(&mut self, enabled: bool) {
        self.set_fast_mode(enabled);
    }

    fn update_workspace(
        &mut self,
        update: smelt_core::projects::WorkspaceUpdate,
    ) -> Result<(), String> {
        self.update_workspace(update)
    }
}

impl SessionFrontend for TuiApp {
    type Records = TranscriptDocument;

    type Input = QueuedInput;

    fn cancel_turn(&mut self) {
        self.apply_event_outcome(EventOutcome::CancelAgent);
    }

    fn answer_permission(
        &mut self,
        handle: u64,
        approval: protocol::ask::Approval,
    ) -> Result<(), String> {
        self.resolve_pending_confirm(handle, approval.choice, approval.message)
            .then_some(())
            .ok_or_else(|| "permission request is no longer pending".into())
    }

    fn take_input(&mut self, input: act::Input) -> Result<(), String> {
        self.take_remote_input(input)
    }

    fn with_empty_prompt(
        &mut self,
        act: impl FnOnce(&mut Self) -> Result<(), String>,
    ) -> Result<act::Returned, String> {
        self.for_remote_user(act)
    }

    fn deliver(&mut self, note: protocol::HistoryNote) -> Result<(), String> {
        self.enqueue_delivery(note).map_err(Into::into)
    }

    fn exit(&mut self, intent: ExitIntent) -> Result<(), String> {
        self.exit_for_control(intent)
    }

    fn input_queued(&mut self) {
        self.start_next_queued_input_if_idle();
    }

    fn runs_turns(&self) -> bool {
        self.runs_session()
    }

    fn queue_command(&mut self, command: smelt_core::lua::Invocation) -> Result<(), String> {
        self.lua.shared().queue_command(command)
    }

    fn install_checkpoint(
        &mut self,
        kind: String,
        summary: String,
        first_live_message_index: usize,
        tokens_before: Option<u32>,
    ) -> bool {
        self.install_context_checkpoint(kind, summary, first_live_message_index, tokens_before)
    }

    fn begin_context_recalculation(
        &mut self,
        label: String,
    ) -> Box<dyn smelt_core::host::ContextWork> {
        Box::new(self.begin_context_recalculation(label))
    }

    fn set_compaction_preview(&mut self, summary: Option<String>) {
        match summary {
            Some(summary) => self.update_compaction_preview(summary),
            None => self.clear_compaction_preview(),
        }
    }

    fn resumes_turns(&self) -> bool {
        true
    }

    /// Input sent while compacting joins the turn that follows.
    fn turn_takes_input(&self) -> bool {
        self.turn_input_is_active()
    }

    fn status_report(&self) -> smelt_control::public_status::StatusReport {
        self.live_report()
    }

    fn session_status(&self) -> smelt_core::host::SessionStatus {
        self.session_status()
    }

    fn work(&self) -> smelt_control::Work {
        self.work()
    }

    fn runtime(&self) -> &SessionRuntime<TranscriptDocument, QueuedInput> {
        &self.conversation.runtime
    }

    fn runtime_mut(&mut self) -> &mut SessionRuntime<TranscriptDocument, QueuedInput> {
        &mut self.conversation.runtime
    }

    fn lua(&self) -> smelt_core::lua::runtime::LuaExecution {
        smelt_core::lua::LuaRuntime::execution(&self.lua)
    }

    /// Delivers request-hook replies itself, as every TUI Lua entry does.
    fn scope<R>(&mut self, body: impl FnOnce() -> R) -> R {
        crate::lua::scope_app(self, body)
    }

    fn audience(&self) -> Audience {
        Audience {
            ui: true,
            user: !self.core.config.settings.unattended,
        }
    }

    fn viewer_left(&mut self, then: smelt_control::Afterwards) -> bool {
        self.user_left(then);
        self.quit_is_pending()
    }

    fn restart(&mut self, now: bool) -> Result<(), String> {
        self.request_restart(now)
    }

    fn reload(&mut self, now: bool) -> Result<(), String> {
        self.schedule_lua_reload(now);
        Ok(())
    }

    fn completion_can_apply(&self) -> bool {
        TuiApp::completion_can_apply(self)
    }

    fn request_hook_resolved(&mut self) {
        self.settle_request_hook();
    }

    /// A tool that changes the working directory reports once the change
    /// commits.
    fn tool_completed(
        &mut self,
        invocation: ToolInvocationContext,
        call_id: String,
        outcome: ToolOutcome,
    ) {
        let cwd_change = match self.defer_tool_cwd_result(invocation, !outcome.is_error) {
            Ok(true) => {
                self.park_cwd_tool_completion(call_id, outcome);
                return;
            }
            Ok(false) => Ok(false),
            Err(error) => Err(error),
        };
        self.finish_lua_tool(invocation, call_id, outcome, cwd_change);
    }

    fn error(&mut self, message: String) {
        self.notify_error(message);
    }

    fn warn(&mut self, message: String) {
        self.notify_warn(message);
    }
}
