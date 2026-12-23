//! One turn of an agent, and the handle that controls it.
use crate::{Agent, Control, Outcome, StartTurnInput, SteerId};
use protocol::{HistoryItem, TurnEvent};
use smelt_kernel::Turn;
use smelt_llm::CancellationToken;
use std::future::Future;
use tokio::sync::mpsc;

/// A turn that has not started. It owns its agent, so it can outlive it.
pub struct TurnRequest<'a> {
    agent: Agent,
    id: u64,
    input: StartTurnInput,
    history: Vec<HistoryItem>,
    cancel: CancellationToken,
    observers: Vec<ScopedObserver<'a>>,
}

type ScopedObserver<'a> = Box<dyn FnMut(&TurnEvent) + Send + 'a>;

impl<'a> TurnRequest<'a> {
    pub(crate) fn new(agent: Agent, input: StartTurnInput) -> Self {
        Self {
            agent,
            id: 1,
            input,
            history: Vec::new(),
            cancel: CancellationToken::new(),
            observers: Vec::new(),
        }
    }
    /// Observe only this turn. The callback may borrow local state until `run` returns.
    pub fn on_event(mut self, observer: impl FnMut(&TurnEvent) + Send + 'a) -> Self {
        self.observers.push(Box::new(observer));
        self
    }
    /// Identifies the turn to tools, hooks and observers (defaults to 1).
    pub fn turn_id(mut self, id: u64) -> Self {
        self.id = id;
        self
    }
    /// The conversation so far. [`Outcome::history`] returns it with this turn.
    pub fn history(mut self, history: Vec<HistoryItem>) -> Self {
        self.history = history;
        self
    }
    pub fn cancel(mut self, cancel: CancellationToken) -> Self {
        self.cancel = cancel;
        self
    }
    /// Split execution from control. The caller drives the future; no task is spawned.
    pub fn controlled(self) -> (impl Future<Output = Outcome> + 'a, TurnHandle) {
        let (commands, controls) = mpsc::unbounded_channel();
        let handle = TurnHandle {
            id: self.id,
            commands,
        };
        (self.run_with(controls), handle)
    }

    pub async fn run(self) -> Outcome {
        self.controlled().0.await
    }

    async fn run_with(self, mut controls: smelt_kernel::Controls) -> Outcome {
        let agent = self.agent;
        let turn = Turn {
            turn_id: self.id,
            history: self.history,
            budget: agent.budget,
            require_terminal_tool: agent.require_terminal_tool,
            compaction: agent.compaction.clone(),
            cancel: self.cancel,
            ..Turn::new(agent.settings.clone(), self.input)
        };
        let events = agent
            .observers
            .scoped(&turn.settings.session_id, Some(turn.turn_id));
        let observers = std::sync::Mutex::new(self.observers);
        let dispatch = |event: TurnEvent| {
            for observer in observers.lock().unwrap().iter_mut() {
                observer(&event);
            }
            events(event);
        };
        smelt_kernel::run(turn, agent.services(&dispatch), &mut controls).await
    }
}

/// A capability for exactly one turn. It cannot affect a subsequent turn.
#[derive(Clone)]
pub struct TurnHandle {
    id: u64,
    commands: mpsc::UnboundedSender<Control>,
}

impl TurnHandle {
    pub fn id(&self) -> u64 {
        self.id
    }

    /// True means queued, not applied. Observe turn events for acknowledgments.
    pub fn send(&self, control: Control) -> bool {
        self.commands.send(control).is_ok()
    }

    pub fn cancel(&self) -> bool {
        self.send(Control::Cancel)
    }

    /// Assign a unique ID within this turn. Keep the input until `Steered`.
    pub fn steer(&self, id: SteerId, input: impl Into<StartTurnInput>) -> bool {
        self.send(Control::Steer {
            id,
            input: input.into(),
        })
    }

    pub fn withdraw(&self, ids: Vec<SteerId>) -> bool {
        self.send(Control::Withdraw(ids))
    }
}
