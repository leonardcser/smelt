//! In-process control. No implicit executor, persistence, or permission policy.
use crate::agent::Progress;
use crate::{
    Agent, Control, Conversation, ConversationState, ModelError, Outcome, StartTurnInput, SteerId,
};
use std::collections::VecDeque;
use std::future::Future;
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::{mpsc, watch, OwnedSemaphorePermit, Semaphore};

/// A capability for exactly one turn. It cannot affect a subsequent turn.
#[derive(Clone)]
pub struct TurnHandle {
    id: u64,
    commands: mpsc::UnboundedSender<Control>,
}

impl TurnHandle {
    pub(crate) fn new(id: u64) -> (Self, smelt_kernel::Controls) {
        let (commands, rx) = mpsc::unbounded_channel();
        (Self { id, commands }, rx)
    }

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

/// A snapshot of one submission, independent of the session's active turn.
#[derive(Clone)]
pub enum SubmissionState {
    Queued,
    Running(TurnHandle),
    Complete(Arc<Outcome>),
    Withdrawn,
    DriverStopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitError {
    Withdrawn,
    DriverStopped,
}

impl std::fmt::Display for WaitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Withdrawn => "submission withdrawn before it started",
            Self::DriverStopped => "session driver stopped before delivering an outcome",
        })
    }
}
impl std::error::Error for WaitError {}

/// Cloneable access to one submission. Dropping it never cancels work.
#[derive(Clone)]
pub struct Receipt {
    state: watch::Receiver<SubmissionState>,
    queue: Weak<Mutex<VecDeque<Queued>>>,
}

impl Receipt {
    pub fn state(&self) -> SubmissionState {
        let closed = self.state.has_changed().is_err();
        let state = self.state.borrow().clone();
        if closed && matches!(state, SubmissionState::Queued | SubmissionState::Running(_)) {
            return SubmissionState::DriverStopped;
        }
        state
    }

    /// Withdraw queued work or request cancellation of exactly this turn.
    /// A running turn still delivers its outcome, even if interrupted.
    pub fn cancel(&self) -> bool {
        if let Some(queue) = self.queue.upgrade() {
            let mut pending = queue.lock().unwrap();
            if let Some(index) = pending
                .iter()
                .position(|job| job.reply.subscribe().same_channel(&self.state))
            {
                let job = pending.remove(index).unwrap();
                drop(pending);
                drop(job.slot);
                job.reply.send_replace(SubmissionState::Withdrawn);
                return true;
            }
        }
        matches!(self.state(), SubmissionState::Running(turn) if turn.cancel())
    }

    pub async fn wait(&self) -> Result<Arc<Outcome>, WaitError> {
        let mut rx = self.state.clone();
        loop {
            match &*rx.borrow_and_update() {
                SubmissionState::Complete(outcome) => return Ok(outcome.clone()),
                SubmissionState::Withdrawn => return Err(WaitError::Withdrawn),
                SubmissionState::DriverStopped => return Err(WaitError::DriverStopped),
                _ => {}
            }
            rx.changed().await.map_err(|_| WaitError::DriverStopped)?;
        }
    }
}

/// Removing an input releases its capacity, even while the driver is busy.
struct Queued {
    input: StartTurnInput,
    reply: watch::Sender<SubmissionState>,
    slot: OwnedSemaphorePermit,
}

/// Only the driver owns the inbox. Session handles keep the wake channel
/// open, and receipts keep neither alive.
struct Inbox {
    queue: Arc<Mutex<VecDeque<Queued>>>,
    slots: Arc<Semaphore>,
    wake: mpsc::Receiver<()>,
}

impl Inbox {
    async fn next(&mut self, id: u64) -> Option<(Queued, TurnHandle, smelt_kernel::Controls)> {
        loop {
            // Publish the running handle under the same lock as withdrawal.
            if let Some(job) = self.queue.lock().unwrap().pop_front() {
                let (handle, controls) = TurnHandle::new(id);
                job.reply
                    .send_replace(SubmissionState::Running(handle.clone()));
                return Some((job, handle, controls));
            }
            self.wake.recv().await?;
        }
    }
}

impl Drop for Inbox {
    fn drop(&mut self) {
        // Wake every blocked submitter, even if earlier waiters never poll again.
        self.slots.close();
    }
}

struct State {
    active: Option<TurnHandle>,
    progress: Progress,
}

/// Shareable input to a serial conversation. The driver owns the history.
#[derive(Clone)]
pub struct Session {
    agent: Arc<Agent>,
    session_id: Arc<str>,
    queue: Weak<Mutex<VecDeque<Queued>>>,
    slots: Arc<Semaphore>,
    wake: mpsc::Sender<()>,
    state: watch::Receiver<State>,
}

impl Session {
    /// Share one agent across independent sessions. The supplied ID identifies
    /// both turns and side questions to the provider and observers.
    pub fn new(
        agent: Arc<Agent>,
        session_id: impl Into<Arc<str>>,
    ) -> (Self, impl Future<Output = Option<Arc<Outcome>>>) {
        Self::from_state(agent, session_id, ConversationState::default())
    }

    /// Resume a conversation with an explicit ID on a shared agent.
    pub fn from_state(
        agent: Arc<Agent>,
        session_id: impl Into<Arc<str>>,
        state: ConversationState,
    ) -> (Self, impl Future<Output = Option<Arc<Outcome>>>) {
        let session_id = session_id.into();
        let progress = Progress::from(state);
        let (wake, rx) = mpsc::channel(1);
        let mut inbox = Inbox {
            queue: Arc::default(),
            slots: Arc::new(Semaphore::new(crate::queue::MAX_QUEUED_MESSAGES)),
            wake: rx,
        };
        let (updates, state) = watch::channel(State {
            active: None,
            progress: progress.clone(),
        });
        let session = Session {
            agent: agent.clone(),
            session_id: session_id.clone(),
            queue: Arc::downgrade(&inbox.queue),
            slots: inbox.slots.clone(),
            wake,
            state,
        };
        let driver = async move {
            let mut conversation = Conversation::new(&agent, &session_id, progress);
            while let Some((job, handle, controls)) =
                inbox.next(conversation.progress.turns + 1).await
            {
                drop(job.slot);
                updates.send_modify(|state| {
                    state.progress.turns = handle.id();
                    state.active = Some(handle);
                });
                let outcome = conversation.send_with(job.input, controls).await.clone();
                updates.send_replace(State {
                    active: None,
                    progress: conversation.progress.clone(),
                });
                job.reply.send_replace(SubmissionState::Complete(outcome));
            }
            conversation.progress.last
        };
        (session, driver)
    }

    /// Backpressure applies only until admission. Dropping the receipt is fire-and-forget.
    /// If the driver is gone, the error contains the original input.
    pub async fn submit(
        &self,
        input: impl Into<StartTurnInput>,
    ) -> Result<Receipt, mpsc::error::SendError<StartTurnInput>> {
        let input = input.into();
        let Ok(slot) = self.slots.clone().acquire_owned().await else {
            return Err(mpsc::error::SendError(input));
        };
        let Some(queue) = self.queue.upgrade() else {
            return Err(mpsc::error::SendError(input));
        };
        let (reply, state) = watch::channel(SubmissionState::Queued);
        queue
            .lock()
            .unwrap()
            .push_back(Queued { input, reply, slot });
        // A single outstanding wake covers every queued input.
        let _ = self.wake.try_send(());
        Ok(Receipt {
            state,
            queue: self.queue.clone(),
        })
    }

    pub fn active(&self) -> Option<TurnHandle> {
        if self.wake.is_closed() {
            return None;
        }
        self.state.borrow().active.clone()
    }

    /// The most recently settled turn, including interrupted turns.
    pub fn last(&self) -> Option<Arc<Outcome>> {
        self.state.borrow().progress.last.clone()
    }

    /// Copy settled history and the last issued ID, including any active turn's ID.
    pub fn snapshot(&self) -> ConversationState {
        let progress = self.state.borrow().progress.clone();
        progress.snapshot()
    }

    /// Read the last settled history without waiting for or changing the active turn.
    pub fn ask(
        &self,
        question: impl Into<String>,
    ) -> impl Future<Output = Result<String, ModelError>> + '_ {
        let progress = self.state.borrow().progress.clone();
        self.agent
            .ask_in(&self.session_id, progress.history(), question)
    }
}
