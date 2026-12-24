//! What a session runs next, whichever loop drives it.
//!
//! Every input waits in one queue. What the user typed is theirs: cancelling a
//! turn hands it back, and a failed turn holds it until they retry or move on.
//! Input from a program was accepted with a receipt, so it stays queued and
//! runs next. A provider limit holds everything a frontend can resume.
use super::turn::{is_resumable_turn_error, TurnControl};
use super::SessionFrontend;
use protocol::session::TurnPause;
use smelt_core::host::{TurnReceipt, TurnReply};
use smelt_kernel::queue::{QueueInput, QueueStage};

/// What a program submits. Commands and file references in it stay literal.
pub struct Literal {
    pub content: protocol::Content,
    pub sent_at_ms: u64,
    /// Settles with the turn it starts. Without one it steers the
    /// running turn, and starts its own only when it arrives too late.
    pub reply: Option<TurnReply>,
}

impl Literal {
    fn stage(&self) -> QueueStage {
        match self.reply {
            Some(_) => QueueStage::Turn,
            None => QueueStage::Request,
        }
    }
}

/// An input a session can queue, in the form its frontend keeps it.
pub trait SessionInput: QueueInput + From<Literal> {
    fn reply(&self) -> Option<&TurnReply>;
    /// The input as a person reads it.
    fn text(&self) -> String;
    fn sent_at_ms(&self) -> Option<u64>;
    /// Whether the session keeps its queue for a later process.
    const KEPT: bool;
    /// The input as the session keeps it.
    fn save(&self) -> Option<serde_json::Value>;
    /// What [`save`](Self::save) made of an input. A turn it starts answers
    /// `reply`.
    fn restore(saved: serde_json::Value, reply: TurnReply) -> Option<Self>;
}

/// Accept text from a program. The frontend decides when idle work starts.
pub fn submit(host: &mut impl SessionFrontend, literal: Literal) -> Result<(), String> {
    if !host.runs_turns() {
        return Err("no agent session is running".into());
    }
    if host.open_session().is_read_only() {
        return Err("session is read-only".into());
    }
    let stage = literal.stage();
    enqueue(host, stage, literal.into())
        .then_some(())
        .ok_or_else(|| "input queue full".into())
}

/// Queue an input someone sent. Accepting it moves on from a cancelled or
/// failed turn.
pub fn enqueue<F: SessionFrontend>(host: &mut F, stage: QueueStage, input: F::Input) -> bool {
    let accepted = match stage {
        QueueStage::Turn => host.runtime_mut().queue.try_push(stage, input),
        QueueStage::Request => enqueue_request(host, input),
    };
    if accepted {
        host.turns().submitted();
    }
    accepted
}

/// Queue an input for the next model request. It joins the active turn or
/// waits for a limited one to resume. Without either, it starts a turn.
pub fn enqueue_request<F: SessionFrontend>(host: &mut F, input: F::Input) -> bool {
    let joins = host.turn_takes_input() || host.runtime().turns.waits_for_limit();
    let stage = if joins {
        QueueStage::Request
    } else {
        QueueStage::Turn
    };
    let accepted = host.runtime_mut().queue.try_push(stage, input);
    if accepted {
        steer(host);
    }
    accepted
}

/// Hand the running turn every queued request it does not have yet. Before
/// the engine accepts a turn, nothing could receive them.
pub fn steer(host: &mut impl SessionFrontend) {
    if host.runtime().turns.running_id().is_none() {
        return;
    }
    for (id, input) in host.runtime_mut().queue.steer_requests() {
        TurnControl::Steer { id, input }.apply(host);
    }
}

/// Whether the outcome of the last turn keeps queued input from starting.
pub fn is_held(host: &impl SessionFrontend) -> bool {
    let runtime = host.runtime();
    let Some(TurnPause { kind, .. }) = runtime.turns.pause else {
        return false;
    };
    host.resumes_turns() && (is_resumable_turn_error(kind) || runtime.queue.returns_to_user())
}

/// Take the input that starts the next turn.
pub fn next<F: SessionFrontend>(host: &mut F) -> Option<(QueueStage, F::Input)> {
    if is_held(host) {
        return None;
    }
    host.runtime_mut().queue.pop_next_for_turn()
}

/// Cancel exactly one submission, whether it waits, prepares or runs.
pub fn withdraw(host: &mut impl SessionFrontend, receipt: &TurnReceipt) -> Result<(), String> {
    let runtime = host.runtime_mut();
    if receipt.controls(runtime.turns.active_id()) {
        host.cancel_turn();
        return Ok(());
    }
    runtime
        .queue
        .withdraw_turn(|input| input.reply().is_some_and(|reply| reply.matches(receipt)))
        .then_some(())
        .ok_or_else(|| "submission is no longer active".into())
}
