//! The TUI as the frontend a conversation runs from.

use protocol::ToolOutcome;
use smelt_core::lua::{ToolInvocationContext, ToolVisibility};
use smelt_harness::session_host::{SessionFrontend, SessionRuntime};

use super::transcript::TranscriptDocument;
use super::TuiApp;

impl SessionFrontend for TuiApp {
    type Records = TranscriptDocument;

    fn core(&mut self) -> &mut smelt_core::Core {
        &mut self.core
    }

    fn runtime(&self) -> &SessionRuntime<TranscriptDocument> {
        &self.conversation.runtime
    }

    fn runtime_mut(&mut self) -> &mut SessionRuntime<TranscriptDocument> {
        &mut self.conversation.runtime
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

    fn completion_can_apply(&self) -> bool {
        TuiApp::completion_can_apply(self)
    }

    fn has_queued_request(&self) -> bool {
        self.prompt.has_queued_request()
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
