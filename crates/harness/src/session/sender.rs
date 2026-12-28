//! Who sent input that may come back.

use super::feed::{Acts, Feed};
use smelt_buffer::attached::AttachedText;
use smelt_control::Prompt;
use smelt_core::typed::prompt;
use tokio::sync::oneshot;

/// The connection that asked for an action, and how it names that.
pub(crate) struct Asker {
    pub acts: Acts,
    pub key: String,
}

/// Takes the input of one request that comes back to its user.
pub(crate) struct Sender {
    answer: oneshot::Sender<Prompt>,
    asker: Option<Asker>,
}

impl Sender {
    pub fn new(asker: Option<Asker>) -> (Self, oneshot::Receiver<Prompt>) {
        let (answer, receiver) = oneshot::channel();
        (Self { answer, asker }, receiver)
    }

    /// The input comes with the answer, and with the update of `feed` that shows
    /// that the session has it no longer.
    pub fn give_back(self, text: &AttachedText, feed: &mut Feed) {
        let prompt = prompt(text, true);
        if let Some(Asker { acts, key }) = self.asker {
            feed.returned(&acts, key, &prompt);
        }
        let _ = self.answer.send(prompt);
    }
}
