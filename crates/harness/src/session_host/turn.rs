//! What a turn changes in its session, the same under every frontend.

use std::rc::Rc;

use protocol::{TokenUsage, TurnMeta};
use smelt_core::host::{SessionError, TurnAnswer, TurnPause, TurnReceipt, TurnReply};
use smelt_core::runtime::Core;
use smelt_core::signals;
use smelt_session::document::{TurnStateMutation, UsageMutation};

use super::{SessionFrontend, SessionInput, SessionRuntime};
use smelt_session::RecordLog;

/// Turn identity belongs to the engine connection, not the stored conversation.
/// Never reuse an id when switching documents: output may still be in flight.
#[derive(Default)]
pub struct SessionTurns {
    active: Option<u64>,
    running: Option<RunningTurn>,
    last_issued: u64,
    /// The last turn issued before the history was replaced.
    replaced_through: u64,
    last_terminal: Option<u64>,
    /// The turn that goes on next under the ID it already has.
    reopened: Option<u64>,
    /// Includes an input that failed before it became a turn.
    last_outcome: Option<TurnOutcome>,
    meta: Option<TurnMeta>,
    context_updated: bool,
    cancelled: bool,
    last_token: u64,
    pub continuation: Option<u64>,
    pub pause: Option<TurnPause>,
    cancel_generation: u64,
}

struct RunningTurn {
    id: u64,
    reply: TurnReply,
    /// Where the history holds the latest answer.
    answer: Option<usize>,
}

impl SessionTurns {
    pub(super) fn observe_reply(&mut self, delta: &protocol::HistoryDelta) {
        let Some(running) = self.running.as_mut() else {
            return;
        };
        let last = delta
            .items
            .iter()
            .rposition(|item| matches!(item, protocol::HistoryItem::Assistant(_)));
        if let Some(position) = last {
            running.answer = Some(delta.first_index + position);
        }
    }

    pub fn prepare(&mut self) {
        self.continuation = None;
        self.pause = None;
        self.cancelled = false;
    }

    /// Whether a provider limit holds the turn back until it resumes.
    pub(super) fn waits_for_limit(&self) -> bool {
        self.pause
            .is_some_and(|pause| is_resumable_turn_error(pause.kind))
    }

    /// A new message moves on from a cancelled or failed turn. It waits only
    /// for a turn that resumes after a provider limit.
    pub fn submitted(&mut self) {
        if !self.waits_for_limit() {
            self.pause = None;
        }
    }

    /// Starting what is queued moves on from a cancelled turn. A failed one is
    /// retried first.
    pub fn queue_released(&mut self) {
        if self
            .pause
            .is_some_and(|pause| pause.kind == Some(protocol::ModelErrorKind::Cancelled))
        {
            self.pause = None;
        }
    }

    /// Let one plugin request continue the conversation from here.
    pub(crate) fn offer_continuation(&mut self) -> u64 {
        self.last_token = self.last_token.wrapping_add(1).max(1);
        self.continuation = Some(self.last_token);
        self.last_token
    }

    pub fn consume_continuation(&mut self, token: u64) -> bool {
        self.continuation
            .take_if(|current| *current == token)
            .is_some()
    }

    pub fn engine_state(
        &self,
        turn_active: bool,
        command: Option<String>,
    ) -> smelt_core::host::EngineState {
        smelt_core::host::EngineState {
            turn_active,
            continuation_token: self.continuation,
            pause: self.pause,
            command,
        }
    }

    pub fn epoch(&self) -> String {
        let id = self.active.map_or_else(String::new, |id| id.to_string());
        format!("{id}/{}", self.cancel_generation)
    }

    pub fn cancel_generation(&self) -> u64 {
        self.cancel_generation
    }

    pub fn invalidate_callbacks(&mut self) {
        self.cancel_generation = self.cancel_generation.wrapping_add(1);
        self.continuation = None;
    }

    /// The history no longer holds what the turns issued so far were given.
    pub fn history_replaced(&mut self) {
        self.replaced_through = self.last_issued;
    }

    /// Whether what turn `id` reports about the history no longer applies.
    pub fn history_replaced_since(&self, id: u64) -> bool {
        id <= self.replaced_through
    }

    pub(super) fn restore(&mut self, last_turn_id: u64) {
        *self = Self {
            last_token: self.last_token,
            cancel_generation: self.cancel_generation,
            last_issued: self.last_issued.max(last_turn_id),
            last_terminal: (last_turn_id > 0).then_some(last_turn_id),
            ..Self::default()
        };
        self.history_replaced();
    }

    /// The last turn goes on where an earlier process of the session stopped
    /// it, under the same ID.
    pub fn reopen(&mut self) {
        let id = self.last_issued;
        let earlier = id.saturating_sub(1);
        self.reopened = (id > 0).then_some(id);
        self.replaced_through = earlier;
        self.last_terminal = (earlier > 0).then_some(earlier);
    }

    /// Whether there is a turn to go on from.
    pub fn can_continue(&self) -> bool {
        self.last_terminal.is_some() || self.reopened.is_some()
    }

    pub fn active_id(&self) -> Option<u64> {
        self.active
    }

    /// The host may temporarily lend out its rendering state without
    /// changing which turn owns callbacks and engine messages.
    pub fn set_active(&mut self, id: Option<u64>) {
        self.active = id;
        if let Some(id) = id {
            self.last_issued = self.last_issued.max(id);
        }
    }

    /// A started turn owns no outcome, context reading or cancellation yet,
    /// even when the previous turn or an idle cancel left some behind.
    pub fn begin(&mut self, id: u64) {
        self.set_active(Some(id));
        self.reopened = None;
        self.meta = None;
        self.context_updated = false;
        self.cancelled = false;
    }

    pub fn next_id(&self) -> u64 {
        self.reopened
            .unwrap_or_else(|| self.last_issued.saturating_add(1))
    }

    pub fn last_terminal(&self) -> Option<u64> {
        self.last_terminal
    }

    /// Preparation may reserve an ID. Only engine acceptance makes it observable.
    pub fn running_id(&self) -> Option<u64> {
        self.running.as_ref().map(|turn| turn.id)
    }

    /// The engine took the turn, so steers and cancellations can reach it.
    fn accepted(&mut self, id: u64, reply: TurnReply) {
        reply.started(id);
        self.running = Some(RunningTurn {
            id,
            reply,
            answer: None,
        });
    }

    /// Follow a running turn to its end.
    pub(super) fn receipt(&self, id: u64) -> Option<TurnReceipt> {
        self.running
            .as_ref()
            .filter(|turn| turn.id == id)
            .map(|turn| turn.reply.receipt())
    }

    pub fn last_outcome(&self) -> Option<TurnOutcome> {
        self.last_outcome
    }

    /// Cancel a turn the engine has not accepted yet.
    pub(crate) fn cancel_preparation(&mut self) {
        self.cancelled = true;
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled
    }

    pub fn interrupted(&self) -> bool {
        self.cancelled || self.meta.as_ref().is_some_and(|meta| meta.interrupted)
    }

    pub(super) fn completed(&mut self, meta: Option<TurnMeta>) {
        self.meta = meta;
    }
}

/// Records the usage of one model call: its cost in the session and in the
/// usage totals, and, for the conversation's own requests, the context it
/// read. Returns whether the session's context reading changed.
pub fn record_usage<F: SessionFrontend>(frontend: &mut F, call: &protocol::RequestUsage) -> bool {
    let session_id = frontend.session_id();
    let core = frontend.core();
    let at_ms = protocol::clock::unix_time_ms(core.clock.as_ref());
    // The totals count every call, saved or not: the model was paid for.
    if let Err(error) = core.sessions.store().record_usage(&session_id, call, at_ms) {
        frontend.warn(format!("failed to record usage: {error}"));
    }
    if frontend.open_session().is_read_only() {
        return false;
    }
    let updated = !call.background && record_context(frontend, call.usage.clone());
    frontend
        .open_session_mut()
        .document_mut()
        .apply_usage(UsageMutation::Accumulate {
            usage: call.usage.clone(),
            cost_usd: call.cost_usd.unwrap_or(0.0),
        });
    updated
}

/// Records how much context the conversation's last request read. Returns
/// whether the session's context reading changed.
pub fn record_context<F: SessionFrontend>(frontend: &mut F, usage: TokenUsage) -> bool {
    if frontend.open_session().is_read_only() {
        return false;
    }
    let identity = frontend.core().config.context_token_identity();
    let document = frontend.open_session_mut().document_mut();
    let history_len = document.history_len();
    let updated = document
        .apply_usage(UsageMutation::RecordTokens {
            usage,
            history_len,
            identity,
        })
        .context_tokens_updated;
    frontend.turns().context_updated |= updated;
    updated
}

/// Commands directed at a running turn, independent of the client's input queue.
pub enum TurnControl {
    Cancel,
    Steer {
        id: protocol::SteerId,
        input: protocol::StartTurnInput,
    },
    Withdraw {
        ids: Vec<protocol::SteerId>,
    },
}

impl TurnControl {
    pub fn apply(self, host: &mut impl SessionFrontend) {
        let turns = host.turns();
        if turns.cancelled {
            return;
        }
        turns.cancelled = matches!(self, Self::Cancel);
        let core = host.core();
        match self {
            Self::Cancel => core.cancel_turn(),
            Self::Steer { id, input } => {
                core.engine.send(protocol::UiCommand::Steer { id, input });
            }
            Self::Withdraw { ids } => core.engine.send(protocol::UiCommand::Withdraw { ids }),
        }
    }
}

/// A turn a frontend starts: its input and what it runs with.
pub struct TurnRequest {
    pub turn_id: u64,
    pub reply: Option<TurnReply>,
    pub input: protocol::StartTurnInput,
    pub mode: protocol::AgentMode,
    pub model_target: protocol::ModelTarget,
    pub request_config: protocol::RequestRuntimeConfig,
    pub reasoning_effort: protocol::ReasoningEffort,
    pub fast_mode: bool,
    pub system_prompt: String,
    pub tools: Vec<protocol::ToolDef>,
    pub history: protocol::TurnHistory,
}

/// Submit the turn with the session's history, tool visibility and control identity.
pub fn start<F: SessionFrontend>(
    frontend: &mut F,
    request: TurnRequest,
) -> Result<(), &'static str> {
    let TurnRequest { turn_id, reply, .. } = request;
    frontend.turns().begin(turn_id);
    let open = frontend.open_session_mut();
    open.document_mut().record_started_turn(turn_id);
    let session_id = open.session().id.clone();
    let artifact_dir = open.artifact_dir();
    let ephemeral = open.is_ephemeral();
    let audience = frontend.audience();
    let lua = frontend.lua();
    let core = frontend.core();
    core.session_control.begin_turn(&session_id, turn_id);
    let native_prompt = smelt_llm::BackendKind::agent_of(&request.model_target.provider_type)
        .map(|agent| super::prompt::native(core, &lua, agent))
        .unwrap_or_default();
    let payload = protocol::StartTurnPayload {
        turn_id,
        input: request.input,
        mode: request.mode,
        model_target: request.model_target,
        request_config: request.request_config,
        reasoning_effort: request.reasoning_effort,
        fast_mode: request.fast_mode,
        control_env: core.session_control.agent_env(),
        history: request.history,
        session_id,
        artifact_dir,
        ephemeral,
        system_prompt: request.system_prompt,
        native_prompt,
        audience,
        tools: request.tools,
    };
    if core
        .engine
        .try_send(protocol::UiCommand::StartTurn(Box::new(payload)))
        .is_err()
    {
        let error = "engine stopped before accepting the request";
        if let Some(reply) = reply {
            reply.finish(Err(error.into()));
        }
        return Err(error);
    }
    let now = protocol::clock::unix_time_ms(core.clock.as_ref());
    accepted(frontend.runtime_mut(), turn_id, now, reply);
    Ok(())
}

/// The engine took the turn: it can be steered, cancelled and waited for.
pub fn accepted<R: RecordLog, I: SessionInput>(
    runtime: &mut SessionRuntime<R, I>,
    id: u64,
    started_at_ms: u64,
    reply: Option<TurnReply>,
) {
    let reply = reply.unwrap_or_default();
    let submission = runtime.submissions.started(&reply);
    runtime
        .open
        .document_mut()
        .turn_started(id, started_at_ms, submission);
    runtime.turns.accepted(id, reply);
    runtime.observations.started(id);
}

/// Record how turn `id` ended, and tell whoever waits for it.
pub fn settle<R: RecordLog, I: SessionInput>(
    runtime: &mut SessionRuntime<R, I>,
    id: u64,
    end: TurnEnd,
    finished_at_ms: u64,
) {
    let turns = &mut runtime.turns;
    turns.last_terminal = Some(turns.last_terminal.unwrap_or_default().max(id));
    let Some(running) = turns.running.take_if(|turn| turn.id == id) else {
        return;
    };
    let document = runtime.open.document_mut();
    let pause = end.pause();
    let summary = document.turn_finished(id, end.into(), pause, finished_at_ms, running.answer);
    running.reply.finish(match pause {
        None => running
            .answer
            .map_or(Ok(None), |index| document.answer_text(index))
            .map(|text| TurnAnswer {
                turn: id,
                text,
                text_omitted: false,
            })
            .map_err(SessionError::from),
        Some(pause) => Err(SessionError::Turn { turn: id, pause }),
    });
    if let Some(summary) = summary {
        runtime.observations.ended(summary);
    }
}

/// Retire the active identity after the host has applied its final history
/// and delivered Lua callbacks. A queued continuation defers completion.
pub fn finish(host: &mut impl SessionFrontend, end: TurnEnd) {
    host.turns().last_outcome = Some(end.into());
    let Some(id) = host.turns().active.take() else {
        return;
    };
    let now = protocol::clock::unix_time_ms(host.core().clock.as_ref());
    settle(host.runtime_mut(), id, end, now);
    let session_id = host.session_id();
    let complete = end == TurnEnd::Complete && host.completion_can_apply();
    let completion = host
        .core()
        .session_control
        .finish_turn(&session_id, id, complete);
    match completion {
        Some(Ok(())) => host.open_session_mut().document_mut().set_completed(true),
        Some(Err(warning)) => host.warn(warning.to_owned()),
        None => {}
    }
}

/// Records how the turn ended - how long it ran, how fast, whether it was
/// interrupted - and its context reading, so a rewind restores them.
/// Combine engine measurements with the elapsed time the frontend saw.
pub fn record_end<F: SessionFrontend>(frontend: &mut F, local: TurnMeta) -> TurnMeta {
    let turns = frontend.turns();
    let context_tokens_updated = std::mem::take(&mut turns.context_updated);
    let mut meta = match turns.meta.take() {
        Some(engine) => TurnMeta {
            elapsed_ms: local.elapsed_ms,
            avg_tps: engine.avg_tps.or(local.avg_tps),
            display_tps: engine.display_tps.or(local.display_tps),
            interrupted: engine.interrupted || local.interrupted,
        },
        None => local,
    };
    meta.display_tps = meta.display_tps.or(meta.avg_tps);
    let document = frontend.open_session_mut().document_mut();
    let history_len = document.history_len();
    document.apply_turn_state(TurnStateMutation::Finish {
        history_len,
        meta: meta.clone(),
        update_context_token_history_len: context_tokens_updated,
    });
    meta
}

/// Tells Lua a turn starts, before its request is built.
pub fn announce_start(core: &mut Core) {
    core.signals
        .emit_dyn("turn_start", Rc::new(signals::EventStub));
}

/// Tells Lua the engine finished the turn.
pub(super) fn announce_complete(core: &mut Core, meta: Option<&TurnMeta>) {
    let meta = meta.cloned().unwrap_or(TurnMeta {
        elapsed_ms: 0,
        avg_tps: None,
        display_tps: None,
        interrupted: false,
    });
    core.signals.emit_dyn("turn_complete", Rc::new(meta));
}

/// Tells Lua the turn failed with `message`.
pub(super) fn announce_error(core: &mut Core, message: &str) {
    core.signals.emit_dyn(
        "turn_error",
        Rc::new(signals::TurnError {
            message: message.to_owned(),
        }),
    );
}

pub use smelt_control::Outcome as TurnOutcome;

impl From<TurnEnd> for TurnOutcome {
    fn from(end: TurnEnd) -> Self {
        match end {
            TurnEnd::Complete => Self::Complete,
            TurnEnd::Cancelled => Self::Cancelled,
            TurnEnd::Errored { .. } | TurnEnd::NotStarted => Self::Failed,
        }
    }
}

/// The terminal outcome of a submitted turn, including retry information.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnEnd {
    Complete,
    Cancelled,
    /// The request failed before the engine accepted it.
    NotStarted,
    Errored {
        kind: Option<protocol::ModelErrorKind>,
        retry_at_ms: Option<u64>,
    },
}

impl TurnEnd {
    fn pause(self) -> Option<TurnPause> {
        let (kind, retry_at_ms) = match self {
            Self::Complete => return None,
            Self::NotStarted => (None, None),
            Self::Cancelled => (Some(protocol::ModelErrorKind::Cancelled), None),
            Self::Errored { kind, retry_at_ms } => (kind, retry_at_ms),
        };
        Some(TurnPause { kind, retry_at_ms })
    }
}

pub fn is_resumable_turn_error(kind: Option<protocol::ModelErrorKind>) -> bool {
    matches!(
        kind,
        Some(protocol::ModelErrorKind::Quota | protocol::ModelErrorKind::RateLimited)
    )
}

/// Return unread steers to the queue and publish the outcome to Lua. The pause
/// must be visible before the signal is delivered.
pub fn announce_end(host: &mut impl SessionFrontend, end: TurnEnd) {
    let can_continue = host.resumes_turns();
    host.runtime_mut().queue.settle_turn();
    let turns = host.turns();
    turns.pause = end.pause();
    let (kind, retry_at_ms) = match end {
        TurnEnd::Errored { kind, retry_at_ms } => (kind, retry_at_ms),
        _ => (None, None),
    };
    let cancelled = turns.pause.is_some();
    turns.continuation = None;
    if can_continue && (!cancelled || is_resumable_turn_error(kind)) {
        turns.offer_continuation();
    }
    let signal = signals::TurnEnd {
        cancelled,
        continuation_token: turns.continuation,
        error_kind: kind.map(|kind| kind.as_str().to_owned()),
        retry_at_ms,
    };
    host.core().signals.emit_dyn("turn_end", Rc::new(signal));
}
