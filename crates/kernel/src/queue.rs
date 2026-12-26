//! Input waiting for the next model request or the next turn. The client
//! keeps its own payload (for example, editor state for a withdrawn input).

use protocol::{StartTurnInput, SteerId};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

pub const MAX_QUEUED_MESSAGES: usize = 64;

/// What queued input waits for: the next model request or the next turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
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
}

/// A client may queue an input that can start a turn but cannot join one.
pub trait QueueInput {
    /// An input still being prepared holds its position without being steered.
    /// It can start a turn, which then waits for it.
    fn is_ready(&self) -> bool;
    fn can_queue_for_request(&self) -> bool;
    fn steer_input(&self) -> Option<StartTurnInput>;
    /// Whether cancelling hands this input back to the person who typed it.
    /// Input from anyone else stays queued.
    fn returns_to_user(&self) -> bool;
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
    revision: u64,
}

impl<T> Default for InputQueue<T> {
    fn default() -> Self {
        Self {
            requests: VecDeque::new(),
            turns: VecDeque::new(),
            returning: VecDeque::new(),
            next_steer: 0,
            revision: 0,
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
    /// Changes whenever what is queued does.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    fn changed(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    fn waiting(&self) -> impl Iterator<Item = &T> {
        self.requests
            .iter()
            .map(|entry| &entry.input)
            .chain(&self.turns)
    }

    /// Whether every waiting input would return to the user on cancellation.
    pub fn returns_to_user(&self) -> bool {
        self.waiting().all(T::returns_to_user)
    }

    /// Includes withdrawals that have not yet returned to the client.
    pub fn len(&self) -> usize {
        self.requests.len() + self.turns.len() + self.returning.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether input waits for the agent. Withdrawals wait for the client.
    pub fn has_waiting(&self) -> bool {
        !self.requests.is_empty() || !self.turns.is_empty()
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

    /// Finish or discard preparations in place. Never touch an input already
    /// handed to the engine or withdrawn by the user.
    pub fn update_preparing(&mut self, mut keep: impl FnMut(&mut T) -> bool) {
        if self.pending().all(|(_, input)| input.is_ready()) {
            return;
        }
        self.changed();
        self.requests
            .retain_mut(|entry| entry.input.is_ready() || keep(&mut entry.input));
        self.turns
            .retain_mut(|input| input.is_ready() || keep(input));
    }

    /// Has every input that is still prepared start over as `again` makes it, in
    /// the next turn. The running one would get it unprepared.
    pub fn restart_preparing(&mut self, again: impl Fn(T) -> T) {
        if self.pending().all(|(_, input)| input.is_ready()) {
            return;
        }
        self.changed();
        let mut turns = VecDeque::new();
        for entry in std::mem::take(&mut self.requests) {
            match entry.input.is_ready() {
                true => self.requests.push_back(entry),
                false => turns.push_back(again(entry.input)),
            }
        }
        for input in std::mem::take(&mut self.turns) {
            turns.push_back(match input.is_ready() {
                true => input,
                false => again(input),
            });
        }
        self.turns = turns;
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

    pub fn clear(&mut self) {
        if self.is_empty() {
            return;
        }
        self.requests.clear();
        self.turns.clear();
        self.returning.clear();
        self.changed();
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
            QueueStage::Turn => self.push_turn(input),
            QueueStage::Request if input.can_queue_for_request() => {
                let entry = self.request(input);
                self.requests.push_back(entry);
                self.changed();
            }
            QueueStage::Request => return false,
        }
        true
    }

    /// Queue work of the owner itself, which no limit may refuse.
    pub fn push_turn(&mut self, input: T) {
        self.turns.push_back(input);
        self.changed();
    }

    /// Withdraw one unstarted turn without disturbing steering or queue order.
    pub fn withdraw_turn(&mut self, matches: impl Fn(&T) -> bool) -> bool {
        let Some(index) = self.turns.iter().position(matches) else {
            return false;
        };
        self.turns.remove(index);
        self.changed();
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
        self.changed();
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
        if !self.has_waiting() {
            return None;
        }
        self.changed();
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
        self.changed();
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
        if !committed.is_empty() {
            self.changed();
        }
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

    /// Withdraw what returns to the user and leave the rest queued. The client
    /// sends the returned IDs to the engine. `None` means nothing returns.
    pub fn withdraw_for_user(&mut self) -> Option<Vec<SteerId>> {
        if !self.waiting().any(T::returns_to_user) {
            return None;
        }
        self.changed();
        let returning = &mut self.returning;
        let mut ids = Vec::new();
        take_matching(
            &mut self.requests,
            |entry| entry.input.returns_to_user(),
            |entry| {
                let awaiting = entry.steered.then_some(entry.id);
                ids.extend(awaiting);
                returning.push_back(Returning {
                    stage: QueueStage::Request,
                    input: entry.input,
                    awaiting,
                });
            },
        );
        take_matching(&mut self.turns, T::returns_to_user, |input| {
            returning.push_back(Returning {
                stage: QueueStage::Turn,
                input,
                awaiting: None,
            });
        });
        Some(ids)
    }

    /// Restore in submission order only once all withdrawals are settled.
    pub fn take_returned(&mut self) -> Vec<T> {
        if self.returning.iter().any(|entry| entry.awaiting.is_some()) {
            return Vec::new();
        }
        if !self.returning.is_empty() {
            self.changed();
        }
        self.returning.drain(..).map(|entry| entry.input).collect()
    }

    pub fn take_for_interrupt(&mut self) -> InterruptedQueue<T> {
        if self.has_waiting() {
            self.changed();
        }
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
        self.changed();
        true
    }
}
