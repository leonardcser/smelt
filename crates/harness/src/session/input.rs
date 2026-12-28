//! What users of the session do: they send input, steer, cancel and take back
//! what waits.
//!
//! Input that comes back goes to the user who asked, whose UI waits for it in
//! [`Session::act`]. Without one it stays queued.

use super::queue::{InputSource, QueuedInput, Recovery};
use super::status::Intake;
use super::turn::TurnEnd;
use super::Session;
use smelt_control::{Actor, Prompt};
use smelt_core::confirms::Origin;
use smelt_core::part::Part;
use smelt_core::typed::{self, Submission};
use smelt_kernel::queue::QueueStage;

impl Session {
    /// Stops what the user sees running: their shell command, the turn or other
    /// work. A message without an answer yet goes back to them instead.
    pub(super) fn cancel(&mut self) {
        if let Some(exec) = &self.exec {
            exec.cancel();
        } else if !self.rewind_active_user_turn_if_no_output() {
            self.cancel_engine_work(Actor::User);
        }
    }

    pub(super) fn submit(&mut self, prompt: Prompt, stage: QueueStage) {
        let line = self.command_line(&prompt).map(str::to_owned);
        let typed = typed::attached(prompt);
        if typed.is_empty() {
            if stage == QueueStage::Turn {
                self.go_on();
            }
            return;
        }
        let sent_at_ms = self.now_ms();
        let submission = Submission::from(&typed);
        let queued = QueuedInput::request(submission, sent_at_ms);
        match (self.intake(), line.as_deref()) {
            (Intake::Idle | Intake::Paused, Some(line)) => {
                self.run_command_line(line, stage, sent_at_ms)
            }
            (Intake::Idle, None) if !self.wait_for_mcp_tools() => {
                if let Err(queued) = self.start_queued_input(QueueStage::Turn, queued) {
                    self.give_back(QueueStage::Turn, queued);
                }
            }
            (Intake::TurnActive | Intake::BackgroundBusy, Some(line)) => {
                self.run_command_line_while_busy(line, stage, sent_at_ms)
            }
            _ => {
                self.enqueue_typed(stage, queued);
            }
        }
    }

    /// Queues what a user just sent, who gets it back if the queue is full.
    pub(super) fn enqueue_typed(&mut self, stage: QueueStage, input: QueuedInput) {
        let typed = input.typed();
        if !self.enqueue(stage, input) {
            if let Some(sender) = self.sender.take() {
                sender.give_back(&typed, &mut self.clients.feed);
            }
        }
    }

    /// Goes on with what waits: a steer, the queue, a stopped turn, or the
    /// conversation as it is. None of it comes back to the user who asks, as
    /// they did not just send it.
    pub(super) fn go_on(&mut self) {
        self.sender = None;
        if self.queue().has_waiting() {
            self.conversation.turns.queue_released();
        }
        match self.intake() {
            Intake::TurnActive => {
                if self.queue().has_request() {
                    self.send_queued_request_now();
                } else if self.queue().front_turn_is_request()
                    && self.queue_mut().promote_turn_to_request()
                {
                    self.steer_queued();
                }
            }
            // Claude Code takes a prompt while it works on its own.
            Intake::BackgroundBusy => {
                if self.only_native_work_is_busy() {
                    self.start_next_queued_input();
                }
            }
            Intake::Paused => {
                self.resume_paused_turn(None);
            }
            Intake::Idle if self.queue().has_waiting() => {
                self.start_next_queued_input_if_idle();
            }
            Intake::Idle => {
                if self.has_visible_session_history() {
                    let sent_at_ms = self.now_ms();
                    let nothing = protocol::Content::text("");
                    self.begin_agent_turn_from("", nothing, sent_at_ms, InputSource::Prompt(None));
                }
            }
        }
    }

    /// Gets the next steer to the agent now. The commands and agents the turn
    /// waits for go on in the background. With none, the turn is interrupted,
    /// unless the agent is about to read the steer anyway.
    fn send_queued_request_now(&mut self) {
        let steer = self.queue().request_ids().next();
        let moved = self.core.detach_foreground();
        let pending = self.conversation.pending_tools().iter();
        let mut calls = pending
            .filter(|tool| tool.origin == Origin::Turn)
            .map(|tool| self.core.call_in_background(&tool.call_id))
            .peekable();
        if calls.peek().is_some() && calls.all(|in_background| in_background) {
            self.cleared_steer = steer;
        }
        if !moved && self.cleared_steer != steer {
            self.interrupt_with_next_queued();
        }
    }

    fn interrupt_with_next_queued(&mut self) {
        // Interrupting now would lose a dequeued message, or the summary a
        // native agent is writing.
        if self.prepares_queued_turn() || self.native_agent_compacts() {
            let steer = self.queue().request_ids().next();
            self.interrupting_steer = steer;
            return;
        }
        if self.defer_queued_compaction_handoff() {
            return;
        }
        // The cancel ends every steer of the turn, which the next turns take up.
        let interrupted = self.queue_mut().take_for_interrupt();
        self.discard_turn(TurnEnd::Cancelled { by: None });
        if self.queue_mut().restore_interrupted(interrupted) {
            self.conversation.turns.pause = None;
            self.start_next_queued_input();
        }
    }

    /// Interrupts for the steer that waited to, unless the agent read it
    /// meanwhile. Returns whether it is still to be sent that way.
    pub(super) fn resume_interrupt(&mut self) -> bool {
        let steer = self.interrupting_steer.take();
        let due = steer.is_some() && self.queue().request_ids().next() == steer;
        if due {
            self.interrupt_with_next_queued();
        }
        due
    }

    /// Rewinds to the message that started the running turn, which goes back
    /// to its user, while the agent has not answered yet.
    pub(super) fn rewind_active_user_turn_if_no_output(&mut self) -> bool {
        if self.queue().has_waiting() {
            return false;
        }
        if let Some(text) = self.preparing_input_for_rewind() {
            self.cancel_turn_work();
            self.working.finish(super::working::TurnOutcome::Cancelled);
            self.cancel_pending_turn_submission();
            let sender = self.sender.take();
            self.finish_rewind(text, sender);
            return true;
        }
        let history_idx = match self.conversation.active() {
            Some(turn) if !turn.assistant_output_started => turn.rewind_history_idx,
            Some(_) => None,
            None => self.pending_turn_rewind_history_index(),
        };
        // A rewind ends the native session with its background work, which a
        // cancel spares.
        let Some(history_idx) =
            history_idx.filter(|_| !self.core.native_session_has_background_work())
        else {
            return false;
        };
        self.rewind_to_history_index(history_idx, Actor::User);
        true
    }

    /// Cancels the turn the way its user does: what they queued comes back
    /// first, and the turn stops if nothing did.
    pub(crate) fn cancel_engine_work(&mut self, by: Actor) {
        if self.conversation.turns.pause.is_some() {
            self.cancel_turn_work();
        } else if !self.return_queue() {
            self.discard_turn(TurnEnd::Cancelled { by: Some(by) });
        }
    }

    /// Gives the queued input of users back to the one who asks. Steers the
    /// engine holds return once it withdraws them; those it commits stay in the
    /// transcript instead. Returns whether any of it was queued.
    pub(super) fn return_queue(&mut self) -> bool {
        if self.sender.is_none() {
            return false;
        }
        // The engine still owes the first caller a withdrawal. Leave newer
        // input queued for a retry, without cancelling the turn under it.
        if self.unqueued_by.is_some() {
            return self.queue().has_waiting();
        }
        for (_, queued) in self.queue().pending() {
            if let QueuedInput::PreparingCommand(command) = queued {
                command.preparation.cancel();
            }
        }
        let Some(ids) = self.queue_mut().withdraw_for_user() else {
            return false;
        };
        self.unqueued_by = self.sender.take();
        if !ids.is_empty() && !self.conversation.turns.is_cancelled() {
            let withdraw = protocol::UiCommand::Withdraw { ids };
            self.core.engine.send(withdraw);
        }
        self.give_back_returned();
        true
    }

    /// Gives the withdrawn input back, once the engine answered for every steer
    /// among it. If it committed them all, whoever asked hears that nothing
    /// returns.
    pub(super) fn give_back_returned(&mut self) {
        let Some(returned) = self.queue_mut().take_returned() else {
            return;
        };
        let sender = self.unqueued_by.take();
        if returned.is_empty() {
            return;
        }
        let mut text = smelt_buffer::attached::AttachedText::default();
        for (index, input) in returned.into_iter().enumerate() {
            if index > 0 {
                text.push_str("\n");
            }
            text.push(&input.typed());
        }
        if let Some(sender) = sender {
            sender.give_back(&text, &mut self.clients.feed);
        }
    }

    /// What to do with `input`, whose turn is about to be prepared, if it does
    /// not start.
    pub(super) fn recovery_of(&mut self, stage: QueueStage, input: QueuedInput) -> Recovery {
        Recovery {
            stage,
            input,
            sender: self.sender.take(),
        }
    }

    /// Returns input that did not start a turn to the user who just sent it.
    /// Input from the queue goes back there, where it waits for its user.
    pub(super) fn recover(&mut self, recovery: Recovery) {
        let Recovery {
            stage,
            input,
            sender,
        } = recovery;
        if let Some(sender) = sender {
            sender.give_back(&input.typed(), &mut self.clients.feed);
            return;
        }
        self.queue_mut().push_front(stage, input);
        self.conversation.turns.pause_cancelled();
    }

    pub(super) fn give_back(&mut self, stage: QueueStage, input: QueuedInput) {
        let recovery = self.recovery_of(stage, input);
        self.recover(recovery);
    }

    pub(super) fn now_ms(&self) -> u64 {
        protocol::clock::unix_time_ms(self.core.clock.as_ref())
    }

    /// Lua hears of input that starts something.
    pub(super) fn publish_input_submit(&mut self, submitted: String) {
        self.bump_epoch("input_epoch");
        if !submitted.is_empty() {
            let signals = &mut self.core.signals;
            signals.emit_dyn("input_submit", std::rc::Rc::new(submitted));
        }
        self.pump_lua();
    }

    /// Runs the message of the command line, as in `smelt "fix the bug"`.
    pub(super) fn submit_initial_message(&mut self, message: String) {
        match self.lua.startup_command(&message) {
            Ok(_) => self.submit_message(message),
            Err(error) => self.notify_error(error),
        }
    }

    pub(super) fn submit_message(&mut self, text: String) {
        let prompt = Prompt {
            text,
            images: Vec::new(),
            pasted: false,
        };
        self.submit(prompt, QueueStage::Turn);
    }
}
