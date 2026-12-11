//! Running a conversation, the same way under every frontend.
//!
//! The TUI, headless runs and the ACP server each own a root holding
//! [`Core`], a Lua generation and the open session. Session logic is written
//! once against [`SessionFrontend`], which that root implements. A frontend
//! supplies only what differs: how it lends itself to Lua, which tools it can
//! show, and where results go when it intercepts them.

pub mod ask;
pub mod events;
pub mod model;
pub mod permissions;
pub mod prompt;
pub mod requests;
pub mod signals;
pub mod tools;
pub mod turn;

use protocol::ToolOutcome;
use requests::{RequestDecision, RequestHooks, TurnRun};
use smelt_core::lua::runtime::LuaExecution;
use smelt_core::lua::{ToolInvocationContext, ToolVisibility};
use smelt_core::runtime::Core;
use smelt_session::{OpenSession, RecordLog};

/// The root a frontend runs a conversation from.
pub trait SessionFrontend {
    /// How the frontend keeps the session's display records.
    type Records: RecordLog;

    fn core(&mut self) -> &mut Core;

    fn open_session(&self) -> &OpenSession<Self::Records>;

    fn open_session_mut(&mut self) -> &mut OpenSession<Self::Records>;

    /// A handle to the current Lua generation, taken before lending the root.
    fn lua(&self) -> LuaExecution;

    /// Runs `body` with this root lent to Lua, so the Lua it calls can reach
    /// the frontend's APIs.
    fn scope<R>(&mut self, body: impl FnOnce() -> R) -> R;

    /// Runs `body` as [`Self::scope`] does, then delivers the request-hook
    /// replies Lua made.
    fn lend<R>(&mut self, body: impl FnOnce() -> R) -> R
    where
        Self: Sized,
    {
        let output = self.scope(body);
        requests::drain(self);
        output
    }

    /// Which tools this frontend can run.
    fn tool_visibility(&self) -> ToolVisibility;

    fn session_id(&self) -> String {
        self.open_session().session().id.clone()
    }

    fn artifact_dir(&self) -> std::path::PathBuf {
        self.open_session().artifact_dir()
    }

    /// The turn running now, if one is.
    fn active_run(&self) -> Option<TurnRun>;

    fn request_hooks(&mut self) -> &mut RequestHooks;

    /// A request hook resolved: with its decision while its turn run is
    /// still current, `None` once it went stale. Returns whether to hold the
    /// request back instead.
    fn request_hook_resolved(&mut self, _decision: Option<&RequestDecision>) -> bool {
        false
    }

    /// A Lua tool finished. Frontends that hold some results back, such as
    /// one that changes the working directory, intercept them here.
    fn tool_completed(
        &mut self,
        invocation: ToolInvocationContext,
        call_id: String,
        outcome: ToolOutcome,
    ) {
        tools::send_result(self.core(), invocation, call_id, outcome);
    }

    /// Something failed that the user should know about, such as a Lua task
    /// outside any tool result or an action the engine could not apply.
    fn error(&mut self, message: String);

    /// Something the user should know went wrong, without stopping the turn.
    fn warn(&mut self, message: String);
}
