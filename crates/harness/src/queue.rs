//! Input waiting for the next model request or the next turn. The client
//! keeps its own payload (for example, editor state for a withdrawn input).

use protocol::{StartTurnInput, SteerId};
use std::collections::VecDeque;

pub const MAX_QUEUED_MESSAGES: usize = 64;

/// What to do with input intended for the next model request.
pub enum RequestRoute {
    Steer,
    WaitForRetry,
    NextTurn,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueStage {
    Request,
    Turn,
}

impl QueueStage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Request => "request",
            Self::Turn => "turn",
        }
    }

    pub fn from_command_target(target: smelt_core::lua::CommandQueueTarget) -> Self {
        match target {
            smelt_core::lua::CommandQueueTarget::Request => Self::Request,
            smelt_core::lua::CommandQueueTarget::Turn => Self::Turn,
        }
    }
}

impl From<QueueStage> for smelt_core::lua::CommandQueueTarget {
    fn from(stage: QueueStage) -> Self {
        match stage {
            QueueStage::Request => Self::Request,
            QueueStage::Turn => Self::Turn,
        }
    }
}

/// Only the first input in dispatch order can start a turn.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum QueueFront {
    Empty,
    Preparing,
    Ready,
}

/// A client may queue an input that can start a turn but cannot join one.
pub trait QueueInput {
    /// An input still being prepared holds its position without being sent.
    fn is_ready(&self) -> bool;
    fn can_queue_for_request(&self) -> bool;
    fn steer_input(&self) -> Option<StartTurnInput>;
}

struct Request<T> {
    id: SteerId,
    input: T,
    steered: bool,
}

struct Returning<T> {
    stage: QueueStage,
    input: T,
    awaiting: Option<SteerId>,
}

/// An input steered into a turn belongs to the engine until it commits or
/// withdraws it. Turn end returns any still unanswered inputs to the queue.
pub struct InputQueue<T> {
    requests: VecDeque<Request<T>>,
    turns: VecDeque<T>,
    returning: VecDeque<Returning<T>>,
    next_steer: u64,
}

impl<T> Default for InputQueue<T> {
    fn default() -> Self {
        Self {
            requests: VecDeque::new(),
            turns: VecDeque::new(),
            returning: VecDeque::new(),
            next_steer: 0,
        }
    }
}

/// All requests become turns, keeping their order ahead of later turns.
#[must_use = "an interrupted queue must be restored"]
pub struct InterruptedQueue<T>(VecDeque<T>);

/// Keep both the queue's order and its allocation.
fn take_matching<T>(
    queue: &mut VecDeque<T>,
    matches: impl Fn(&T) -> bool,
    mut take: impl FnMut(T),
) {
    for _ in 0..queue.len() {
        let entry = queue.pop_front().expect("one pass over original entries");
        if matches(&entry) {
            take(entry);
        } else {
            queue.push_back(entry);
        }
    }
}

impl<T: QueueInput> InputQueue<T> {
    /// Includes withdrawals that have not yet returned to the client.
    pub fn len(&self) -> usize {
        self.requests.len() + self.turns.len() + self.returning.len()
    }

    /// Whether no input waits for the agent. Withdrawals wait for the client.
    pub fn is_empty(&self) -> bool {
        self.front() == QueueFront::Empty
    }

    pub fn pending(&self) -> impl Iterator<Item = (QueueStage, &T)> {
        self.returning
            .iter()
            .map(|entry| (entry.stage, &entry.input))
            .chain(
                self.requests
                    .iter()
                    .map(|entry| (QueueStage::Request, &entry.input)),
            )
            .chain(self.turns.iter().map(|input| (QueueStage::Turn, input)))
    }

    pub fn front(&self) -> QueueFront {
        let next = self
            .requests
            .front()
            .map(|entry| &entry.input)
            .or_else(|| self.turns.front());
        match next {
            None => QueueFront::Empty,
            Some(input) if input.is_ready() => QueueFront::Ready,
            Some(_) => QueueFront::Preparing,
        }
    }

    /// Finish or discard preparations in place. Never touch an input already
    /// handed to the engine or withdrawn by the user.
    pub fn update_preparing(&mut self, mut keep: impl FnMut(&mut T) -> bool) {
        self.requests
            .retain_mut(|entry| entry.input.is_ready() || keep(&mut entry.input));
        self.turns
            .retain_mut(|input| input.is_ready() || keep(input));
    }

    pub fn request_ids(&self) -> impl ExactSizeIterator<Item = SteerId> + '_ {
        self.requests.iter().map(|entry| entry.id)
    }

    pub fn has_request(&self) -> bool {
        !self.requests.is_empty()
    }

    pub fn front_turn_is_request(&self) -> bool {
        self.turns
            .front()
            .is_some_and(QueueInput::can_queue_for_request)
    }

    pub fn clear(&mut self) -> bool {
        let changed = !self.is_empty() || !self.returning.is_empty();
        self.requests.clear();
        self.turns.clear();
        self.returning.clear();
        changed
    }

    fn request(&mut self, input: T) -> Request<T> {
        self.next_steer += 1;
        Request {
            id: SteerId::new(self.next_steer),
            input,
            steered: false,
        }
    }

    pub fn try_push(&mut self, stage: QueueStage, input: T) -> bool {
        if self.len() >= MAX_QUEUED_MESSAGES {
            return false;
        }
        match stage {
            QueueStage::Turn => self.turns.push_back(input),
            QueueStage::Request if input.can_queue_for_request() => {
                let entry = self.request(input);
                self.requests.push_back(entry);
            }
            QueueStage::Request => return false,
        }
        true
    }

    pub fn promote_turn_to_request(&mut self) -> bool {
        if !self.front_turn_is_request() {
            return false;
        }
        let Some(input) = self.turns.pop_front() else {
            return false;
        };
        let entry = self.request(input);
        self.requests.push_back(entry);
        true
    }

    /// Issue each steer once per turn, retaining the original until acknowledged.
    pub fn steer_requests(&mut self) -> Vec<(SteerId, StartTurnInput)> {
        self.requests
            .iter_mut()
            .take_while(|entry| entry.input.is_ready())
            .filter(|entry| !entry.steered)
            .filter_map(|entry| {
                let input = entry.input.steer_input()?;
                entry.steered = true;
                Some((entry.id, input))
            })
            .collect()
    }

    pub fn pop_next_for_turn(&mut self) -> Option<(QueueStage, T)> {
        if self.front() != QueueFront::Ready {
            return None;
        }
        self.requests
            .pop_front()
            .map(|entry| (QueueStage::Request, entry.input))
            .or_else(|| {
                self.turns
                    .pop_front()
                    .map(|input| (QueueStage::Turn, input))
            })
    }

    /// Restore an input whose submission failed, before anything queued since.
    pub fn push_front(&mut self, stage: QueueStage, input: T) {
        match stage {
            QueueStage::Request => {
                let request = self.request(input);
                self.requests.push_front(request);
            }
            QueueStage::Turn => self.turns.push_front(input),
        }
    }

    /// A commit may win the race against a withdrawal. It must never be
    /// returned to the client as unsent input as well.
    pub fn steered(&mut self, ids: &[SteerId]) -> Vec<T> {
        let mut committed = Vec::new();
        take_matching(
            &mut self.returning,
            |entry| entry.awaiting.is_some_and(|id| ids.contains(&id)),
            |entry| committed.push(entry.input),
        );
        take_matching(
            &mut self.requests,
            |entry| ids.contains(&entry.id),
            |entry| committed.push(entry.input),
        );
        committed
    }

    pub fn withdrawn(&mut self, ids: &[SteerId]) {
        for entry in &mut self.returning {
            if entry.awaiting.is_some_and(|id| ids.contains(&id)) {
                entry.awaiting = None;
            }
        }
    }

    pub fn settle_turn(&mut self) {
        for entry in &mut self.requests {
            entry.steered = false;
        }
        for entry in &mut self.returning {
            entry.awaiting = None;
        }
    }

    /// Withdraw all queued input. The client sends the returned IDs to the engine.
    pub fn withdraw_all(&mut self) -> Vec<SteerId> {
        let mut ids = Vec::new();
        for entry in self.requests.drain(..) {
            let awaiting = entry.steered.then_some(entry.id);
            ids.extend(awaiting);
            self.returning.push_back(Returning {
                stage: QueueStage::Request,
                input: entry.input,
                awaiting,
            });
        }
        self.returning
            .extend(self.turns.drain(..).map(|input| Returning {
                stage: QueueStage::Turn,
                input,
                awaiting: None,
            }));
        ids
    }

    /// Restore in submission order only once all withdrawals are settled.
    pub fn take_returned(&mut self) -> Vec<T> {
        if self.returning.iter().any(|entry| entry.awaiting.is_some()) {
            return Vec::new();
        }
        self.returning.drain(..).map(|entry| entry.input).collect()
    }

    pub fn take_for_interrupt(&mut self) -> InterruptedQueue<T> {
        let mut turns: VecDeque<_> = self.requests.drain(..).map(|entry| entry.input).collect();
        turns.append(&mut self.turns);
        InterruptedQueue(turns)
    }

    pub fn restore_interrupted(&mut self, interrupted: InterruptedQueue<T>) -> bool {
        let InterruptedQueue(mut turns) = interrupted;
        if turns.is_empty() {
            return false;
        }
        turns.append(&mut self.turns);
        self.turns = turns;
        true
    }
}
