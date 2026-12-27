//! Scoped Core and session access for Lua bindings.
//!
//! A part of smelt lends its `Core`, and its session, to Lua only for the
//! dynamic extent of one Lua entry. The scoped slot carries the borrow
//! lifetime, so callbacks cannot retain host authority or alias an ordinary
//! Rust borrow.

use crate::busy::BusyToken;
use crate::lua::ask::AskRequest;
use crate::messages::Notice;
use crate::runtime_state::{ActiveModel, RuntimeState};
use crate::{Core, SessionCore};
use protocol::ReasoningEffort;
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

    /// Lends the core of the session that this process runs. Hosts that run
    /// none return `false` without calling `callback`.
    fn with_session_core(&mut self, _callback: &mut dyn FnMut(&mut SessionCore)) -> bool {
        false
    }

    /// Lends the session this host runs. Hosts without one, such as a bare
    /// `Core`, return `false` without calling `callback`.
    fn with_session(&mut self, _callback: &mut dyn FnMut(&mut dyn LuaSession)) -> bool {
        false
    }

    /// Lends the part of smelt this host is. Hosts that are neither a session
    /// nor a UI return `false` without calling `callback`.
    fn with_part(&mut self, _callback: &mut dyn FnMut(&mut dyn LuaPart)) -> bool {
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

pub use protocol::session::{
    ControlError, SessionChange, SessionError, SubmissionState, TurnAnswer, TurnPause,
};

mod part;
pub use part::{ExitStatus, LuaPart};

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

/// What Lua may read and do in the session of the part of smelt that it runs in:
/// the session itself, or a UI that shows it.
pub trait LuaSession {
    fn session_id(&self) -> String;

    fn status(&self) -> SessionStatus;

    /// `None` in a UI that the session did not tell yet.
    fn info(&mut self) -> Option<SessionInfo>;

    /// Runs an operation as another process could, under the authority of the
    /// running task.
    fn call(&mut self, operation: Operation) -> PendingReply;

    /// Changes the session under the authority of the running task.
    fn change(&mut self, change: SessionChange) -> Result<(), String>;

    fn engine_state(&self) -> EngineState;

    fn modes(&self) -> crate::modes::Modes;

    fn queue_command(&mut self, command: crate::lua::Invocation) -> Result<(), String>;

    /// Stops the turn or other work, or gives queued messages back first.
    fn cancel_work(&mut self);

    /// Rewinds to the user turn at `history_index` and puts its text back in
    /// the prompt.
    fn rewind_to(&mut self, history_index: usize);

    /// The command that shows the session again, if there is something to show.
    fn resume_argv(&self) -> Option<Vec<String>>;

    /// Changes when the active turn ends or is replaced, or work is cancelled.
    fn turn_epoch(&self) -> String;

    /// Where the session runs, with what Lua may do only there or only from
    /// elsewhere.
    fn home(&mut self) -> SessionHome<'_>;
}

pub enum SessionHome<'a> {
    /// This process runs it.
    Here(&'a mut dyn LuaRunningSession),
    /// Another process does, and this one is a UI that shows it.
    Elsewhere(SessionElsewhere<'a>),
}

/// What Lua may do in the session that this process runs.
pub trait LuaRunningSession {
    /// What happens in the session from now on.
    fn observe(&self) -> smelt_control::Observer;

    /// Tells the model about an event, starting a turn if idle.
    fn deliver(&mut self, note: protocol::HistoryNote) -> Result<(), String>;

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

    /// Sends an auxiliary request. Without `system`, it inherits the
    /// session's system prompt, tools and reasoning effort, and its history
    /// when `request.messages` is empty.
    fn ask(&mut self, system: Option<String>, request: AskRequest) -> Result<(), String>;

    /// Shows that the session's context is being recalculated, as while
    /// compacting, until the returned work is removed.
    fn begin_context_recalculation(&mut self, label: String) -> BusyToken;

    /// Sets what tool call `invocation_id` shows besides its output, during the
    /// call or after. Returns whether the session has that call in memory.
    fn set_display_state(
        &mut self,
        invocation_id: protocol::InvocationId,
        display_state: Option<serde_json::Value>,
    ) -> bool;

    /// Shows the summary a compaction is writing, or clears it.
    fn set_compaction_preview(&mut self, summary: Option<String>);
}

/// What a UI has of the session it shows.
pub struct SessionElsewhere<'a> {
    pub line: &'a smelt_control::FollowHandle,
    /// Its machine, unless it is this one.
    pub host: Option<smelt_control::Host>,
    /// The directory it works in, on its machine, once the UI knows.
    pub cwd: Option<String>,
    /// Whether it does something besides a turn.
    pub is_busy: bool,
}

/// Live status for status bars and plugins.
#[derive(Clone)]
pub struct SessionStatus {
    pub active_model: Option<ActiveModel>,
    pub cost: f64,
    pub mode: String,
    /// The mode changed and applies from the next turn.
    pub mode_pending: bool,
    pub reasoning: String,
    pub reasoning_pending: bool,
    /// The efforts that a user steps through, in order.
    pub reasoning_cycle: Vec<ReasoningEffort>,
    /// Accelerated inference is on, for models that support it.
    pub fast_mode: bool,
    pub context_recalculating: bool,
    pub context_tokens: Option<u32>,
    pub context_window: Option<u32>,
    /// The context reading was taken on another model.
    pub context_stale: bool,
}

impl SessionStatus {
    /// The status of a session that starts with `config`.
    pub fn configured(config: &RuntimeState) -> Self {
        Self {
            active_model: config.active_model().cloned(),
            cost: 0.0,
            mode: config.mode.as_str().to_owned(),
            mode_pending: false,
            reasoning: config.reasoning_effort.label().to_owned(),
            reasoning_pending: false,
            reasoning_cycle: config.reasoning_cycle.clone(),
            fast_mode: config.settings.fast_mode,
            context_recalculating: false,
            context_tokens: None,
            context_window: config.context_window,
            context_stale: false,
        }
    }

    /// The status of a new session that works like this one.
    pub fn starts_over(self) -> Self {
        Self {
            cost: 0.0,
            mode_pending: false,
            reasoning_pending: false,
            context_recalculating: false,
            context_tokens: None,
            context_stale: false,
            ..self
        }
    }

    /// The status of `session` without what waits for the next turn.
    pub fn read(config: &RuntimeState, session: &smelt_session::Session) -> Self {
        let configured = Self::configured(config);
        let context_tokens = session.display_context_tokens();
        Self {
            cost: session.session_cost_usd,
            fast_mode: session.fast_mode.unwrap_or(configured.fast_mode),
            context_tokens,
            context_stale: context_tokens.is_some()
                && session.display_context_tokens_stale(&config.context_token_identity()),
            ..configured
        }
    }

    /// The status of the session lent to Lua, or without one, what the config
    /// says.
    pub(crate) fn current() -> Option<Self> {
        try_with_session(|session| session.status())
            .or_else(|| try_with_core(|core| Self::configured(&core.config)))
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
    /// What joins the queue if a user sends it now.
    // COMPAT(turn-queues): a session of 0.12 does not tell.
    pub queues: Option<Queues>,
}

/// Which input of a user waits in the queue instead of starting at once.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Queues {
    pub messages: bool,
    /// The commands that wait for other work.
    pub commands: bool,
    /// A steer waits for the next request. Otherwise it waits for the next turn,
    /// like any message.
    pub steers: bool,
}

const RUNS_IN_SESSION: &str = "only a session can do this";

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

/// Borrow the core of the session that this process runs, or return `None`
/// outside a Lua entry or under a host that runs none.
pub fn try_with_session_core<R>(callback: impl FnOnce(&mut SessionCore) -> R) -> Option<R> {
    let mut callback = Some(callback);
    let mut result = None;
    try_with_host(|host| {
        host.with_session_core(&mut |core| {
            let callback = callback
                .take()
                .expect("Lua session core callback ran more than once");
            result = Some(callback(core));
        });
    });
    result
}

/// Borrow the core of the session that this process runs, or fail when it
/// runs none.
pub fn with_session_core<R>(callback: impl FnOnce(&mut SessionCore) -> R) -> mlua::Result<R> {
    try_with_session_core(callback).ok_or_else(|| mlua::Error::runtime(RUNS_IN_SESSION))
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

/// Borrow the part of smelt currently lent to Lua, or return `None` outside a
/// Lua entry or under a host that is none.
pub fn try_with_part<R>(callback: impl FnOnce(&mut dyn LuaPart) -> R) -> Option<R> {
    let mut callback = Some(callback);
    let mut result = None;
    try_with_host(|host| {
        host.with_part(&mut |part| {
            let callback = callback
                .take()
                .expect("Lua part callback ran more than once");
            result = Some(callback(part));
        });
    });
    result
}

/// Borrow the part of smelt currently lent to Lua, or fail when none is.
pub fn with_part<R>(callback: impl FnOnce(&mut dyn LuaPart) -> R) -> mlua::Result<R> {
    try_with_part(callback)
        .ok_or_else(|| mlua::Error::runtime("this needs a running session or terminal UI"))
}

/// Borrow the session currently lent to Lua, or fail when none is.
pub fn with_session<R>(callback: impl FnOnce(&mut dyn LuaSession) -> R) -> mlua::Result<R> {
    try_with_session(callback).ok_or_else(|| mlua::Error::runtime("no session is running"))
}

/// Borrow the session currently lent to Lua, or fail when this process runs
/// none.
pub fn with_running_session<R>(
    callback: impl FnOnce(&mut dyn LuaRunningSession) -> R,
) -> mlua::Result<R> {
    with_session(|session| match session.home() {
        SessionHome::Here(session) => Ok(callback(session)),
        SessionHome::Elsewhere(_) => Err(mlua::Error::runtime(RUNS_IN_SESSION)),
    })?
}

/// Borrow what the UI lent to Lua has of its session. `None` if this process
/// runs the session itself, or has none.
pub fn try_with_session_elsewhere<R>(callback: impl FnOnce(SessionElsewhere) -> R) -> Option<R> {
    try_with_session(|session| match session.home() {
        SessionHome::Here(_) => None,
        SessionHome::Elsewhere(session) => Some(callback(session)),
    })?
}

#[cfg(test)]
mod tests {
    #[test]
    fn host_is_unavailable_outside_a_scoped_lua_entry() {
        assert!(super::try_with_core(|_| ()).is_none());
        assert!(super::try_with_session(|_| ()).is_none());
    }
}
