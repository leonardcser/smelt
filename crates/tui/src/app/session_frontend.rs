//! The TUI as the frontend a conversation runs from.

use protocol::ToolOutcome;
use smelt_core::lua::{ToolInvocationContext, ToolVisibility};
use smelt_core::session::OpenSession;
use smelt_core::session_host::requests::{RequestDecision, RequestHooks, TurnRun};
use smelt_core::session_host::SessionFrontend;

use super::transcript::TranscriptDocument;
use super::TuiApp;

impl SessionFrontend for TuiApp {
    type Records = TranscriptDocument;

    fn core(&mut self) -> &mut smelt_core::Core {
        &mut self.core
    }

    fn open_session(&self) -> &OpenSession<TranscriptDocument> {
        self.conversation.open()
    }

    fn open_session_mut(&mut self) -> &mut OpenSession<TranscriptDocument> {
        self.conversation.open_mut()
    }

    fn lua(&self) -> smelt_core::lua::runtime::LuaExecution {
        smelt_core::lua::LuaRuntime::execution(&self.lua)
    }

    /// Delivers request-hook replies itself, as every TUI Lua entry does.
    fn scope<R>(&mut self, body: impl FnOnce() -> R) -> R {
        crate::lua::scope_app(self, body)
    }

    fn tool_visibility(&self) -> ToolVisibility {
        ToolVisibility::Interactive
    }

    fn active_run(&self) -> Option<TurnRun> {
        self.active_agent_turn_id().map(|turn_id| TurnRun {
            turn_id,
            cancel_generation: self.conversation.cancel_generation(),
        })
    }

    fn request_hooks(&mut self) -> &mut RequestHooks {
        &mut self.host_work.request_hooks
    }

    fn request_hook_resolved(&mut self, decision: Option<&RequestDecision>) -> bool {
        self.settle_request_hook(decision)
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

    fn task_failed(&mut self, message: String) {
        self.notify_error(message);
    }

    fn warn(&mut self, message: String) {
        self.notify_warn(message);
    }
}
