//! Input of users whose UI shows this session from another process.
//!
//! It goes the way of input typed into this process: into the prompt, and from
//! there to a command, a turn or the queue. The draft of this process steps
//! aside meanwhile, and what would come back to the prompt goes to the user who
//! sent it.

use super::{EventOutcome, QueueStage, TuiApp};
use crate::input::{attach_labelled, prompt_ctx_mut, prompt_ctx_ref};
use crate::smelt_edit::AttachedText;
use smelt_control::{Image, Prompt};
use smelt_harness::session_host::act::{Input, Returned};
use tokio::sync::oneshot;

/// Takes the input of one request that comes back.
pub(super) struct Sender {
    returned: oneshot::Sender<Prompt>,
}

impl Sender {
    pub(super) fn give_back(self, text: &AttachedText) {
        let _ = self.returned.send(prompt(text, true));
    }
}

/// `text` as another process reads it.
pub(super) fn prompt(text: &AttachedText, pasted: bool) -> Prompt {
    Prompt {
        text: text.labelled().into_owned(),
        images: text
            .attachments()
            .iter()
            .map(|image| Image {
                label: image.label().to_owned(),
                url: image.data_url().to_owned(),
            })
            .collect(),
        pasted,
    }
}

pub(super) fn attached(prompt: Prompt) -> AttachedText {
    let images = prompt.images.into_iter();
    attach_labelled(
        prompt.text,
        images.map(|image| (image.label, image.url)).collect(),
    )
}

impl TuiApp {
    pub(super) fn take_remote_input(&mut self, input: Input) -> Result<(), String> {
        self.timers.last_input = self.core.clock.instant_now();
        let outcome = match input {
            Input::Submit { prompt, steer } => {
                let stage = if steer {
                    QueueStage::Request
                } else {
                    QueueStage::Turn
                };
                let mut ctx = prompt_ctx_mut(&mut self.ui);
                let action =
                    self.prompt
                        .input
                        .submit_text(&mut ctx, prompt.pasted, attached(prompt), stage);
                self.dispatch_input_action(action)
            }
            Input::Continue => self.dispatch_input_action(crate::input::Action::SubmitEmpty),
            Input::Cancel => {
                if self.overlays.execution_is_running() {
                    self.overlays.cancel_execution();
                } else if !self.rewind_active_user_turn_if_no_output(false) {
                    self.cancel_engine_work();
                }
                EventOutcome::Noop
            }
            Input::Unqueue => {
                self.drain_queued_inputs_into_prompt();
                EventOutcome::Noop
            }
            Input::Rewind { history_index } => {
                self.rewind_to_history_index(Some(history_index), false);
                EventOutcome::Noop
            }
        };
        self.finish_outside_dispatch(outcome);
        Ok(())
    }

    /// Runs `act` with an empty prompt, and then puts the draft back.
    pub(super) fn for_remote_user(
        &mut self,
        act: impl FnOnce(&mut Self) -> Result<(), String>,
    ) -> Result<Returned, String> {
        let draft = self.prompt.draft(prompt_ctx_ref(&self.ui));
        self.prompt.input.clear(&mut prompt_ctx_mut(&mut self.ui));
        let (sender, returned) = oneshot::channel();
        self.prompt.sender = Some(Sender { returned: sender });
        let done = act(self);
        let settled = self.prompt.sender.take().is_some();
        let left = prompt_ctx_ref(&self.ui).buf.attached_text();
        self.prompt
            .restore_draft(&mut prompt_ctx_mut(&mut self.ui), draft);
        self.emit_prompt_text_changed_if_dirty();
        done?;
        Ok(if !left.is_empty() {
            Returned::Now(Some(prompt(&left, true)))
        } else if settled {
            Returned::Now(None)
        } else {
            Returned::Later(returned)
        })
    }
}
