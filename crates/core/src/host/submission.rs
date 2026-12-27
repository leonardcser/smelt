//! A move-only submission travels through preparation into exactly one turn.
//! Readers can disconnect and wait again without owning or cancelling the work.
use super::SessionError;
use super::{SubmissionState, TurnAnswer};
use tokio::sync::watch;

pub struct TurnReply(watch::Sender<SubmissionState>);

#[derive(Clone)]
pub struct TurnReceipt(watch::Receiver<SubmissionState>);

impl Default for TurnReply {
    fn default() -> Self {
        Self(watch::Sender::new(SubmissionState::Queued))
    }
}

impl TurnReply {
    pub fn channel() -> (Self, TurnReceipt) {
        let reply = Self::default();
        let receipt = reply.receipt();
        (reply, receipt)
    }

    pub fn receipt(&self) -> TurnReceipt {
        TurnReceipt(self.0.subscribe())
    }

    pub fn matches(&self, receipt: &TurnReceipt) -> bool {
        self.0.subscribe().same_channel(&receipt.0)
    }

    /// Called when the owner takes its single preparation slot.
    pub fn preparing(&self) {
        self.0.send_replace(SubmissionState::Preparing);
    }

    pub fn started(&self, turn: u64) {
        self.0.send_replace(SubmissionState::Running { turn });
    }

    /// Tells whoever waits how it ended.
    pub fn settle(&self, state: SubmissionState) {
        self.0.send_replace(state);
    }

    pub fn finish(self, result: Result<TurnAnswer, SessionError>) {
        self.settle(match result {
            Ok(answer) => SubmissionState::Complete(answer),
            Err(error) => SubmissionState::Failed { error },
        });
    }
}

impl Drop for TurnReply {
    fn drop(&mut self) {
        self.0.send_if_modified(|state| {
            if !state.pending() {
                return false;
            }
            *state = match state {
                SubmissionState::Running { .. } => SubmissionState::Failed {
                    error: "session closed before the result was available".into(),
                },
                _ => SubmissionState::Withdrawn,
            };
            true
        });
    }
}

impl TurnReceipt {
    pub fn state(&self) -> SubmissionState {
        self.inspect(Clone::clone)
    }

    /// Project just the needed fields without copying a potentially large answer.
    pub fn inspect<T>(&self, read: impl FnOnce(&SubmissionState) -> T) -> T {
        read(&self.0.borrow())
    }

    /// Check on the owner loop, immediately before applying cancellation.
    /// Preparation is exclusive and precedes the engine assigning a turn.
    pub fn controls(&self, active: Option<u64>) -> bool {
        self.inspect(|state| match state {
            SubmissionState::Preparing => true,
            SubmissionState::Running { turn } => Some(*turn) == active,
            _ => false,
        })
    }

    pub async fn wait(mut self) -> Result<TurnAnswer, SessionError> {
        let outcome = self
            .0
            .wait_for(|state| !state.pending())
            .await
            .map_err(|_| "session closed")?;
        outcome.clone().result().expect("the submission settled")
    }
}
