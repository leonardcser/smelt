//! Who sent input that may come back.

use smelt_buffer::attached::AttachedText;
use smelt_control::Prompt;
use smelt_core::typed::prompt;
use tokio::sync::oneshot;

/// Takes the input of one request that comes back to its user.
pub struct Sender(oneshot::Sender<Prompt>);

impl Sender {
    pub fn new() -> (Self, oneshot::Receiver<Prompt>) {
        let (returned, receiver) = oneshot::channel();
        (Self(returned), receiver)
    }

    pub(crate) fn give_back(self, text: &AttachedText) {
        let _ = self.0.send(prompt(text, true));
    }
}
