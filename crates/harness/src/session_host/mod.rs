//! Running a conversation, the same way under every frontend.
//!
//! The frame-driven TUI and the channel-driven [`crate::session::Session`]
//! lend their state to the same synchronous turn driver. The host supplies
//! the Lua scope, tool visibility and how history reaches its document.

pub mod ask;
pub mod dispatch;
pub mod events;
pub mod input;
pub mod model;
pub mod pending;
pub mod permissions;
pub mod prompt;
pub mod requests;
pub mod signals;
pub mod tools;
pub mod turn;

use protocol::ToolOutcome;
use requests::{RequestHooks, TurnRun};
use smelt_core::lua::runtime::LuaExecution;
use smelt_core::lua::{ToolInvocationContext, ToolVisibility};
use smelt_core::runtime::Core;
use smelt_session::{OpenSession, RecordLog};

/// A live conversation. Its document, turn state and Lua replies move together,
/// regardless of whether a frame loop or a command loop drives it.
pub struct SessionRuntime<R: RecordLog> {
    pub open: OpenSession<R>,
    pub turns: turn::SessionTurns,
    pub request_hooks: RequestHooks,
    pub pending: pending::PendingHistory,
}

impl<R: RecordLog> SessionRuntime<R> {
    pub fn new(open: OpenSession<R>) -> Self {
        let mut turns = turn::SessionTurns::default();
        turns.restore(open.session().last_turn_id);
        Self {
            open,
            turns,
            request_hooks: RequestHooks::default(),
            pending: pending::PendingHistory::default(),
        }
    }

    /// Install a prepared conversation only after its writer is available.
    pub(crate) fn replace(&mut self, open: OpenSession<R>) {
        self.open = open;
        self.document_changed();
    }

    pub fn reset(&mut self, session: smelt_session::Session) {
        self.open.reset(session);
        self.document_changed();
    }

    pub fn install_loaded(&mut self, session: smelt_session::Session) {
        self.open.install_loaded(session);
        self.document_changed();
    }

    /// Rewinding to the first live prompt leaves its summary in context.
    pub fn keep_checkpoint_at(&self, index: usize) -> bool {
        self.open
            .session()
            .checkpoint
            .as_ref()
            .is_some_and(|checkpoint| checkpoint.first_live_index == index)
    }

    /// Restore the snapshots at a known history boundary. A host with a
    /// transcript can compute the ordinal off-thread alongside its layout.
    pub fn rewind(
        &mut self,
        index: usize,
        user_turn_count: usize,
        keep_checkpoint_at_boundary: bool,
        identity: smelt_session::ContextTokenIdentity,
    ) -> Option<protocol::TurnMeta> {
        self.open
            .document_mut()
            .apply_history(smelt_session::document::HistoryMutation::RewindTo {
                index,
                user_turn_count: Some(user_turn_count),
                keep_checkpoint_at_boundary,
                identity,
            })
            .turn_meta
    }

    fn document_changed(&mut self) {
        self.turns.invalidate_callbacks();
        self.turns.restore(self.open.session().last_turn_id);
        self.request_hooks = RequestHooks::default();
        self.pending.reset();
    }
}

/// The root a frontend runs a conversation from.
pub trait SessionFrontend {
    /// How the frontend keeps the session's display records.
    type Records: RecordLog;

    fn core(&mut self) -> &mut Core;

    fn runtime(&self) -> &SessionRuntime<Self::Records>;
    fn runtime_mut(&mut self) -> &mut SessionRuntime<Self::Records>;

    fn turns(&mut self) -> &mut turn::SessionTurns {
        &mut self.runtime_mut().turns
    }

    fn open_session(&self) -> &OpenSession<Self::Records> {
        &self.runtime().open
    }

    fn open_session_mut(&mut self) -> &mut OpenSession<Self::Records> {
        &mut self.runtime_mut().open
    }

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

    /// Whether the completed turn has no pending follow-up or user decision.
    fn completion_can_apply(&self) -> bool {
        true
    }

    fn session_id(&self) -> String {
        self.open_session().session().id.clone()
    }

    fn artifact_dir(&self) -> std::path::PathBuf {
        self.open_session().artifact_dir()
    }

    /// The turn running now, if one is.
    fn active_run(&self) -> Option<TurnRun> {
        let turns = &self.runtime().turns;
        Some(TurnRun {
            turn_id: turns.active_id()?,
            cancel_generation: turns.cancel_generation(),
        })
    }

    fn request_hooks(&mut self) -> &mut RequestHooks {
        &mut self.runtime_mut().request_hooks
    }

    /// Whether input waits for the next model request in this turn.
    fn has_queued_request(&self) -> bool {
        false
    }

    /// Release any progress indicator owned by the request hook.
    fn request_hook_resolved(&mut self) {}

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
