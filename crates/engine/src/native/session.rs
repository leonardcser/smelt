//! What every native agent session shares with the engine: the channels it
//! talks to the host through, the work state the host last heard of, and the
//! dispatcher turn smelt's tools run in.

use super::{emit_complete, emit_failure, Failure};
use crate::{agent, EngineConfig, EngineEventSender, HostCallSender};
use protocol::{EngineEvent, UiCommand};
use smelt_provider::CancellationToken;
use std::time::Duration;
use tokio::sync::mpsc;

pub(crate) struct Session<'a> {
    pub(crate) config: &'a mut EngineConfig,
    pub(crate) dispatcher: &'a dyn crate::tools::ToolDispatcher,
    pub(crate) commands: &'a mut mpsc::UnboundedReceiver<UiCommand>,
    pub(crate) tx: &'a EngineEventSender,
    pub(crate) host: &'a HostCallSender,
    client: &'a reqwest::Client,
    pub(crate) bg_cancel: &'a CancellationToken,
    /// A command for the engine to run once the session ends, such as a
    /// turn of another session.
    pub(crate) next_command: &'a mut Option<UiCommand>,
    id: String,
    /// The `working` state last reported to the host, while the agent's
    /// process is announced.
    reported: Option<bool>,
    /// The turn smelt's tools run in.
    dispatcher_turn: Option<u64>,
}

impl<'a> Session<'a> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        id: String,
        config: &'a mut EngineConfig,
        dispatcher: &'a dyn crate::tools::ToolDispatcher,
        commands: &'a mut mpsc::UnboundedReceiver<UiCommand>,
        tx: &'a EngineEventSender,
        host: &'a HostCallSender,
        client: &'a reqwest::Client,
        bg_cancel: &'a CancellationToken,
        next_command: &'a mut Option<UiCommand>,
    ) -> Self {
        Self {
            config,
            dispatcher,
            commands,
            tx,
            host,
            client,
            bg_cancel,
            next_command,
            id,
            reported: None,
            dispatcher_turn: None,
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

    /// Runs smelt's tools in turn `turn_id` from now on.
    pub(crate) fn begin_turn(&mut self, turn_id: u64) {
        self.dispatcher.begin_turn(turn_id);
        if let Some(previous) = self.dispatcher_turn.replace(turn_id) {
            self.dispatcher.end_turn(previous);
        }
    }

    /// Ends the session: reports how the open `turn` (its ID and how long it
    /// ran) ended, then that the process stopped when one was `released`.
    /// The outcome comes first, since the host drops a session's events once
    /// it ends. Without a turn, a failure is the session's.
    pub(crate) fn end(
        mut self,
        turn: Option<(u64, Duration)>,
        error: Option<Failure>,
        released: bool,
    ) {
        match (turn, error) {
            (Some((turn_id, elapsed)), None) => emit_complete(self.tx, turn_id, elapsed, true),
            (Some(_), Some(failure)) => emit_failure(self.tx, failure),
            (None, Some(failure)) => emit_failure(&self.session_tx(), failure),
            (None, None) => {}
        }
        if released {
            self.report_released();
        }
        if let Some(turn_id) = self.dispatcher_turn {
            self.dispatcher.end_turn(turn_id);
        }
    }

    pub(crate) fn background_ctx(&self) -> agent::BackgroundCtx<'_> {
        agent::BackgroundCtx {
            config: self.config,
            http_client: self.client,
            dispatcher: self.dispatcher,
            event_tx: self.tx,
            host_tx: self.host,
            bg_cancel: self.bg_cancel.clone(),
        }
    }

    /// Runs a command that needs no agent, such as a helper request.
    pub(crate) fn background(&self, command: UiCommand) {
        agent::dispatch_background_cmd(command, &self.background_ctx());
    }
}
