//! The turns of the session: preparing their input, starting them, and what
//! their end leaves behind.

use super::custom_commands::{CommandOverrides, CustomCommand};
use super::history::HistoryDeltaKind;
use super::prompt;
use super::queue::{InputSource, PreparingCommand, QueuedInput, Recovery};
use super::request_input::{PreparedRequestInput, RequestInput};
use super::turn::TurnEnd;
use super::working::{TurnOutcome, TurnPhase};
use super::{Event, Session};
use protocol::{Content, HistoryItem};
use smelt_buffer::attached::AttachedText;
use smelt_core::confirms::Origin;
use smelt_core::part::Part;
use smelt_core::signals::{EventStub, NoticeInvalidation, NotificationOperation};
use smelt_core::*;
use smelt_kernel::queue::QueueStage;
use std::rc::Rc;
use std::time::Instant;

pub struct TurnState {
    pub turn_id: u64,
    pub submitted_history_idx: usize,
    pub rewind_history_idx: Option<usize>,
    pub assistant_output_started: bool,
    pub _perf: Option<smelt_perf::perf::Guard>,
}

/// A call that runs.
pub struct PendingTool {
    /// What the call ends with at the latest.
    pub origin: Origin,
    pub invocation_id: protocol::InvocationId,
    pub call_id: String,
    pub name: String,
    pub started_at: Instant,
    pub args: smelt_core::signals::ToolArgs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandTurnStart {
    Fresh,
    ContinueFromLast,
}

/// The command a turn runs for and the request settings it scopes to the turn.
/// A resumed turn keeps the scope of the turn it continues.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct CommandScope {
    /// The custom command's name, or `None` for a plain request.
    pub name: Option<String>,
    pub overrides: CommandOverrides,
}

/// What became of a request to start a turn.
#[derive(Debug)]
pub enum TurnStart {
    Started,
    /// The turn starts once its input and history are prepared.
    Pending,
    Rejected(TurnRejection),
}

#[derive(Debug)]
pub enum TurnRejection {
    /// The input can start a turn later, such as once a missing model or
    /// credential is there.
    Unavailable,
    /// The input goes back to the user for correction.
    Invalid,
}

impl TurnStart {
    const UNAVAILABLE: Self = Self::Rejected(TurnRejection::Unavailable);

    pub fn is_accepted(&self) -> bool {
        matches!(self, Self::Started | Self::Pending)
    }
}

struct StagedTurnRollback {
    history_len: Option<usize>,
    user_turn_count: usize,
    /// Transcript records before the turn staged its blocks.
    transcript_records: Option<usize>,
    submitted_block: Option<(smelt_transcript::transcript_model::BlockId, usize)>,
}

struct PreparedTurn {
    input: protocol::StartTurnInput,
    submitted_history_idx: usize,
    model_target: protocol::ModelTarget,
    request_config: protocol::RequestRuntimeConfig,
    reasoning_effort: protocol::ReasoningEffort,
    command: CommandScope,
    rewind_history_idx: Option<usize>,
    rollback: Option<StagedTurnRollback>,
}

/// A submission keeps its display through every phase.
#[derive(Default)]
struct Submission {
    block_id: Option<smelt_transcript::transcript_model::BlockId>,
    recovery: Option<Recovery>,
    /// Reports progress to whoever submitted the turn.
    reply: Option<smelt_core::host::TurnReply>,
}

struct PendingTurn {
    submission: Submission,
    phase: PendingPhase,
}

enum PendingPhase {
    Command(PreparingCommand),
    Context {
        operation_id: u64,
        turn: Box<PreparedTurn>,
    },
    Input {
        request_id: u64,
        history: super::history::HistoryStamp,
        dispatch: Box<PreparedTurnDispatch>,
    },
}

impl PendingPhase {
    fn turn(&self) -> Option<&PreparedTurn> {
        match self {
            Self::Command(_) => None,
            Self::Context { turn, .. } => Some(turn),
            Self::Input { dispatch, .. } => Some(&dispatch.turn),
        }
    }
}

pub struct TurnInputPrepared {
    request_id: u64,
    outcome: Result<PreparedRequestInput, String>,
}

impl std::fmt::Debug for TurnInputPrepared {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TurnInputPrepared")
            .field("request_id", &self.request_id)
            .finish_non_exhaustive()
    }
}

#[derive(Default)]
pub(super) struct TurnSubmissions {
    next_operation_id: u64,
    input_work: smelt_session::latest_work::LatestWork,
    pending: Option<PendingTurn>,
}

#[cfg(any(test, feature = "harness"))]
impl TurnSubmissions {
    pub(super) fn hold_next_input(
        &mut self,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        self.input_work.hold_next()
    }
}

struct PreparedTurnDispatch {
    mode: protocol::AgentMode,
    fast_mode: bool,
    turn: PreparedTurn,
    system_prompt: String,
    tools: Vec<protocol::ToolDef>,
}

impl Session {
    pub(super) fn agent_project_context(&self) -> protocol::AgentProjectContext {
        prompt::project_context(&self.core, &self.lua, self.audience())
    }

    pub(crate) fn publish_agent_project_context(&self) {
        self.core
            .engine
            .send(protocol::UiCommand::UpdateAgentProjectContext(Box::new(
                self.agent_project_context(),
            )));
    }

    fn prepare_turn_context(&mut self) -> (String, Vec<protocol::ToolDef>) {
        let context = {
            let _perf = smelt_perf::perf::begin("agent:project_context");
            self.agent_project_context()
        };
        self.apply_pending_history_appends_for_request();
        (context.system_prompt, context.tools)
    }

    fn prepare_user_visible_turn(&mut self) {
        let _perf = smelt_perf::perf::begin("agent:prepare_visible_turn");
        self.invalidate_notices(NoticeInvalidation::Turn);
        self.platform.set_sleep_inhibited(true);
        self.conversation.begin_turn();
        self.conversation.begin_prepared_turn();
        self.working.begin(TurnPhase::Working);
        self.ensure_current_context_note();
        self.apply_pending_history_appends_for_request();
    }

    fn publish_turn_input(&mut self, submitted: Option<String>) {
        match submitted {
            Some(text) if !text.is_empty() => self.publish_input_submit(text),
            _ => self.bump_epoch("input_epoch"),
        }
    }

    /// Whether a finished turn exists to continue from, with an error if not.
    fn has_continuation_target(&mut self) -> bool {
        if self.conversation.turns.can_continue() {
            return true;
        }
        self.notify_turn_error_sticky(
            "cannot continue: this session has no prior turn; submit a new request first".into(),
        );
        false
    }

    fn accept_user_input(
        &mut self,
        display: &str,
        content: Content,
        sent_at_ms: u64,
        model_target: protocol::ModelTarget,
        source: InputSource,
    ) -> TurnStart {
        self.prepare_user_visible_turn();
        let history_len = self.session_history_len();
        let (placement, expand_files, reply) = match source {
            InputSource::Prompt(placement) => (
                placement,
                !super::file_ref::parse_at_file_refs(&content.text_content()).is_empty(),
                None,
            ),
            InputSource::Literal(reply) => (None, false, reply),
        };
        let block_id = self.conversation.append_accepted_block(Block::user_message(
            &content,
            Some(display),
            placement.as_ref(),
            false,
            Some(sent_at_ms),
        ));
        let input = if expand_files || content.image_count() > 0 {
            protocol::StartTurnInput::user_with_display(content.clone(), display)
                .with_image_placement(placement)
        } else {
            protocol::StartTurnInput::user(content.clone())
        };
        let turn = PreparedTurn {
            input: input.with_sent_at_ms(sent_at_ms),
            submitted_history_idx: history_len,
            model_target,
            request_config: self.core.config.request_runtime_config(),
            reasoning_effort: self.core.config.reasoning_effort.clone(),
            command: CommandScope::default(),
            rewind_history_idx: None,
            rollback: None,
        };
        self.dispatch_accepted_input(
            turn,
            Submission {
                block_id: Some(block_id),
                reply,
                ..Default::default()
            },
            expand_files,
        )
    }

    fn dispatch_accepted_input(
        &mut self,
        turn: PreparedTurn,
        submission: Submission,
        expand_files: bool,
    ) -> TurnStart {
        let Some((mut dispatch, submission)) = self.prepare_turn_dispatch(turn, submission) else {
            return self.superseded_start();
        };
        dispatch.turn.submitted_history_idx = self.session_history_len();
        let history = self.conversation.document().model_history_read();
        self.prepare_request_input(dispatch, history, submission, expand_files)
    }

    /// Reads stored history and expands file references off this thread when
    /// needed, then sends the turn.
    fn prepare_request_input(
        &mut self,
        dispatch: PreparedTurnDispatch,
        history: smelt_session::history::ModelHistoryRead,
        submission: Submission,
        expand_files: bool,
    ) -> TurnStart {
        let mut input = RequestInput::new(
            dispatch.turn.input.provider_content(),
            history,
            &dispatch.turn.model_target.provider_type,
        );
        if expand_files {
            input.expand_files(
                self.core.workspace.clone(),
                self.lifecycle.workspace.cwd().to_owned(),
            );
        }
        if !input.needs_io() {
            return self.finish_request_input(dispatch, submission, input.prepare(|| false));
        }
        let events = self.platform.event_sender();
        let request = self.conversation.starting.input_work.start(move |token| {
            let outcome = input.prepare(|| token.cancelled());
            if !token.cancelled() {
                let _ = events.send(Event::TurnInputPrepared(Box::new(TurnInputPrepared {
                    request_id: token.id,
                    outcome,
                })));
            }
        });
        match request {
            Ok(request_id) => {
                self.conversation.starting.pending = Some(PendingTurn {
                    submission,
                    phase: PendingPhase::Input {
                        request_id,
                        history: self.history_stamp(),
                        dispatch: Box::new(dispatch),
                    },
                });
                TurnStart::Pending
            }
            Err(message) => self.finish_request_input(dispatch, submission, Err(message)),
        }
    }

    /// Whether the turn being prepared came from the queue. Force can replace
    /// a direct prompt, but must not drop a dequeued message.
    pub(super) fn prepares_queued_turn(&self) -> bool {
        let pending = self.conversation.starting.pending.as_ref();
        pending
            .and_then(|pending| pending.submission.recovery.as_ref())
            .is_some_and(|recovery| recovery.sender.is_none())
    }

    pub(super) fn handle_turn_input_prepared(&mut self, result: TurnInputPrepared) {
        let submissions = &mut self.conversation.starting;
        if !submissions.input_work.is_current(result.request_id) {
            return;
        }
        let Some(PendingTurn {
            submission,
            phase: PendingPhase::Input { history, dispatch, .. },
        }) = submissions.pending.take_if(|pending| {
            matches!(pending.phase, PendingPhase::Input { request_id, .. } if request_id == result.request_id)
        }) else {
            return;
        };
        let outcome = if history == self.history_stamp() {
            result.outcome
        } else {
            Err("session history changed during request preparation".into())
        };
        self.finish_request_input(*dispatch, submission, outcome);
    }

    fn finish_request_input(
        &mut self,
        dispatch: PreparedTurnDispatch,
        submission: Submission,
        prepared: Result<PreparedRequestInput, String>,
    ) -> TurnStart {
        let started = match (prepared, submission.block_id) {
            (Ok(prepared), Some(block_id)) => {
                self.stage_accepted_input(dispatch, block_id, submission.reply, prepared)
            }
            (Ok(prepared), None) => {
                self.send_prepared_turn(dispatch, submission.reply, prepared.history)
            }
            (Err(message), block_id) => {
                if let Some(block_id) = block_id {
                    self.conversation.remove_accepted_block(block_id);
                }
                if let Some(rollback) = &dispatch.turn.rollback {
                    self.rollback_staged_turn(rollback);
                }
                self.end_failed_submission(submission.reply, submission.recovery, &message);
                self.notify_turn_error_sticky(message);
                false
            }
        };
        if !started {
            self.interrupting_steer = None;
            return TurnStart::UNAVAILABLE;
        }
        // A forced request replaces this turn. Never also steer it into this turn.
        if !self.resume_interrupt() {
            self.steer_queued();
        }
        TurnStart::Started
    }

    fn stage_accepted_input(
        &mut self,
        mut dispatch: PreparedTurnDispatch,
        block_id: smelt_transcript::transcript_model::BlockId,
        reply: Option<smelt_core::host::TurnReply>,
        prepared: PreparedRequestInput,
    ) -> bool {
        let PreparedRequestInput {
            content: prepared_content,
            history,
            observations,
        } = prepared;
        let protocol::StartTurnInput::User {
            content,
            display,
            sent_at_ms,
            image_placement,
            command,
        } = &mut dispatch.turn.input
        else {
            unreachable!()
        };
        *content = prepared_content;
        let item = if let Some(note) = (!*command)
            .then(|| protocol::history::note_from_user_content(content))
            .flatten()
        {
            HistoryItem::Note(note)
        } else {
            HistoryItem::User {
                content: content.clone(),
                display: display.clone(),
                command: *command,
                sent_at_ms: *sent_at_ms,
                image_placement: image_placement.clone(),
            }
        };
        let history_index = self.session_history_len();
        dispatch.turn.rollback = Some(StagedTurnRollback {
            history_len: Some(history_index),
            user_turn_count: self
                .conversation
                .document()
                .history()
                .navigation()
                .user_turn_count(),
            transcript_records: None,
            submitted_block: Some((block_id, history_index)),
        });
        self.stage_request_history_item(item, None);
        assert!(self
            .conversation
            .promote_accepted_block(block_id, history_index));
        dispatch.turn.rewind_history_idx = Some(history_index);
        let started = self.send_prepared_turn(dispatch, reply, history);
        if started {
            for (path, state) in observations {
                self.core.files.set(&path, state);
            }
        }
        started
    }

    pub(crate) fn begin_agent_turn_from(
        &mut self,
        display: &str,
        content: Content,
        sent_at_ms: u64,
        source: InputSource,
    ) -> TurnStart {
        let _perf = smelt_perf::perf::begin("agent:begin_turn");
        let target = if self.block_turn_start() {
            Err("session cannot start a turn".to_owned())
        } else {
            self.resolve_model_target()
        };
        let model_target = match target {
            Ok(target) => target,
            Err(error) => {
                if let InputSource::Literal(Some(reply)) = source {
                    reply.finish(Err(error.into()));
                }
                return TurnStart::UNAVAILABLE;
            }
        };
        let text = content.text_content();
        let submitted = match smelt_buffer::text::trim_whitespace(&text) {
            "" => None,
            trimmed => Some(trimmed.to_string()),
        };
        if content.is_empty() {
            if !self.has_continuation_target() {
                return TurnStart::UNAVAILABLE;
            }
            self.prepare_user_visible_turn();
            self.publish_turn_input(submitted);
            let history = self.conversation.document().model_history_read();
            let Some(submitted_history_idx) = self.session_history_len().checked_sub(1) else {
                return TurnStart::UNAVAILABLE;
            };
            return self.dispatch_prepared_turn(
                PreparedTurn {
                    input: protocol::StartTurnInput::user(content),
                    submitted_history_idx,
                    model_target,
                    request_config: self.core.config.request_runtime_config(),
                    reasoning_effort: self.core.config.reasoning_effort.clone(),
                    command: CommandScope::default(),
                    rewind_history_idx: None,
                    rollback: None,
                },
                history,
            );
        }
        self.accept_user_input(display, content, sent_at_ms, model_target, source)
    }

    fn rollback_staged_turn(&mut self, rollback: &StagedTurnRollback) {
        if let Some((id, history_index)) = rollback.submitted_block {
            self.conversation
                .remove_submitted_user_block(id, history_index);
        }
        if let Some(history_len) = rollback.history_len {
            self.rewind_session_history_to(history_len, rollback.user_turn_count, false);
        }
        if let Some(records) = rollback.transcript_records {
            self.truncate_transcript_records(records);
        }
        self.sync_session_snapshot();
        self.publish_history_delta(HistoryDeltaKind::SubmitFailed);
    }

    fn prepare_turn_dispatch(
        &mut self,
        turn: PreparedTurn,
        submission: Submission,
    ) -> Option<(PreparedTurnDispatch, Submission)> {
        if let Some(reply) = &submission.reply {
            reply.preparing();
        }
        self.conversation.command = turn.command.clone();
        let submitted = submission.block_id.map(|_| turn.input.provider_content());
        let operation_id = self
            .conversation
            .starting
            .next_operation_id
            .checked_add(1)
            .expect("accepted operation ID overflow");
        self.conversation.starting.next_operation_id = operation_id;
        debug_assert!(!self.turn_submission_is_pending());
        self.conversation.starting.pending = Some(PendingTurn {
            submission,
            phase: PendingPhase::Context {
                operation_id,
                turn: Box::new(turn),
            },
        });
        if let Some(content) = submitted {
            let text = content.text_content();
            let submitted = smelt_buffer::text::trim_whitespace(&text);
            self.publish_turn_input((!submitted.is_empty()).then(|| submitted.to_owned()));
        }
        self.core.signals.emit_dyn("turn_start", Rc::new(EventStub));
        self.pump_lua();
        let Some(PendingTurn {
            submission,
            phase: PendingPhase::Context { turn, .. },
        }) = self.conversation.starting.pending.take_if(|pending| {
            matches!(pending.phase, PendingPhase::Context { operation_id: id, .. } if id == operation_id)
        }) else {
            return None;
        };
        let (system_prompt, tools) = self.prepare_turn_context();
        Some((
            PreparedTurnDispatch {
                turn: *turn,
                system_prompt,
                tools,
                mode: self.core.config.mode.clone(),
                fast_mode: self.fast_mode(),
            },
            submission,
        ))
    }

    fn dispatch_prepared_turn(
        &mut self,
        turn: PreparedTurn,
        history: smelt_session::history::ModelHistoryRead,
    ) -> TurnStart {
        let Some((dispatch, submission)) = self.prepare_turn_dispatch(turn, Submission::default())
        else {
            return self.superseded_start();
        };
        self.prepare_request_input(dispatch, history, submission, false)
    }

    /// The outcome of a start that a Lua handler withdrew while its context was
    /// prepared, possibly to start another.
    fn superseded_start(&self) -> TurnStart {
        if self.turn_submission_is_pending() {
            TurnStart::Pending
        } else {
            TurnStart::UNAVAILABLE
        }
    }

    /// Keeps the input of the turn under preparation until the turn starts.
    pub(super) fn keep_until_started(&mut self, recovery: Recovery) {
        if let Some(pending) = self.conversation.starting.pending.as_mut() {
            pending.submission.recovery = Some(recovery);
        }
    }

    fn end_failed_submission(
        &mut self,
        reply: Option<smelt_core::host::TurnReply>,
        recovery: Option<Recovery>,
        message: &str,
    ) {
        if let Some(reply) = reply {
            reply.finish(Err(message.into()));
        }
        if let Some(recovery) = recovery {
            self.recover(recovery);
        }
        self.platform.set_sleep_inhibited(false);
        self.working.finish(TurnOutcome::Failed);
    }

    /// Sends a materialized request snapshot to the engine, which makes its
    /// turn the active one. Returns whether the engine accepted it.
    fn send_prepared_turn(
        &mut self,
        dispatch: PreparedTurnDispatch,
        reply: Option<smelt_core::host::TurnReply>,
        history: protocol::TurnHistory,
    ) -> bool {
        let turn_id = self.conversation.turns.next_id();
        let PreparedTurnDispatch {
            turn,
            system_prompt,
            tools,
            mode,
            fast_mode,
        } = dispatch;
        self.conversation.applied_mode = mode.clone();
        self.conversation.applied_reasoning_effort = turn.reasoning_effort.clone();
        self.conversation.turns.begin(turn_id);
        let open = self.conversation.open_mut();
        open.document_mut().record_started_turn(turn_id);
        let session_id = open.session().id.clone();
        self.core.session_control.begin_turn(&session_id, turn_id);
        let native_prompt = smelt_llm::BackendKind::agent_of(&turn.model_target.provider_type)
            .map(|agent| prompt::native(&self.core, &self.lua, agent))
            .unwrap_or_default();
        let open = self.conversation.open();
        let payload = protocol::StartTurnPayload {
            turn_id,
            input: turn.input,
            mode,
            model_target: turn.model_target,
            request_config: turn.request_config,
            reasoning_effort: turn.reasoning_effort,
            fast_mode,
            control_env: self.core.session_control.agent_env(),
            history,
            session_id,
            artifact_dir: open.artifact_dir(),
            ephemeral: open.is_ephemeral(),
            system_prompt,
            native_prompt,
            audience: self.audience(),
            tools,
        };
        let start = protocol::UiCommand::StartTurn(Box::new(payload));
        if self.core.engine.try_send(start).is_err() {
            let error = "engine stopped before accepting the request";
            if let Some(reply) = reply {
                reply.finish(Err(error.into()));
            }
            self.conversation.set_active(None);
            self.platform.set_sleep_inhibited(false);
            self.working.finish(TurnOutcome::Failed);
            self.notify_application_error_sticky(error.into());
            return false;
        }
        self.turn_accepted(turn_id, reply);
        smelt_perf::perf::record_value("agent:dispatch:start_turn:turn_id", turn_id);
        smelt_perf::perf::record_value(
            "agent:dispatch:start_turn:at_us",
            smelt_perf::perf::timestamp_us(),
        );
        self.save_session();

        self.conversation.set_active(Some(TurnState {
            turn_id,
            submitted_history_idx: turn.submitted_history_idx,
            rewind_history_idx: turn.rewind_history_idx,
            assistant_output_started: false,
            _perf: smelt_perf::perf::begin("agent:turn"),
        }));
        true
    }

    pub fn turn_submission_is_pending(&self) -> bool {
        self.conversation.starting.pending.is_some()
    }

    /// The message that started the turn under preparation, as it was typed.
    pub(super) fn preparing_input_for_rewind(&self) -> Option<AttachedText> {
        let pending = self.conversation.starting.pending.as_ref()?;
        pending.submission.block_id?;
        if let PendingPhase::Command(command) = &pending.phase {
            return Some(AttachedText::plain(command.display.clone()));
        }
        let protocol::StartTurnInput::User {
            content,
            display,
            image_placement,
            ..
        } = &pending.phase.turn()?.input
        else {
            return None;
        };
        let placement = image_placement.as_ref();
        Some(super::rewind::typed_input(
            content,
            display.as_deref(),
            placement,
        ))
    }

    pub(super) fn pending_turn_rewind_history_index(&self) -> Option<usize> {
        self.conversation
            .starting
            .pending
            .as_ref()?
            .phase
            .turn()?
            .rewind_history_idx
    }

    fn withdraw_submission(&mut self) -> Option<PendingTurn> {
        let pending = self.conversation.starting.pending.take()?;
        self.interrupting_steer = None;
        match &pending.phase {
            PendingPhase::Command(command) => command.preparation.cancel(),
            PendingPhase::Input { .. } => {
                self.conversation.starting.input_work.cancel();
            }
            PendingPhase::Context { .. } => {}
        }
        if let Some(id) = pending.submission.block_id {
            self.conversation.remove_accepted_block(id);
        }
        Some(pending)
    }

    pub(super) fn cancel_pending_turn_submission(&mut self) -> Option<Recovery> {
        self.roll_back_submission()?.recovery
    }

    fn roll_back_submission(&mut self) -> Option<Submission> {
        let pending = self.withdraw_submission()?;
        if let Some(rollback) = pending.phase.turn().and_then(|turn| turn.rollback.as_ref()) {
            self.rollback_staged_turn(rollback);
        }
        Some(pending.submission)
    }

    pub(super) fn fail_pending_turn_submission(&mut self, message: &str) {
        if let Some(submission) = self.roll_back_submission() {
            self.end_failed_submission(submission.reply, submission.recovery, message);
            self.notify_turn_error_sticky(message.to_owned());
        }
    }

    pub(crate) fn begin_delivery_turn(&mut self, history_note: protocol::HistoryNote) -> TurnStart {
        if self.block_turn_start() {
            return TurnStart::UNAVAILABLE;
        }
        let Ok(model_target) = self.resolve_model_target() else {
            return TurnStart::UNAVAILABLE;
        };
        self.bump_epoch("input_epoch");
        let block = self
            .with_lua(|lua| smelt_core::history_blocks::history_note_to_block(lua, &history_note));
        let adds_history = !history_note.text().is_empty();
        let adds_block = block.is_some();
        if !adds_history && self.session_history_len() == 0 {
            return TurnStart::UNAVAILABLE;
        }
        self.prepare_user_visible_turn();
        let rollback = StagedTurnRollback {
            history_len: adds_history.then(|| self.session_history_len()),
            user_turn_count: self
                .conversation
                .document()
                .history()
                .navigation()
                .user_turn_count(),
            transcript_records: adds_block
                .then(|| self.conversation.records().history().record_count()),
            submitted_block: None,
        };
        let history = if adds_history {
            self.stage_request_history_item(HistoryItem::note(history_note.clone()), block)
        } else {
            if let Some(block) = block {
                self.push_block(block);
            }
            self.conversation.document().model_history_read()
        };
        let Some(submitted_history_idx) = self.session_history_len().checked_sub(1) else {
            return TurnStart::UNAVAILABLE;
        };
        let request_config = self.core.config.request_runtime_config();
        self.dispatch_prepared_turn(
            PreparedTurn {
                input: protocol::StartTurnInput::note(history_note),
                submitted_history_idx,
                model_target,
                request_config,
                reasoning_effort: self.core.config.reasoning_effort.clone(),
                command: CommandScope::default(),
                rewind_history_idx: None,
                rollback: (adds_history || adds_block).then_some(rollback),
            },
            history,
        )
    }

    /// Accept the display before Lua yields to read the command or run shell markers.
    pub(crate) fn begin_preparing_command_turn(
        &mut self,
        stage: QueueStage,
        command: PreparingCommand,
    ) {
        let recovery = self.recovery_of(stage, command.clone().into());
        if self.block_turn_start() {
            command.preparation.cancel();
            self.recover(recovery);
            return;
        }
        self.prepare_user_visible_turn();
        let block_id = self.conversation.append_accepted_block(Block::User {
            text: command.display.clone(),
            image_labels: Vec::new(),
            command: true,
            sent_at_ms: Some(command.sent_at_ms),
        });
        debug_assert!(!self.turn_submission_is_pending());
        self.conversation.starting.pending = Some(PendingTurn {
            phase: PendingPhase::Command(command),
            submission: Submission {
                block_id: Some(block_id),
                recovery: Some(recovery),
                ..Default::default()
            },
        });
    }

    fn preparing_command(&self) -> Option<&PreparingCommand> {
        match &self.conversation.starting.pending.as_ref()?.phase {
            PendingPhase::Command(command) => Some(command),
            _ => None,
        }
    }

    pub(super) fn give_up_preparing_command(&mut self) {
        if self.preparing_command().is_some() {
            let recovery = self.cancel_pending_turn_submission();
            self.end_failed_submission(None, recovery, "command could not be prepared");
        }
    }

    pub(crate) fn finish_command_preparation(
        &mut self,
        preparation: &tokio_util::sync::CancellationToken,
        result: Option<CustomCommand>,
    ) {
        let Some(command) = self
            .preparing_command()
            .filter(|cmd| cmd.preparation == *preparation)
        else {
            if self.finish_queued_command(preparation, result) && self.turn_input_is_active() {
                self.steer_queued();
            }
            return;
        };
        let sent_at_ms = command.sent_at_ms;
        let Some(command) = result else {
            self.give_up_preparing_command();
            return;
        };
        let (display, body, scope) = command.into_turn_parts();
        let Ok(turn) = self.prepare_command_turn(display, body, scope, sent_at_ms) else {
            self.give_up_preparing_command();
            return;
        };
        let pending = self
            .conversation
            .starting
            .pending
            .take()
            .expect("matching command");
        self.dispatch_command_turn(turn, pending.submission);
    }

    fn resolve_command_model_target(
        &mut self,
        overrides: &CommandOverrides,
    ) -> Result<(protocol::ModelTarget, protocol::ModelCatalogMetadata), TurnRejection> {
        let target_model = overrides.model.as_deref();
        let target_provider = overrides.provider.as_deref();
        let resolved = match (target_model, target_provider) {
            (Some(reference), provider) => smelt_core::config::resolve_model_ref_with_provider(
                &self.core.config.available_models,
                reference,
                provider,
            ),
            (None, Some(provider)) => smelt_core::config::resolve_provider_ref(
                &self.core.config.available_models,
                provider,
            ),
            (None, None) => {
                let catalog = self
                    .core
                    .config
                    .active_model()
                    .map(|model| model.reasoning_catalog())
                    .unwrap_or_default();
                return self
                    .resolve_model_target()
                    .map(|target| (target, catalog))
                    .map_err(|_| TurnRejection::Unavailable);
            }
        };
        let resolved = match resolved {
            Ok(model) => model.clone(),
            Err(error) => {
                self.notify_operation_error_sticky(
                    NotificationOperation::TurnStart,
                    error.to_string(),
                );
                return Err(TurnRejection::Invalid);
            }
        };
        let api_key = self
            .resolve_api_key_for_env(&resolved.api_key_env, NotificationOperation::TurnStart)
            .ok_or(TurnRejection::Unavailable)?;
        Ok((resolved.target(api_key), resolved.reasoning_catalog()))
    }

    pub(super) fn begin_command_request_turn(
        &mut self,
        display: String,
        evaluated: String,
        scope: CommandScope,
        start: CommandTurnStart,
        sent_at_ms: u64,
    ) -> TurnStart {
        let turn = match self.prepare_command_turn(display, evaluated, scope, sent_at_ms) {
            Ok(turn) => turn,
            Err(rejection) => return TurnStart::Rejected(rejection),
        };
        if matches!(start, CommandTurnStart::ContinueFromLast) {
            if !self.has_continuation_target() {
                return TurnStart::Rejected(TurnRejection::Invalid);
            }
            self.working.continue_from_last(TurnPhase::Working);
        }
        self.prepare_user_visible_turn();
        self.dispatch_command_turn(turn, Submission::default())
    }

    fn prepare_command_turn(
        &mut self,
        display: String,
        evaluated: String,
        scope: CommandScope,
        sent_at_ms: u64,
    ) -> Result<PreparedTurn, TurnRejection> {
        let CommandScope { name, overrides } = scope;
        if self.block_turn_start() {
            return Err(TurnRejection::Invalid);
        }
        let (mut model_target, model_catalog) = self.resolve_command_model_target(&overrides)?;
        let reasoning = if let Some(label) = overrides.reasoning_effort.as_deref() {
            let Some(effort) = protocol::ReasoningEffort::parse(label) else {
                self.notify_operation_error_sticky(
                    NotificationOperation::TurnStart,
                    "reasoning effort must not be empty".into(),
                );
                return Err(TurnRejection::Invalid);
            };
            if !model_catalog.supports_reasoning_effort(&effort) {
                self.notify_operation_error_sticky(
                    NotificationOperation::TurnStart,
                    format!(
                        "reasoning effort '{}' is not supported by model '{}'",
                        effort.label(),
                        model_target.model
                    ),
                );
                return Err(TurnRejection::Invalid);
            }
            effort
        } else {
            model_catalog.reconcile_reasoning_effort(self.core.config.reasoning_effort.clone())
        };
        if evaluated.is_empty() && self.session_history_len() == 0 {
            return Err(TurnRejection::Invalid);
        }

        let model_config_overrides = {
            let o = &overrides;
            if o.temperature.is_some()
                || o.top_p.is_some()
                || o.top_k.is_some()
                || o.min_p.is_some()
                || o.repeat_penalty.is_some()
            {
                Some(protocol::ModelConfigOverrides {
                    temperature: o.temperature,
                    top_p: o.top_p,
                    top_k: o.top_k,
                    min_p: o.min_p,
                    repeat_penalty: o.repeat_penalty,
                    tool_calling: None,
                    max_tokens: None,
                    thinking_budgets: None,
                })
            } else {
                None
            }
        };

        if let Some(ref request_overrides) = model_config_overrides {
            model_target.config = model_target.config.with_overrides(request_overrides);
        }

        Ok(PreparedTurn {
            input: protocol::StartTurnInput::user_command(Content::text(evaluated), display)
                .with_sent_at_ms(sent_at_ms),
            submitted_history_idx: self.session_history_len(),
            model_target,
            request_config: self.core.config.request_runtime_config(),
            reasoning_effort: reasoning,
            command: CommandScope { name, overrides },
            rewind_history_idx: None,
            rollback: None,
        })
    }

    fn dispatch_command_turn(
        &mut self,
        mut turn: PreparedTurn,
        mut submission: Submission,
    ) -> TurnStart {
        let protocol::StartTurnInput::User {
            content,
            display: Some(display),
            sent_at_ms,
            ..
        } = &turn.input
        else {
            unreachable!()
        };
        let block = || Block::User {
            text: display.clone(),
            image_labels: vec![],
            command: true,
            sent_at_ms: *sent_at_ms,
        };
        if !content.is_empty() {
            submission
                .block_id
                .get_or_insert_with(|| self.conversation.append_accepted_block(block()));
            return self.dispatch_accepted_input(turn, submission, false);
        }

        // A continuation has no new history item to promote the display to.
        if let Some(id) = submission.block_id.take() {
            self.conversation.remove_accepted_block(id);
        }
        if !display.is_empty() {
            turn.rollback = Some(StagedTurnRollback {
                history_len: None,
                user_turn_count: self
                    .conversation
                    .document()
                    .history()
                    .navigation()
                    .user_turn_count(),
                transcript_records: Some(self.conversation.records().history().record_count()),
                submitted_block: None,
            });
            self.push_block(block());
        }
        self.publish_turn_input(None);
        let Some(submitted_history_idx) = self.session_history_len().checked_sub(1) else {
            return TurnStart::UNAVAILABLE;
        };
        turn.submitted_history_idx = submitted_history_idx;
        let history = self.conversation.document().model_history_read();
        let Some((dispatch, submission)) = self.prepare_turn_dispatch(turn, submission) else {
            return self.superseded_start();
        };
        self.prepare_request_input(dispatch, history, submission, false)
    }

    fn cancel_turn_lua_tasks(&mut self) {
        self.lua.cancel_turn_tasks();
        self.discard_model_tool_cwd_change();
    }

    /// Cancel tasks and invalidate late callbacks without finalizing the turn again.
    pub(crate) fn cancel_turn_work(&mut self) {
        self.cancel_request_hook();
        self.cancel_pending_rewind();
        self.platform.set_sleep_inhibited(false);
        if self.conversation.turns.cancel() {
            self.core.cancel_turn();
        }
        self.forget_native_work();
        self.cancel_turn_lua_tasks();
        self.conversation.turns.invalidate_callbacks();
        self.core.busy.clear();
        self.conversation.clear_compaction_preview();
    }

    /// Cancels the turn under way, running or still being prepared, before the
    /// conversation is rewound or left. What waited for a running turn goes
    /// with it.
    pub(crate) fn abandon_turn(&mut self) {
        if !self.agent_is_running() && !self.turn_submission_is_pending() {
            return;
        }
        self.queue_mut().clear();
        self.discard_turn(TurnEnd::Cancelled);
    }

    pub fn resume_paused_turn(&mut self, token: Option<u64>) -> bool {
        let Some(pause) = self.conversation.turns.pause else {
            return false;
        };
        if self.input_is_busy()
            || self.awaits_answer()
            || token.is_some_and(|token| self.conversation.turns.continuation != Some(token))
        {
            return false;
        }
        let started = self.continue_from_last();
        if !started {
            self.conversation.turns.pause = Some(pause);
            self.conversation.turns.continuation = None;
        }
        started
    }

    /// Start a turn that adds nothing to the history and runs under the same
    /// command as the last one.
    pub(super) fn continue_from_last(&mut self) -> bool {
        let scope = self.conversation.command.clone();
        let sent_at_ms = protocol::clock::unix_time_ms(self.core.clock.as_ref());
        self.begin_command_request_turn(
            String::new(),
            String::new(),
            scope,
            CommandTurnStart::ContinueFromLast,
            sent_at_ms,
        )
        .is_accepted()
    }

    pub fn discard_turn(&mut self, end: TurnEnd) {
        self.cancel_request_hook();
        if self.agent_is_running() {
            let start_queued = self.finish_turn(end);
            self.conversation.set_active(None);
            if start_queued {
                self.start_next_queued_input_if_idle();
            }
        } else if matches!(end, TurnEnd::Cancelled) {
            self.conversation.turns.pause_cancelled();
            self.cancel_turn_work();
            // Archive an interrupted outcome so the prompt bar shows
            // "interrupted" rather than falling back to idle/done.
            self.working.finish(TurnOutcome::Cancelled);
            self.cancel_pending_turn_submission();
            self.start_next_queued_input_if_idle();
        }
    }

    pub fn finish_turn(&mut self, end: TurnEnd) -> bool {
        self.cancel_request_hook();
        self.core
            .cancel_confirms(|asked| asked.origin == Origin::Turn);
        let _perf = smelt_perf::perf::begin("session:finish_turn");
        // Choices still settling queue with the turn's other appends, which
        // the end of the turn resolves below.
        self.flush_runtime_sync();

        match end {
            TurnEnd::Cancelled => self.cancel_turn_work(),
            TurnEnd::Complete | TurnEnd::Errored { .. } | TurnEnd::NotStarted => {
                self.platform.set_sleep_inhibited(false);
            }
        }

        // The turn's steers end with it: the engine reported each one it
        // committed, so the rest wait for the next turn again.
        self.record_turn_end(end);
        self.end_once(end);
        self.cleared_steer = None;
        self.interrupting_steer = None;
        self.give_back_returned();
        {
            let _perf = smelt_perf::perf::begin("session:finish_turn:pump_lua");
            self.pump_lua();
        }
        {
            let _perf = smelt_perf::perf::begin("session:finish_turn:flush_streams");
            self.conversation.flush_streaming_thinking();
            self.conversation.flush_streaming_text();
            self.conversation.clear_stream_tool_drafts();
            self.conversation.finalize_tools();
        }

        let notes = self.conversation.pending.finish(end);
        if let Some(note) = notes.follow_up {
            self.queue_mut()
                .push_front(QueueStage::Turn, QueuedInput::Delivery(note));
        }

        let meta = self.working.finish(match end {
            TurnEnd::Complete => TurnOutcome::Complete,
            TurnEnd::Cancelled => TurnOutcome::Cancelled,
            TurnEnd::Errored { .. } | TurnEnd::NotStarted => TurnOutcome::Failed,
        });
        if matches!(end, TurnEnd::Cancelled) {
            self.return_queue();
            self.restore_session_metadata_after_rewind(self.session_history_len());
        }
        let start_queued = self.queued_input_can_start();
        self.record_turn_meta(meta);
        self.apply_history_appends(notes.history);
        self.sync_agent_mode_applied();
        self.sync_reasoning_effort_applied();
        self.retire_turn(end);
        if matches!(end, TurnEnd::Complete) {
            self.schedule_session_save();
        } else {
            self.save_session();
        }
        start_queued
    }

    fn queued_input_can_start(&self) -> bool {
        self.queue().has_waiting()
            && !self.queue_is_held()
            && !self.core.busy.is_busy()
            && self.lifetime.held_turn.is_none()
    }

    /// Whether nothing continues the work that just ended, so a session
    /// completion it requested can apply. Background work does not count: it
    /// clears the completion once it wakes the agent.
    pub(super) fn completion_can_apply(&self) -> bool {
        !self.queue().has_waiting()
            && !self.core.busy.is_busy()
            && !self.continuation_is_scheduled()
            && !self.awaits_answer()
    }

    fn resolve_model_target(&mut self) -> Result<protocol::ModelTarget, String> {
        smelt_core::credentials::model_target(&mut self.core.config).inspect_err(|error| {
            self.notify_operation_error_sticky(NotificationOperation::TurnStart, error.clone())
        })
    }

    pub(crate) fn resolve_api_key_for_env(
        &mut self,
        key_env: &str,
        operation: NotificationOperation,
    ) -> Option<String> {
        match smelt_core::credentials::lookup_api_key(key_env, |v| std::env::var(v)) {
            Ok(key) => Some(key),
            Err(err) => {
                self.notify_operation_error_sticky(operation, err.message());
                None
            }
        }
    }

    pub fn handle_job_completed(&mut self, completion: smelt_tools::process::JobCompletion) {
        if !self.core.jobs.acknowledge_completion(&completion.id) {
            return;
        }
        let id = display_safe_process_id(&completion.id);
        let event = protocol::DeliveryEvent::process_ended(
            id,
            completion.exit_code,
            completion.termination,
        )
        .named(completion.name.clone())
        .ended_at(protocol::clock::unix_time_ms(self.core.clock.as_ref()));
        let note =
            protocol::HistoryNote::delivery(event, completion.into_model_output(&self.core.jobs));
        if self.enqueue_delivery(note).is_ok() {
            self.start_next_queued_input_if_idle();
        }
    }

    /// Lua callbacks must return before an idle turn can run its Lua hooks.
    pub fn enqueue_delivery(&mut self, note: protocol::HistoryNote) -> Result<(), &'static str> {
        if self.agent_is_running() || self.conversation.turns.pause.is_some() {
            self.queue_history_append(protocol::HistoryAppend::append(HistoryItem::note(note)))
        } else {
            self.queue_mut()
                .try_push(QueueStage::Turn, QueuedInput::Delivery(note))
                .then_some(())
                .ok_or("delivery queue full")
        }
    }

    /// Ends the calls whose background work no longer runs. Work that ended
    /// unseen, such as before this process started, gets no end time. Work
    /// unknown here may still run in another process that owns the session.
    pub fn sync_background_calls(&mut self) {
        use smelt_tools::process::BackgroundJobState;

        let jobs = self
            .conversation
            .records()
            .history()
            .running_background_jobs();
        if jobs.is_empty() {
            return;
        }
        let session = self.conversation.id().to_owned();
        let other_owner = self.conversation.open().may_have_other_owner();
        for job in jobs {
            let (outcome, ended_at) = match self.core.background_job_state(&session, &job.job_id) {
                BackgroundJobState::Running => continue,
                BackgroundJobState::Ended(outcome, ended_at) => (outcome, ended_at),
                BackgroundJobState::Gone if other_owner => continue,
                BackgroundJobState::Gone => (protocol::BackgroundOutcome::Stopped, None),
            };
            let ended_at_ms = ended_at.map(|at| self.core.unix_ms_at(at));
            self.conversation
                .end_background_job(job.block_id, outcome, ended_at_ms);
        }
    }
}

fn display_safe_process_id(id: &str) -> String {
    id.chars()
        .map(|ch| if ch.is_control() { '\u{FFFD}' } else { ch })
        .collect()
}
