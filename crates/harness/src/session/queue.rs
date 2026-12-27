//! What the session runs next.
//!
//! Every input waits in one queue. What the user typed is theirs: cancelling a
//! turn hands it back, and a failed turn holds it until they retry or move on.
//! Input from a program was accepted with a receipt, so it stays queued and
//! runs next. A provider limit holds everything.

use super::agent::{TurnRejection, TurnStart};
use super::custom_commands::CustomCommand;
use super::sender::Sender;
use super::turn::is_resumable_turn_error;
use super::working::{TurnOutcome, TurnPhase};
use super::{CommandScope, Session};
use protocol::history::ImagePlacement;
use protocol::session::TurnPause;
use protocol::Content;
use smelt_buffer::attached::AttachedText;
use smelt_control::Actor;
use smelt_core::host::{TurnReceipt, TurnReply};
use smelt_core::typed::Submission;
use smelt_kernel::queue::{InputQueue, QueueInput, QueueStage};
use tokio_util::sync::CancellationToken;

/// What a program submits. Commands and file references in it stay literal.
pub struct Literal {
    pub content: Content,
    pub sent_at_ms: u64,
    /// Settles with the turn it starts. Without one it steers the
    /// running turn, and starts its own only when it arrives too late.
    pub reply: Option<TurnReply>,
}

pub(crate) enum InputSource {
    Prompt(Option<ImagePlacement>),
    Literal(Option<TurnReply>),
}

/// Where the input of a turn under preparation goes if the turn does not
/// start.
pub(super) struct Recovery {
    pub(super) stage: QueueStage,
    pub(super) input: QueuedInput,
    /// The user who just sent it. Input without one came from the queue.
    pub(super) sender: Option<Sender>,
}

#[derive(Clone)]
pub struct QueuedRequest {
    pub submission: Submission,
    pub sent_at_ms: u64,
    /// The custom command that it is the prompt of.
    pub command: Option<Box<CommandScope>>,
}

/// A custom command whose prompt is still being read and expanded.
#[derive(Clone)]
pub struct PreparingCommand {
    pub display: String,
    pub sent_at_ms: u64,
    /// Identifies the preparation, and cancels it.
    pub preparation: CancellationToken,
}

impl From<PreparingCommand> for QueuedInput {
    /// The command to prepare again.
    fn from(command: PreparingCommand) -> Self {
        Self::command(command.display, command.sent_at_ms)
    }
}

pub enum QueuedInput {
    Literal(Literal),
    Request(Box<QueuedRequest>),
    PreparingCommand(PreparingCommand),
    Command {
        display: String,
        line: String,
        sent_at_ms: u64,
    },
    Delivery(protocol::HistoryNote),
}

impl QueuedInput {
    pub(super) fn request(submission: Submission, sent_at_ms: u64) -> Self {
        Self::Request(Box::new(QueuedRequest {
            submission,
            sent_at_ms,
            command: None,
        }))
    }

    #[cfg(any(test, feature = "harness"))]
    pub fn request_from_text(
        display: impl Into<String>,
        text: impl Into<String>,
        sent_at_ms: u64,
    ) -> Self {
        Self::request(
            Submission {
                display: display.into(),
                content: Content::text(text.into()),
                placement: None,
            },
            sent_at_ms,
        )
    }

    pub(crate) fn custom_command_request(command: CustomCommand, sent_at_ms: u64) -> Self {
        let (display, body, scope) = command.into_turn_parts();
        QueuedInput::Request(Box::new(QueuedRequest {
            submission: Submission {
                display,
                content: Content::text(body),
                placement: None,
            },
            sent_at_ms,
            command: Some(Box::new(scope)),
        }))
    }

    pub fn command(line: impl Into<String>, sent_at_ms: u64) -> Self {
        let line = line.into();
        let display = if line.starts_with('/') {
            line.clone()
        } else {
            format!("/{line}")
        };
        QueuedInput::Command {
            display,
            line,
            sent_at_ms,
        }
    }

    pub fn display(&self) -> String {
        match self {
            QueuedInput::Request(req) => req.submission.display.clone(),
            Self::Literal(literal) => literal.content.text_content().into_owned(),
            Self::Command { display, .. }
            | Self::PreparingCommand(PreparingCommand { display, .. }) => display.clone(),
            QueuedInput::Delivery(note) => note.text().to_string(),
        }
    }

    pub fn sent_at_ms(&self) -> Option<u64> {
        match self {
            Self::Request(req) => Some(req.sent_at_ms),
            Self::Literal(literal) => Some(literal.sent_at_ms),
            Self::Command { sent_at_ms, .. }
            | Self::PreparingCommand(PreparingCommand { sent_at_ms, .. }) => Some(*sent_at_ms),
            Self::Delivery(_) => None,
        }
    }
}

impl QueueInput for QueuedInput {
    fn is_ready(&self) -> bool {
        !matches!(self, Self::PreparingCommand(_))
    }

    fn can_queue_for_request(&self) -> bool {
        match self {
            Self::Literal(literal) => literal.reply.is_none(),
            Self::Request(_) | Self::Command { .. } | Self::PreparingCommand { .. } => true,
            Self::Delivery(_) => false,
        }
    }

    fn steer_input(&self) -> Option<protocol::StartTurnInput> {
        let input = match self {
            QueuedInput::Request(req) if self.is_command() => {
                protocol::StartTurnInput::user_command(
                    req.submission.content.clone(),
                    req.submission.display.clone(),
                )
            }
            QueuedInput::Request(req) if req.submission.content.image_count() > 0 => {
                protocol::StartTurnInput::user_with_display(
                    req.submission.content.clone(),
                    req.submission.display.clone(),
                )
                .with_image_placement(req.submission.placement.clone())
            }
            QueuedInput::Request(req) => {
                protocol::StartTurnInput::user(req.submission.content.clone())
            }
            Self::Literal(literal) => protocol::StartTurnInput::user(literal.content.clone()),
            // Only what a command sends is for the model.
            Self::Command { .. } | Self::PreparingCommand(_) | Self::Delivery(_) => return None,
        };
        if input.provider_content().is_empty() {
            return None;
        }
        Some(input.with_sent_at_ms(self.sent_at_ms()?))
    }

    fn returns_to_user(&self) -> bool {
        !matches!(self, Self::Literal(_) | Self::Delivery(_))
    }
}

impl QueuedInput {
    pub fn is_command(&self) -> bool {
        match self {
            Self::Command { .. } | Self::PreparingCommand(_) => true,
            Self::Request(request) => request.command.is_some(),
            Self::Literal(_) | Self::Delivery(_) => false,
        }
    }

    pub(super) fn reply(&self) -> Option<&TurnReply> {
        match self {
            Self::Literal(literal) => literal.reply.as_ref(),
            _ => None,
        }
    }

    /// Has a command that is being prepared start over, once its turn comes.
    pub(super) fn prepare_again(&mut self) -> bool {
        if let Self::PreparingCommand(command) = self {
            *self = command.clone().into();
        }
        true
    }

    /// The text its user gets back.
    pub(super) fn typed(&self) -> AttachedText {
        match self {
            Self::Request(request) => request.submission.typed(),
            _ => AttachedText::plain(self.display()),
        }
    }
}

impl Session {
    pub fn queue(&self) -> &InputQueue<QueuedInput> {
        &self.conversation.queue
    }

    pub fn queue_mut(&mut self) -> &mut InputQueue<QueuedInput> {
        &mut self.conversation.queue
    }

    /// Accept text from a program. The main loop decides when idle work starts.
    pub fn submit_literal(&mut self, literal: Literal) -> Result<(), String> {
        if self.session_is_read_only() {
            return Err("session is read-only".into());
        }
        let stage = match literal.reply {
            Some(_) => QueueStage::Turn,
            None => QueueStage::Request,
        };
        self.enqueue(stage, QueuedInput::Literal(literal))
            .then_some(())
            .ok_or_else(|| "input queue full".into())
    }

    /// Queue an input someone sent. Accepting it moves on from a cancelled or
    /// failed turn. Input for the next model request joins the active turn or
    /// waits for a limited one to resume. Without either, it starts a turn.
    pub fn enqueue(&mut self, stage: QueueStage, input: QueuedInput) -> bool {
        let joins = self.turn_input_is_active() || self.conversation.turns.waits_for_limit();
        let stage = if joins { stage } else { QueueStage::Turn };
        let accepted = self.conversation.queue.try_push(stage, input);
        if accepted {
            if stage == QueueStage::Request {
                self.steer_queued();
            }
            self.conversation.turns.submitted();
        }
        accepted
    }

    /// Hand the running turn every queued request it does not have yet. Before
    /// the engine accepts a turn, nothing could receive them.
    pub(super) fn steer_queued(&mut self) {
        if self.conversation.turns.running_id().is_none() {
            return;
        }
        for (id, input) in self.conversation.queue.steer_requests() {
            if !self.conversation.turns.is_cancelled() {
                let steer = protocol::UiCommand::Steer { id, input };
                self.core.engine.send(steer);
            }
        }
    }

    /// Runs the commands that wait for the next request, so what they send joins
    /// it in their place.
    pub(super) fn run_requested_commands(&mut self) {
        for input in self.queue_mut().take_held_requests() {
            match input {
                QueuedInput::Command {
                    line, sent_at_ms, ..
                } => self.run_command_line(&line, QueueStage::Request, sent_at_ms),
                input => self.queue_mut().push_request(input),
            }
        }
        self.steer_queued();
    }

    /// Whether the config has no usable model for what is queued.
    pub(super) fn waits_for_model(&self) -> bool {
        self.conversation.turns.refused_by == Some(self.core.config.revision)
            && self.queue().has_waiting()
    }

    /// Whether the outcome of the last turn, or a model that is not usable, keeps
    /// queued input from starting.
    pub(super) fn queue_is_held(&self) -> bool {
        if self.waits_for_model() {
            return true;
        }
        let Some(TurnPause { kind, .. }) = self.conversation.turns.pause else {
            return false;
        };
        is_resumable_turn_error(kind) || self.queue().returns_to_user()
    }

    /// Take the input that starts the next turn.
    fn next_queued(&mut self) -> Option<(QueueStage, QueuedInput)> {
        if self.queue_is_held() {
            return None;
        }
        self.queue_mut().pop_next_for_turn()
    }

    /// Cancel exactly one submission, whether it waits, prepares or runs.
    pub(crate) fn withdraw(&mut self, receipt: &TurnReceipt, by: Actor) -> Result<(), String> {
        if receipt.controls(self.conversation.turns.active_id()) {
            self.cancel_turn(by);
            return Ok(());
        }
        let submitted =
            |input: &QueuedInput| input.reply().is_some_and(|reply| reply.matches(receipt));
        self.queue_mut()
            .withdraw_turn(submitted)
            .then_some(())
            .ok_or_else(|| "submission is no longer active".into())
    }

    /// Starts `queued`, which waited in `stage`. Returns it if it can start
    /// later.
    pub(super) fn start_queued_input(
        &mut self,
        stage: QueueStage,
        mut queued: QueuedInput,
    ) -> Result<(), QueuedInput> {
        let start = match &mut queued {
            QueuedInput::Request(request)
                if request.submission.content.is_empty() && request.command.is_none() =>
            {
                return Ok(());
            }
            QueuedInput::Delivery(note) if note.text().is_empty() => return Ok(()),
            QueuedInput::Literal(literal) => {
                let reply = literal.reply.take();
                let has_receipt = reply.is_some();
                let started = self.begin_agent_turn_from(
                    &literal.content.text_content(),
                    literal.content.clone(),
                    literal.sent_at_ms,
                    InputSource::Literal(reply),
                );
                // A receipt reports the refusal. Without one, the text waits.
                if has_receipt {
                    return Ok(());
                }
                started
            }
            QueuedInput::Request(request) => match &request.command {
                Some(scope) => self.begin_command_request_turn(
                    request.submission.display.clone(),
                    request.submission.content.text_content().into_owned(),
                    scope.as_ref().clone(),
                    super::agent::CommandTurnStart::Fresh,
                    request.sent_at_ms,
                ),
                None => self.begin_agent_turn_from(
                    &request.submission.display,
                    request.submission.content.clone(),
                    request.sent_at_ms,
                    InputSource::Prompt(request.submission.placement.clone()),
                ),
            },
            QueuedInput::PreparingCommand(command) => {
                self.begin_preparing_command_turn(stage, command.clone());
                return Ok(());
            }
            QueuedInput::Command {
                line, sent_at_ms, ..
            } => {
                self.run_command_line(line, stage, *sent_at_ms);
                return Ok(());
            }
            QueuedInput::Delivery(note) => self.begin_delivery_turn(note.clone()),
        };
        match start {
            TurnStart::Pending if queued.returns_to_user() => {
                let recovery = self.recovery_of(stage, queued);
                self.keep_until_started(recovery);
            }
            TurnStart::Started | TurnStart::Pending => {}
            TurnStart::Rejected(TurnRejection::Invalid) => self.give_back(stage, queued),
            TurnStart::Rejected(TurnRejection::Unavailable) => return Err(queued),
        }
        Ok(())
    }

    pub fn start_next_queued_input_if_idle(&mut self) -> bool {
        !self.input_is_busy() && self.start_next_queued_input()
    }

    /// Starts the next queued input, even while background work is busy.
    pub(crate) fn start_next_queued_input(&mut self) -> bool {
        if self.quit_is_pending() {
            return false;
        }
        let Some((stage, queued)) = self.next_queued() else {
            return false;
        };
        if !self.working.is_live() && self.working.last_outcome() == Some(TurnOutcome::Complete) {
            self.working.continue_from_last(TurnPhase::Working);
        }
        if let Err(queued) = self.start_queued_input(stage, queued) {
            self.queue_mut().push_front(stage, queued);
            self.conversation.turns.refused_by = Some(self.core.config.revision);
        }
        if self.working.is_live() && !self.agent_is_running() && !self.turn_submission_is_pending()
        {
            self.working.finish(TurnOutcome::Complete);
        }
        true
    }

    /// Replaces the preparing command `preparation` with its expansion, or
    /// drops it. Returns whether it was queued.
    pub(super) fn finish_queued_command(
        &mut self,
        preparation: &CancellationToken,
        mut command: Option<CustomCommand>,
    ) -> bool {
        let mut found = false;
        self.queue_mut().update_preparing(|queued| {
            let QueuedInput::PreparingCommand(preparing) = queued else {
                return true;
            };
            if preparing.preparation != *preparation {
                return true;
            }
            found = true;
            let Some(command) = command.take() else {
                return false;
            };
            *queued = QueuedInput::custom_command_request(command, preparing.sent_at_ms);
            true
        });
        found
    }
}
