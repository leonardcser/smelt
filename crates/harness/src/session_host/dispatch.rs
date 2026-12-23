//! The synchronous part of a session. Both a frame-driven UI and an async
//! client must commit history before announcing completion to Lua.

use super::{turn, SessionFrontend};
use protocol::{EngineEvent, HistoryDelta, SteerId, TurnEvent};

pub enum HistoryChange<'a> {
    Append,
    Replace,
    Steered(&'a [SteerId]),
    Final,
}

/// A native process can report work between turns. Its events belong to the
/// open conversation, not to the turn that happens to be running on receipt.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Turn,
    NativeSession,
}

/// What remains for the host after the session has applied an event.
pub enum Progress {
    Consumed,
    Present,
    ContextUpdated,
    History { assistant_output: bool },
    End(turn::TurnEnd),
}

/// The history sink may move items into a transcript or retain the delta for
/// a downstream client. It runs once, only for events of the current turn.
pub fn advance<F: SessionFrontend, E>(
    host: &mut F,
    origin: Origin,
    event: &mut EngineEvent,
    commit: impl FnOnce(&mut F, HistoryChange<'_>, &mut HistoryDelta) -> Result<(), E>,
) -> Result<Progress, E> {
    use EngineEvent::Turn;
    let active = host.runtime().turns.active_id();
    if let (Origin::Turn, Some(turn), Turn(ev)) = (origin, active, &*event) {
        host.runtime().observations.observe(turn, ev);
    }
    // The sink may move items out of a delta. Keep only this turn's reply
    // before committing it, and release it only after a successful finish.
    let commit = |host: &mut F, change: HistoryChange<'_>, delta: &mut HistoryDelta| {
        if origin == Origin::Turn {
            host.turns().observe_reply(delta);
        }
        commit(host, change, delta)
    };
    let updated = match event {
        Turn(TurnEvent::TurnError { message, .. }) if origin == Origin::NativeSession => {
            host.error(std::mem::take(message));
            return Ok(Progress::Consumed);
        }
        Turn(TurnEvent::TurnComplete { .. }) | EngineEvent::TurnPreparationError { .. }
            if origin == Origin::NativeSession =>
        {
            return Ok(Progress::Consumed)
        }
        Turn(TurnEvent::TokenUsage(call)) => turn::record_usage(host, call),
        EngineEvent::ContextTokens { tokens } => turn::record_context(
            host,
            protocol::TokenUsage {
                context_tokens: Some(*tokens),
                ..Default::default()
            },
        ),
        Turn(
            TurnEvent::HistoryAppended { turn_id, .. }
            | TurnEvent::HistoryUpdated { turn_id, .. }
            | TurnEvent::Steered { turn_id, .. }
            | TurnEvent::Withdrawn { turn_id, .. }
            | TurnEvent::TurnComplete { turn_id, .. },
        )
        | EngineEvent::ToolExecutionCancelled { turn_id, .. }
        | EngineEvent::NativeModeChanged { turn_id, .. }
            if origin == Origin::Turn && Some(*turn_id) != active =>
        {
            return Ok(Progress::Consumed)
        }
        Turn(TurnEvent::HistoryAppended { delta, .. }) => {
            return history(host, HistoryChange::Append, delta, commit);
        }
        Turn(TurnEvent::HistoryUpdated { update, .. }) => {
            return history(host, HistoryChange::Replace, update, commit);
        }
        Turn(TurnEvent::Steered { ids, delta, .. }) => {
            commit(host, HistoryChange::Steered(ids), delta)?;
            return Ok(Progress::History {
                assistant_output: false,
            });
        }
        Turn(TurnEvent::TurnComplete { history, meta, .. }) => {
            if let Some(delta) = history {
                commit(host, HistoryChange::Final, delta)?;
            }
            host.turns().completed(meta.clone());
            turn::announce_complete(host.core(), meta.as_ref());
            let end = if host.turns().interrupted() {
                turn::TurnEnd::Cancelled
            } else {
                turn::TurnEnd::Complete
            };
            return Ok(Progress::End(end));
        }
        EngineEvent::TurnPreparationError {
            turn_id,
            session_id,
            message,
        } => {
            if Some(*turn_id) != active || *session_id != host.open_session().session().id {
                return Ok(Progress::Consumed);
            }
            turn::announce_error(host.core(), message);
            return Ok(Progress::End(turn::TurnEnd::Errored {
                kind: None,
                retry_at_ms: None,
            }));
        }
        Turn(TurnEvent::TurnError {
            message,
            kind,
            retry_at_ms,
        }) => {
            turn::announce_error(host.core(), message);
            return Ok(Progress::End(turn::TurnEnd::Errored {
                kind: *kind,
                retry_at_ms: *retry_at_ms,
            }));
        }
        EngineEvent::Shutdown { .. } => {
            return Ok(Progress::End(turn::TurnEnd::Errored {
                kind: None,
                retry_at_ms: None,
            }))
        }
        EngineEvent::ToolExecutionCancelled { invocation_id, .. } => {
            super::events::cancel_call(host, *invocation_id);
            false
        }
        _ => false,
    };
    Ok(if updated {
        Progress::ContextUpdated
    } else {
        Progress::Present
    })
}

fn history<F, E>(
    host: &mut F,
    change: HistoryChange<'_>,
    delta: &mut HistoryDelta,
    commit: impl FnOnce(&mut F, HistoryChange<'_>, &mut HistoryDelta) -> Result<(), E>,
) -> Result<Progress, E> {
    let assistant_output = delta
        .items
        .iter()
        .any(|item| matches!(item, protocol::HistoryItem::Assistant(_)));
    commit(host, change, delta)?;
    Ok(Progress::History { assistant_output })
}
