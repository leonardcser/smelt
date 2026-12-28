//! What turns are, and what they change in the session.

use std::rc::Rc;

use protocol::{TokenUsage, TurnMeta};
use smelt_control::Actor;
use smelt_core::host::{SubmissionState, TurnPause, TurnReceipt, TurnReply};
use smelt_core::session_control::Scope;
use smelt_core::signals;
use smelt_session::document::{TurnStateMutation, UsageMutation};

use super::Session;
use smelt_core::part::Part;

/// The turns of the session. An ID is never used again, even after the history
/// was replaced: output of its turn may still be in flight.
#[derive(Default)]
pub struct SessionTurns {
    active: Option<u64>,
    running: Option<RunningTurn>,
    last_issued: u64,
    /// The last turn issued before the history was replaced.
    replaced_through: u64,
    /// A turn ended, so there is one to go on from.
    ended: bool,
    /// The turn that goes on next under the ID it already has.
    reopened: Option<u64>,
    meta: Option<TurnMeta>,
    context_updated: bool,
    cancelled: bool,
    last_token: u64,
    pub continuation: Option<u64>,
    pub pause: Option<TurnPause>,
    /// The revision of the config that has no usable model for what is queued.
    pub(super) refused_by: Option<u64>,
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
        self.refused_by = None;
        if !self.waits_for_limit() {
            self.pause = None;
        }
    }

    /// Starting what is queued moves on from a cancelled turn. A failed one is
    /// retried first.
    pub(crate) fn queue_released(&mut self) {
        self.refused_by = None;
        if self
            .pause
            .is_some_and(|pause| pause.kind == Some(protocol::ModelErrorKind::Cancelled))
        {
            self.pause = None;
        }
    }

    /// What is queued waits until its user goes on.
    pub(crate) fn pause_cancelled(&mut self) {
        self.pause.get_or_insert(TurnPause {
            kind: Some(protocol::ModelErrorKind::Cancelled),
            retry_at_ms: None,
        });
    }

    /// Let one plugin request continue the conversation from here.
    pub(crate) fn offer_continuation(&mut self) -> u64 {
        self.last_token = self.last_token.wrapping_add(1).max(1);
        self.continuation = Some(self.last_token);
        self.last_token
    }

    pub(crate) fn consume_continuation(&mut self, token: u64) -> bool {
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

    pub(crate) fn cancel_generation(&self) -> u64 {
        self.cancel_generation
    }

    pub(crate) fn invalidate_callbacks(&mut self) {
        self.cancel_generation = self.cancel_generation.wrapping_add(1);
        self.continuation = None;
    }

    /// The history no longer holds what the turns issued so far were given.
    pub fn history_replaced(&mut self) {
        self.replaced_through = self.last_issued;
    }

    /// Whether what turn `id` reports about the history no longer applies.
    pub(crate) fn history_replaced_since(&self, id: u64) -> bool {
        id <= self.replaced_through
    }

    pub(super) fn restore(&mut self, last_turn_id: u64) {
        *self = Self {
            last_token: self.last_token,
            cancel_generation: self.cancel_generation,
            last_issued: self.last_issued.max(last_turn_id),
            ended: last_turn_id > 0,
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
        self.ended = earlier > 0;
    }

    /// Whether there is a turn to go on from.
    pub(crate) fn can_continue(&self) -> bool {
        self.ended || self.reopened.is_some()
    }

    pub fn active_id(&self) -> Option<u64> {
        self.active
    }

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

    /// Preparation may reserve an ID. Only engine acceptance makes it observable.
    pub(crate) fn running_id(&self) -> Option<u64> {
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

    /// Takes note that the running turn was cancelled. Returns `false` if it was
    /// before.
    pub(super) fn cancel(&mut self) -> bool {
        !std::mem::replace(&mut self.cancelled, true)
    }

    /// Whether the engine was told to stop the running turn.
    pub(super) fn is_cancelled(&self) -> bool {
        self.cancelled
    }

    pub fn interrupted(&self) -> bool {
        self.cancelled || self.meta.as_ref().is_some_and(|meta| meta.interrupted)
    }

    pub(super) fn completed(&mut self, meta: Option<TurnMeta>) {
        self.meta = meta;
    }
}

impl Session {
    /// Records the usage of one model call: its cost in the session and in the
    /// usage totals, and, for the conversation's own requests, the context it
    /// read.
    pub(super) fn record_usage(&mut self, call: &protocol::RequestUsage) {
        let session_id = self.conversation.id();
        let usage = self.core.sessions.store();
        // The totals count every call, saved or not: the model was paid for.
        if let Err(error) = usage.record_usage(session_id, call, self.now_ms()) {
            self.notify_warn(format!("failed to record usage: {error}"));
        }
        if self.session_is_read_only() {
            return;
        }
        if !call.background {
            self.record_context(call.usage.clone());
        }
        let document = self.conversation.document_mut();
        document.apply_usage(UsageMutation::Accumulate {
            usage: call.usage.clone(),
            cost_usd: call.cost_usd.unwrap_or(0.0),
        });
    }

    /// Records how much context the conversation's last request read.
    pub(crate) fn record_context(&mut self, usage: TokenUsage) {
        if self.session_is_read_only() {
            return;
        }
        let identity = self.core.config.context_token_identity();
        let document = self.conversation.document_mut();
        let history_len = document.history_len();
        let applied = document.apply_usage(UsageMutation::RecordTokens {
            usage,
            history_len,
            identity,
        });
        if applied.context_tokens_updated {
            self.conversation.turns.context_updated = true;
            if self.active_provider_supports_mid_turn_reasoning_changes() {
                self.sync_reasoning_effort_applied();
            }
        }
    }

    /// The engine took the turn: it can be steered, cancelled and waited for.
    pub fn turn_accepted(&mut self, id: u64, reply: Option<TurnReply>) {
        let now = self.now_ms();
        let reply = reply.unwrap_or_default();
        let submission = self.conversation.submissions.started(&reply);
        self.conversation
            .document_mut()
            .turn_started(id, now, submission);
        self.conversation.turns.accepted(id, reply);
        self.clients.observations.started(id);
    }

    /// Record how turn `id` ended, and tell whoever waits for it.
    fn settle_turn(&mut self, id: u64, end: TurnEnd) {
        let now = self.now_ms();
        let turns = &mut self.conversation.turns;
        turns.ended = true;
        let Some(running) = turns.running.take_if(|turn| turn.id == id) else {
            return;
        };
        let document = self.conversation.document_mut();
        let pause = end.pause();
        let outcome = TurnOutcome::from(&end);
        let cancelled_by = match end {
            TurnEnd::Cancelled { by } => by,
            _ => None,
        };
        let turn = document.turn_finished(id, outcome, pause, cancelled_by, now, running.answer);
        // Without it, dropping the reply tells whoever waits.
        let Some(turn) = turn else {
            return;
        };
        let state = turn.state(|index| document.answer_text(index));
        running
            .reply
            .settle(state.unwrap_or_else(|error| SubmissionState::Failed { error }));
        if let Some(summary) = turn.end {
            self.clients.observations.ended(summary);
        }
    }

    /// Retire the active identity after the final history was applied and Lua
    /// heard of the end. A queued continuation defers completion.
    pub(super) fn retire_turn(&mut self, end: TurnEnd) {
        let turns = &mut self.conversation.turns;
        let Some(id) = turns.active.take() else {
            return;
        };
        let complete = end == TurnEnd::Complete;
        self.settle_turn(id, end);
        self.finish_scope(Scope::Turn(id), complete);
    }

    pub(super) fn finish_scope(&mut self, scope: Scope, succeeded: bool) -> bool {
        if !self
            .core
            .session_control
            .finish(self.conversation.id(), scope)
        {
            return false;
        }
        if !succeeded || !self.completion_can_apply() {
            self.warn_completion_skipped();
            return false;
        }
        self.conversation.document_mut().set_completed(true);
        true
    }

    pub(super) fn warn_completion_skipped(&mut self) {
        self.notify_warn(
            "session completion not applied: the work failed or more work is pending".into(),
        );
    }

    /// Records how the turn ended - how long it ran, how fast, whether it was
    /// interrupted - and its context reading, so a rewind restores them.
    /// Combines engine measurements with the elapsed time the session saw.
    pub(super) fn record_turn_meta(&mut self, local: TurnMeta) {
        let turns = &mut self.conversation.turns;
        let context_tokens_updated = std::mem::take(&mut turns.context_updated);
        let local_tps = local.display_tps.or_else(|| self.working.display_tps());
        let mut meta = match turns.meta.take() {
            Some(engine) => TurnMeta {
                elapsed_ms: local.elapsed_ms,
                avg_tps: engine.avg_tps.or(local.avg_tps),
                display_tps: engine.display_tps.or(local_tps),
                interrupted: engine.interrupted || local.interrupted,
            },
            None => TurnMeta {
                display_tps: local_tps,
                ..local
            },
        };
        meta.display_tps = meta.display_tps.or(meta.avg_tps);
        let document = self.conversation.document_mut();
        let history_len = document.history_len();
        document.apply_turn_state(TurnStateMutation::Finish {
            history_len,
            meta,
            update_context_token_history_len: context_tokens_updated,
        });
    }

    /// Return unread steers to the queue and publish the outcome to Lua. The
    /// pause must be visible before the signal is delivered.
    pub fn record_turn_end(&mut self, end: &TurnEnd) {
        self.conversation.queue.settle_turn();
        let turns = &mut self.conversation.turns;
        turns.pause = end.pause();
        let (kind, retry_at_ms) = match *end {
            TurnEnd::Errored { kind, retry_at_ms } => (kind, retry_at_ms),
            _ => (None, None),
        };
        let cancelled = turns.pause.is_some();
        turns.continuation = None;
        if !cancelled || is_resumable_turn_error(kind) {
            turns.offer_continuation();
        }
        let signal = signals::TurnEnd {
            cancelled,
            continuation_token: turns.continuation,
            error_kind: kind.map(|kind| kind.as_str().to_owned()),
            retry_at_ms,
        };
        self.core.signals.emit_dyn("turn_end", Rc::new(signal));
    }

    /// Tells Lua the engine finished the turn.
    pub(super) fn announce_complete(&mut self, meta: Option<TurnMeta>) {
        let meta = meta.unwrap_or(TurnMeta {
            elapsed_ms: 0,
            avg_tps: None,
            display_tps: None,
            interrupted: false,
        });
        self.core.signals.emit_dyn("turn_complete", Rc::new(meta));
    }

    /// Tells Lua the turn failed with `message`.
    pub(super) fn announce_error(&mut self, message: &str) {
        let message = message.to_owned();
        self.core
            .signals
            .emit_dyn("turn_error", Rc::new(signals::TurnError { message }));
    }
}

pub use smelt_control::Outcome as TurnOutcome;

impl From<&TurnEnd> for TurnOutcome {
    fn from(end: &TurnEnd) -> Self {
        match end {
            TurnEnd::Complete => Self::Complete,
            TurnEnd::Cancelled { .. } => Self::Cancelled,
            TurnEnd::Errored { .. } | TurnEnd::NotStarted => Self::Failed,
        }
    }
}

/// The terminal outcome of a submitted turn, including retry information.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnEnd {
    Complete,
    /// `by` is unknown for a turn that made way for another message
    /// or a restart.
    Cancelled {
        by: Option<Actor>,
    },
    /// The request failed before the engine accepted it.
    NotStarted,
    Errored {
        kind: Option<protocol::ModelErrorKind>,
        retry_at_ms: Option<u64>,
    },
}

impl TurnEnd {
    /// The turn failed, for a reason that no kind names.
    pub(super) const FAILED: Self = Self::Errored {
        kind: None,
        retry_at_ms: None,
    };

    fn pause(&self) -> Option<TurnPause> {
        let (kind, retry_at_ms) = match *self {
            Self::Complete => return None,
            Self::NotStarted => (None, None),
            Self::Cancelled { .. } => (Some(protocol::ModelErrorKind::Cancelled), None),
            Self::Errored { kind, retry_at_ms } => (kind, retry_at_ms),
        };
        Some(TurnPause { kind, retry_at_ms })
    }
}

pub(crate) fn is_resumable_turn_error(kind: Option<protocol::ModelErrorKind>) -> bool {
    matches!(
        kind,
        Some(protocol::ModelErrorKind::Quota | protocol::ModelErrorKind::RateLimited)
    )
}
