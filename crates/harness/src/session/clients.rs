//! What the session keeps for those who watch and control it. It stays the same
//! when the session is read from the store again.

use super::actions::Answers;
use super::asks::Questions;
use super::feed::Feed;
use super::observe::Observations;
use super::viewers::Viewers;
use crate::control::Endpoint;

#[derive(Default)]
pub struct Clients {
    /// Where other processes reach the session.
    pub control: Option<Endpoint>,
    pub feed: Feed,
    pub viewers: Viewers,
    pub(crate) observations: Observations,
    pub(super) questions: Questions,
    pub(crate) answers: Answers,
}

impl Clients {
    /// The session was read from the store. Whoever still waits asked about
    /// what it was before.
    pub(super) fn session_replaced(&mut self) {
        self.observations = Default::default();
        self.feed = std::mem::take(&mut self.feed).replaced();
        self.questions
            .fail("session changed before answering the question");
        if let Some(control) = &mut self.control {
            control.conversation_changed();
        }
    }
}
