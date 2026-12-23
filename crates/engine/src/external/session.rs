//! What every external agent session shares with the engine: the channels it
//! talks to the host through, the work state the host last heard of, and the
//! MCP tools smelt offers it.

use super::{emit_failure, Failure};
use crate::{task, EngineConfig, EngineEventSender, HostCallSender};
use protocol::{EngineEvent, StartTurnInput, SteerId, TurnEvent, UiCommand};
use std::time::Instant;
use tokio::sync::mpsc;

/// Input for the open turn that waits for the agent to take it: a steer of
/// the host, which it may withdraw, or a note about the session.
pub(crate) struct Followup {
    pub(crate) steer: Option<SteerId>,
    pub(crate) input: StartTurnInput,
}

pub(crate) struct ExternalSession<'a> {
    pub(crate) config: &'a mut EngineConfig,
    pub(crate) mcp_tools: &'a dyn smelt_kernel::Tools,
    pub(crate) commands: &'a mut mpsc::UnboundedReceiver<UiCommand>,
    pub(crate) tx: &'a EngineEventSender,
    pub(crate) host: &'a HostCallSender,
    client: &'a smelt_llm::ProviderClient,
    pub(crate) background: &'a task::BackgroundTasks,
    /// A command for the engine to run once the session ends, such as a
    /// turn of another session.
    pub(crate) next_command: &'a mut Option<UiCommand>,
    id: String,
    /// The `working` state last reported to the host, while the agent's
    /// process is announced.
    reported: Option<bool>,
}

impl<'a> ExternalSession<'a> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        id: String,
        config: &'a mut EngineConfig,
        mcp_tools: &'a dyn smelt_kernel::Tools,
        commands: &'a mut mpsc::UnboundedReceiver<UiCommand>,
        tx: &'a EngineEventSender,
        host: &'a HostCallSender,
        client: &'a smelt_llm::ProviderClient,
        background: &'a task::BackgroundTasks,
        next_command: &'a mut Option<UiCommand>,
    ) -> Self {
        Self {
            config,
            mcp_tools,
            commands,
            tx,
            host,
            client,
            background,
            next_command,
            id,
            reported: None,
        }
    }

    /// Events scoped to the session, which reach the host outside a turn.
    pub(crate) fn session_tx(&self) -> EngineEventSender {
        self.tx.for_native_session(&self.id)
    }

    /// Events of the open turn go to the plain channel. Outside a turn they
    /// must be session-scoped to reach the frontend.
    pub(crate) fn live_tx(&self, turn_open: bool) -> EngineEventSender {
        if turn_open {
            self.tx.clone()
        } else {
            self.session_tx()
        }
    }

    /// Tells the host the agent's process runs, and whether it is `working`.
    pub(crate) fn report(&mut self, working: bool) {
        if self.reported != Some(working) {
            self.reported = Some(working);
            let _ = self.tx.send(EngineEvent::NativeSessionState {
                session_id: self.id.clone(),
                active: true,
                working,
            });
        }
    }

    /// The host forgot the session's work state, as it does with a turn it
    /// ended, so the next report repeats it.
    pub(crate) fn forget_report(&mut self) {
        self.reported = None;
    }

    /// Every announced process ends with this report. The host ignores the
    /// reports of a session it ended until this one arrives.
    pub(crate) fn report_released(&mut self) {
        self.reported = None;
        let _ = self.tx.send(EngineEvent::NativeSessionState {
            session_id: self.id.clone(),
            active: false,
            working: false,
        });
    }

    /// Drops the steers of `ids` from the `followups` of turn `turn_id`.
    pub(crate) fn withdraw(
        &self,
        turn_id: Option<u64>,
        followups: &mut Vec<Followup>,
        ids: &[SteerId],
    ) {
        let withdrawn = followups
            .extract_if(.., |followup| {
                followup.steer.is_some_and(|id| ids.contains(&id))
            })
            .filter_map(|followup| followup.steer)
            .collect();
        self.withdrawn(turn_id, withdrawn);
    }

    /// Tells the host the steers of `ids` never join the conversation.
    pub(crate) fn withdrawn(&self, turn_id: Option<u64>, ids: Vec<SteerId>) {
        if let Some(turn_id) = turn_id.filter(|_| !ids.is_empty()) {
            let _ = self.tx.send(TurnEvent::Withdrawn { turn_id, ids }.into());
        }
    }

    /// Reports turn `turn_id`, which `started` then, complete.
    pub(crate) fn completed(&self, turn_id: u64, started: Instant, interrupted: bool) {
        let elapsed = self
            .config
            .clock
            .instant_now()
            .saturating_duration_since(started);
        let _ = self.tx.send(
            TurnEvent::TurnComplete {
                turn_id,
                history: None,
                meta: Some(protocol::TurnMeta {
                    elapsed_ms: elapsed.as_millis().min(u64::MAX as u128) as u64,
                    interrupted,
                    avg_tps: None,
                    display_tps: None,
                }),
            }
            .into(),
        );
    }

    /// Ends the session: reports how the open `turn` (its ID and when it
    /// started) ended, then that the process stopped when one was `released`.
    /// The outcome comes first, since the host drops a session's events once
    /// it ends. Without a turn, a failure is the session's.
    pub(crate) fn end(
        mut self,
        turn: Option<(u64, Instant)>,
        error: Option<Failure>,
        released: bool,
    ) {
        match (turn, error) {
            (Some((turn_id, started)), None) => self.completed(turn_id, started, true),
            (Some(_), Some(failure)) => emit_failure(self.tx, failure),
            (None, Some(failure)) => emit_failure(&self.session_tx(), failure),
            (None, None) => {}
        }
        if released {
            self.report_released();
        }
    }

    pub(crate) fn background_ctx(&self) -> task::BackgroundCtx<'_> {
        task::BackgroundCtx {
            config: self.config,
            client: self.client,
            mcp_tools: self.mcp_tools,
            event_tx: self.tx,
            host_tx: self.host,
            background: self.background,
        }
    }

    /// Runs a command that needs no agent, such as a helper request.
    pub(crate) fn background(&self, command: UiCommand) {
        task::dispatch_background_cmd(command, &self.background_ctx());
    }
}
