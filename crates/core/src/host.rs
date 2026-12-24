//! Scoped Core and session access for Lua bindings.
//!
//! A frontend lends its `Core`, and the session it runs, to Lua only for the
//! dynamic extent of one Lua entry. The scoped slot carries the borrow
//! lifetime, so callbacks cannot retain host authority or alias an ordinary
//! Rust borrow.

use super::runtime::Core;
use crate::lua::ask::AskRequest;
use crate::messages::Notice;
use crate::runtime_state::ActiveModel;
use scoped_tls_hkt::scoped_thread_local;
use smelt_control::wire::{Operation, Reply};
use std::future::Future;
use std::pin::Pin;

/// Exclusive access to the core capability during one Lua entry.
///
/// The callback form lets a frontend delegate Core access without exposing or
/// downcasting its frontend root. Run the callback synchronously, at most
/// once, skipping it if the frontend is already borrowed.
pub trait LuaHost {
    fn with_core(&mut self, callback: &mut dyn FnMut(&mut Core));

    /// Lends the session this host runs. Hosts without one, such as a bare
    /// `Core`, return `false` without calling `callback`.
    fn with_session(&mut self, _callback: &mut dyn FnMut(&mut dyn LuaSession)) -> bool {
        false
    }

    /// Shows a notice Lua raised; the message log already holds it. Hosts
    /// without a place to show notices ignore them.
    fn show_notice(&mut self, _notice: Notice) {}
}

impl LuaHost for Core {
    fn with_core(&mut self, callback: &mut dyn FnMut(&mut Core)) {
        callback(self);
    }
}

mod change;
pub use change::{apply_controlled, apply_local, Review, SessionOps};
pub use protocol::session::{
    ControlError, SessionChange, SessionError, SubmissionState, TurnAnswer, TurnPause,
};

mod info;
pub use info::{SessionInfo, WorktreeInfo};

mod submission;
pub use submission::{TurnReceipt, TurnReply};

pub type QuestionReply = Box<dyn FnOnce(Result<String, String>)>;

/// What a session answers to an operation.
pub enum PendingReply {
    /// At once.
    Ready(Reply),
    /// After it worked on it or read storage. The wait borrows nothing from the
    /// session, and dropping it cancels no accepted work.
    Waiting(Pin<Box<dyn Future<Output = Reply> + Send>>),
}

impl PendingReply {
    pub fn waiting(reply: impl Future<Output = Reply> + Send + 'static) -> Self {
        Self::Waiting(Box::pin(reply))
    }

    pub async fn wait(self) -> Reply {
        match self {
            Self::Ready(reply) => reply,
            Self::Waiting(reply) => reply.await,
        }
    }
}

/// What Lua may read and do in the session a frontend runs, the same under
/// every frontend.
pub trait LuaSession {
    fn session_id(&self) -> String;

    fn status(&self) -> SessionStatus;

    fn info(&mut self) -> SessionInfo;

    /// Runs an operation as another process could, under the authority of the
    /// running task.
    fn call(&mut self, operation: Operation) -> PendingReply;

    /// The machine of the session, unless it is that of this process.
    fn host(&self) -> Option<smelt_control::Host> {
        None
    }

    /// Changes the session under the authority of the running task.
    fn change(&mut self, change: SessionChange) -> Result<(), String> {
        crate::lua::apply_change(self.operations(), change)
    }

    /// What happens in the session from now on.
    fn observe(&self) -> smelt_control::Observer;

    /// Settles the question or approval `request` with the user's answer.
    fn answer(&mut self, request: &str, answer: serde_json::Value) -> Result<(), String>;

    /// Starts the function `smelt.<path>` of a session in another process, whose
    /// result is the array of its results.
    fn call_elsewhere(
        &mut self,
        path: String,
        _args: Vec<serde_json::Value>,
    ) -> Result<smelt_control::Doing, String> {
        Err(format!(
            "smelt.{path}: this process runs the session itself"
        ))
    }

    /// Tells the model about an event, starting a turn if idle.
    fn deliver(&mut self, note: protocol::HistoryNote) -> Result<(), String>;

    fn queue_command(&mut self, command: crate::lua::Invocation) -> Result<(), String>;
    fn operations(&mut self) -> &mut dyn SessionOps;

    /// The messages the next request sends.
    fn model_messages(&self) -> Result<Vec<protocol::Message>, String>;

    /// Installs a model-context checkpoint; see
    /// [`smelt_session::SessionDocument::install_context_checkpoint`].
    fn install_checkpoint(
        &mut self,
        kind: String,
        summary: String,
        first_live_message_index: usize,
        tokens_before: Option<u32>,
    ) -> bool;

    /// Changes when the active turn ends or is replaced, or work is cancelled.
    fn turn_epoch(&self) -> String;

    /// Sends an auxiliary request. Without `system`, it inherits the
    /// session's system prompt, tools and reasoning effort, and its history
    /// when `request.messages` is empty.
    fn ask(&mut self, system: Option<String>, request: AskRequest) -> Result<(), String>;

    /// Shows that the session's context is being recalculated, as while
    /// compacting, until the returned work is removed.
    fn begin_context_recalculation(&mut self, label: String) -> Box<dyn ContextWork>;

    /// Shows the summary a compaction is writing, or clears it.
    fn set_compaction_preview(&mut self, summary: Option<String>);
}

/// A unit of session work a frontend may show, and may end on its own.
/// Dropping it ends the work.
pub trait ContextWork {
    fn alive(&self) -> bool;

    /// Ends the work; returns whether it was still alive.
    fn remove(&self) -> bool;
}

/// Live status for status bars and plugins.
pub struct SessionStatus {
    pub active_model: Option<ActiveModel>,
    pub cost: f64,
    pub mode: String,
    /// The mode changed and applies from the next turn.
    pub mode_pending: bool,
    pub reasoning: String,
    pub reasoning_pending: bool,
    pub context_recalculating: bool,
    pub context_tokens: Option<u32>,
    pub context_window: Option<u32>,
    /// The context reading was taken on another model.
    pub context_stale: bool,
}

impl SessionStatus {
    /// The status a frontend without pending configuration reports.
    pub fn read(core: &Core, session: &smelt_session::Session) -> Self {
        let context_tokens = session.display_context_tokens();
        Self {
            active_model: core.config.active_model().cloned(),
            cost: session.session_cost_usd,
            mode: core.config.mode.as_str().to_owned(),
            mode_pending: false,
            reasoning: core.config.reasoning_effort.label().to_owned(),
            reasoning_pending: false,
            context_recalculating: false,
            context_tokens,
            context_window: core.config.context_window,
            context_stale: context_tokens.is_some()
                && session.display_context_tokens_stale(&core.config.context_token_identity()),
        }
    }
}

/// The engine state `smelt.engine.state` reports.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct EngineState {
    /// A turn is being prepared, persisted, executed or finalized.
    pub turn_active: bool,
    pub continuation_token: Option<u64>,
    /// Automatic turn dispatch is stopped after an error or cancellation.
    pub pause: Option<TurnPause>,
    /// The custom command the paused turn runs for.
    pub command: Option<String>,
}

scoped_thread_local!(static mut HOST: for<'a> &'a mut dyn LuaHost);

/// Lend one frontend root to Lua for the duration of `body`.
pub fn scope_host<R>(host: &mut dyn LuaHost, body: impl FnOnce() -> R) -> R {
    HOST.set(host, body)
}

/// Lend a standalone Core to Lua for the duration of `body`.
pub fn scope_core<R>(core: &mut Core, body: impl FnOnce() -> R) -> R {
    scope_host(core, body)
}

/// Return whether this thread is currently executing a scoped Lua entry.
///
/// Frontends use this to defer work that would require an ordinary mutable host
/// borrow until the active Lua callback returns.
pub fn host_access_active() -> bool {
    HOST.is_set()
}

/// Borrow the host currently lent to Lua, or return `None` outside a Lua
/// entry.
pub fn try_with_host<R>(callback: impl FnOnce(&mut dyn LuaHost) -> R) -> Option<R> {
    HOST.is_set().then(|| HOST.with(|host| callback(host)))
}

/// Borrow the Core currently lent to Lua, or return `None` outside a Lua entry.
pub fn try_with_core<R>(callback: impl FnOnce(&mut Core) -> R) -> Option<R> {
    let mut callback = Some(callback);
    let mut result = None;
    try_with_host(|host| {
        host.with_core(&mut |core| {
            let callback = callback
                .take()
                .expect("Lua Core callback ran more than once");
            result = Some(callback(core));
        });
    });
    result
}

/// Borrow the Core currently lent to Lua, or fail when none is.
pub fn with_core<R>(callback: impl FnOnce(&mut Core) -> R) -> mlua::Result<R> {
    try_with_core(callback).ok_or_else(|| mlua::Error::runtime("no host is running"))
}

/// Borrow the session currently lent to Lua, or return `None` outside a Lua
/// entry or under a host without a session.
pub fn try_with_session<R>(callback: impl FnOnce(&mut dyn LuaSession) -> R) -> Option<R> {
    let mut callback = Some(callback);
    let mut result = None;
    try_with_host(|host| {
        host.with_session(&mut |session| {
            let callback = callback
                .take()
                .expect("Lua session callback ran more than once");
            result = Some(callback(session));
        });
    });
    result
}

/// Borrow the session currently lent to Lua, or fail when none is.
pub fn with_session<R>(callback: impl FnOnce(&mut dyn LuaSession) -> R) -> mlua::Result<R> {
    try_with_session(callback).ok_or_else(|| mlua::Error::runtime("no session is running"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn host_is_unavailable_outside_a_scoped_lua_entry() {
        assert!(super::try_with_core(|_| ()).is_none());
        assert!(super::try_with_session(|_| ()).is_none());
    }
}
