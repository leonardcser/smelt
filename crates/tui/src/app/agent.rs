use crate::app::custom_commands::CustomCommand;
use crate::app::prompt_runtime::PendingPromptRecovery;
use crate::app::queue::{PreparingCommand, QueuedInput};
use crate::app::working::{TurnOutcome, TurnPhase};
use crate::app::{
    history::HistoryDeltaKind, CommandTurnStart, NotificationOperation, PendingTool,
    SessionControl, TuiApp, TurnState,
};
use protocol::{Content, Decision, HistoryItem};
use smelt_core::*;
use smelt_harness::session_host::dispatch::Origin;
use smelt_harness::session_host::input::{PreparedRequestInput, RequestInput};
use smelt_harness::session_host::schedule;
use std::ops::ControlFlow;

/// The command a turn runs for and the request settings it scopes to the turn.
/// A resumed turn keeps the scope of the turn it continues.
#[derive(Clone, Debug, Default)]
pub(crate) struct CommandScope {
    /// The custom command's name, or `None` for a plain request.
    pub(crate) name: Option<String>,
    pub(crate) overrides: crate::app::custom_commands::CommandOverrides,
}

/// What became of a request to start a turn.
#[derive(Debug)]
pub(crate) enum TurnStart {
    Started,
    /// The turn starts once its input and history are prepared.
    Pending,
    Rejected(TurnRejection),
}

#[derive(Debug)]
pub(crate) enum TurnRejection {
    /// The input can start a turn later, such as once a missing model or
    /// credential is there.
    Unavailable,
    /// The input goes back to the user for correction.
    Invalid,
}

impl TurnStart {
    const UNAVAILABLE: Self = Self::Rejected(TurnRejection::Unavailable);

    pub(crate) fn is_accepted(&self) -> bool {
        matches!(self, Self::Started | Self::Pending)
    }
}

pub(crate) use smelt_core::host::TurnPause;
pub(crate) use smelt_harness::session_host::turn::is_resumable_turn_error;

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

/// A submission keeps its display and interrupt policy through every phase.
#[derive(Default)]
struct Submission {
    block_id: Option<smelt_transcript::transcript_model::BlockId>,
    restore_prompt: Option<PendingPromptRecovery>,
    interrupt_after_dispatch: Option<protocol::SteerId>,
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
    input_operations: super::session_load::SessionOperationRuntime,
    pending: Option<PendingTurn>,
}

#[cfg(test)]
impl TurnSubmissions {
    pub(super) fn pause_input(
        &mut self,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        self.input_operations.hold_next()
    }
}

struct PreparedTurnDispatch {
    mode: protocol::AgentMode,
    fast_mode: bool,
    turn: PreparedTurn,
    system_prompt: String,
    tools: Vec<protocol::ToolDef>,
}

fn annotate_cwd_metadata(
    metadata: &mut Option<serde_json::Value>,
    committed: bool,
    error: Option<&str>,
) {
    let Some(serde_json::Value::Object(fields)) = metadata else {
        return;
    };
    fields.insert("cwd_committed".into(), serde_json::Value::Bool(committed));
    if let Some(error) = error {
        fields.insert(
            "cwd_error".into(),
            serde_json::Value::String(error.to_string()),
        );
    } else {
        fields.remove("cwd_error");
    }
}

impl TuiApp {
    /// Send a permission decision to the local engine.
    pub(crate) fn send_permission_decision(
        &mut self,
        request_id: u64,
        approved: bool,
        message: Option<String>,
    ) {
        smelt_harness::session_host::permissions::answer(&self.core, request_id, approved, message);
    }

    pub(crate) fn with_dispatched_turn<R>(
        &mut self,
        body: impl FnOnce(&mut Self, &mut TurnState) -> R,
    ) -> Option<R> {
        let mut dispatch = self.conversation.begin_dispatch()?;
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| body(self, &mut dispatch)));
        self.conversation.finish_dispatch(dispatch);
        match result {
            Ok(value) => Some(value),
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }

    fn agent_project_context(&self) -> protocol::AgentProjectContext {
        smelt_harness::session_host::prompt::project_context(
            &self.core,
            &self.lua,
            smelt_core::lua::ToolVisibility::Interactive,
        )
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
        self.invalidate_notices(super::NoticeInvalidation::Turn);
        self.clear_prompt_prediction();
        self.platform.set_sleep_inhibited(true);
        self.begin_turn();
        self.conversation.begin_prepared_turn();
        self.working.begin(TurnPhase::Working);
        self.ensure_current_context_note();
        self.apply_pending_history_appends_for_request();
    }

    fn publish_turn_input(&mut self, submitted: Option<String>) {
        match submitted {
            Some(text) if !text.is_empty() => self.publish_input_submit(text),
            _ => self.invalidate_prompt_prediction(),
        }
    }

    /// Whether a finished turn exists to continue from, with an error if not.
    fn has_continuation_target(&mut self) -> bool {
        if self.conversation.runtime.turns.last_terminal().is_some() {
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
        source: super::queue::InputSource,
    ) -> TurnStart {
        self.prepare_user_visible_turn();
        let history_len = self.session_history_len();
        let (placement, expand_files, reply) = match source {
            super::queue::InputSource::Prompt(placement) => (
                placement,
                !smelt_core::file_ref::parse_at_file_refs(&content.text_content()).is_empty(),
                None,
            ),
            super::queue::InputSource::Literal(reply) => (None, false, reply),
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

    /// Reads stored history and expands file references off the UI thread when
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
            input.expand_files(self.core.workspace.clone(), self.workspace.cwd().to_owned());
        }
        if !input.needs_io() {
            return self.finish_request_input(dispatch, submission, input.prepare(|| false));
        }
        let events = self.platform.app_event_sender();
        let request = self
            .conversation
            .submissions
            .input_operations
            .request(move |token| {
                let outcome = input.prepare(|| token.cancelled());
                if !token.cancelled() {
                    let _ = events.send(super::AppEvent::TurnInputPrepared(Box::new(
                        TurnInputPrepared {
                            request_id: token.generation,
                            outcome,
                        },
                    )));
                }
            });
        let start = match request {
            Ok(request_id) => {
                self.conversation.submissions.pending = Some(PendingTurn {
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
        };
        self.request_urgent_render();
        start
    }

    /// Force can replace a direct prompt, but must not drop a dequeued message.
    pub(super) fn defer_queued_interrupt(&mut self) -> bool {
        let front = self.queue().request_ids().next();
        let Some(pending) = self.conversation.submissions.pending.as_mut() else {
            return false;
        };
        if !pending
            .submission
            .restore_prompt
            .as_ref()
            .is_some_and(|input| input.from_queue)
        {
            return false;
        }
        pending.submission.interrupt_after_dispatch = front;
        true
    }

    pub(super) fn handle_turn_input_prepared(&mut self, result: TurnInputPrepared) {
        let submissions = &mut self.conversation.submissions;
        if !submissions.input_operations.is_current(result.request_id) {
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
        self.request_urgent_render();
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
                self.end_failed_submission(submission.reply, submission.restore_prompt, &message);
                self.notify_turn_error_sticky(message);
                false
            }
        };
        if !started {
            return TurnStart::UNAVAILABLE;
        }
        // A forced request replaces this turn. Never also steer it into this turn.
        if submission
            .interrupt_after_dispatch
            .is_some_and(|id| self.queue().request_ids().next() == Some(id))
        {
            self.interrupt_with_next_queued();
        } else {
            schedule::steer(self);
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

    pub(crate) fn begin_agent_turn(
        &mut self,
        display: &str,
        content: Content,
        sent_at_ms: u64,
    ) -> TurnStart {
        self.begin_agent_turn_from(
            display,
            content,
            sent_at_ms,
            super::queue::InputSource::Prompt(None),
        )
    }

    pub(crate) fn begin_agent_turn_from(
        &mut self,
        display: &str,
        content: Content,
        sent_at_ms: u64,
        source: super::queue::InputSource,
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
                if let super::queue::InputSource::Literal(Some(reply)) = source {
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
            .submissions
            .next_operation_id
            .checked_add(1)
            .expect("accepted operation ID overflow");
        self.conversation.submissions.next_operation_id = operation_id;
        debug_assert!(!self.turn_submission_is_pending());
        self.conversation.submissions.pending = Some(PendingTurn {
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
        smelt_harness::session_host::turn::announce_start(&mut self.core);
        self.pump_lua();
        let Some(PendingTurn {
            submission,
            phase: PendingPhase::Context { turn, .. },
        }) = self.conversation.submissions.pending.take_if(|pending| {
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

    pub(super) fn preserve_pending_prompt_submission(
        &mut self,
        mut recovery: PendingPromptRecovery,
    ) {
        recovery.record_applied_edit(crate::input::prompt_ctx_ref(&self.ui).buf);
        if let Some(pending) = self.conversation.submissions.pending.as_mut() {
            pending.submission.restore_prompt = Some(recovery);
        }
    }

    pub(super) fn restore_rejected_input(&mut self, recovery: PendingPromptRecovery) {
        let mut pctx = crate::input::prompt_ctx_mut(&mut self.ui);
        self.prompt.restore_failed_submission(&mut pctx, recovery);
        let _ = self.queue_prompt_text_changed_if_dirty();
    }

    fn end_failed_submission(
        &mut self,
        reply: Option<smelt_core::host::TurnReply>,
        recovery: Option<PendingPromptRecovery>,
        message: &str,
    ) {
        if let Some(reply) = reply {
            reply.finish(Err(message.into()));
        }
        if let Some(recovery) = recovery {
            self.restore_rejected_input(recovery);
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
        let turn_id = self.conversation.runtime.turns.next_id();
        let PreparedTurnDispatch {
            turn,
            system_prompt,
            tools,
            mode,
            fast_mode,
        } = dispatch;
        self.conversation.applied_mode = mode.clone();
        self.conversation.applied_reasoning_effort = turn.reasoning_effort.clone();
        if let Err(error) = smelt_harness::session_host::turn::start(
            self,
            smelt_harness::session_host::turn::TurnRequest {
                turn_id,
                reply,
                input: turn.input,
                mode,
                model_target: turn.model_target,
                request_config: turn.request_config,
                reasoning_effort: turn.reasoning_effort,
                fast_mode,
                system_prompt,
                tools,
                history,
            },
        ) {
            self.conversation.set_active(None);
            self.platform.set_sleep_inhibited(false);
            self.working.finish(TurnOutcome::Failed);
            self.notify_application_error_sticky(error.into());
            return false;
        }
        smelt_perf::perf::record_value("agent:dispatch:start_turn:turn_id", turn_id);
        smelt_perf::perf::record_value(
            "agent:dispatch:start_turn:at_us",
            smelt_perf::perf::timestamp_us(),
        );
        self.save_session();

        self.conversation.set_active(Some(TurnState {
            turn_id,
            pending: Vec::new(),
            submitted_history_idx: turn.submitted_history_idx,
            rewind_history_idx: turn.rewind_history_idx,
            assistant_output_started: false,
            _perf: smelt_perf::perf::begin("agent:turn"),
        }));
        true
    }

    pub(crate) fn turn_submission_is_pending(&self) -> bool {
        self.conversation.submissions.pending.is_some()
    }

    pub(super) fn preparing_input_for_rewind(&self) -> Option<super::rewind::RewindInput> {
        let pending = self.conversation.submissions.pending.as_ref()?;
        pending.submission.block_id?;
        if let PendingPhase::Command(command) = &pending.phase {
            return Some(super::rewind::RewindInput {
                text: command.display.clone(),
                images: Vec::new(),
                placement: None,
            });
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
        let mut item = HistoryItem::user(content.clone());
        if let HistoryItem::User {
            display: slot,
            image_placement: placement,
            ..
        } = &mut item
        {
            *slot = display.clone();
            *placement = image_placement.clone();
        }
        super::rewind::rewind_input(&item)
    }

    pub(super) fn pending_turn_rewind_history_index(&self) -> Option<usize> {
        self.conversation
            .submissions
            .pending
            .as_ref()?
            .phase
            .turn()?
            .rewind_history_idx
    }

    fn withdraw_submission(&mut self) -> Option<PendingTurn> {
        let pending = self.conversation.submissions.pending.take()?;
        match &pending.phase {
            PendingPhase::Command(command) => command.preparation.cancel(),
            PendingPhase::Input { .. } => {
                self.conversation.submissions.input_operations.cancel();
            }
            PendingPhase::Context { .. } => {}
        }
        if let Some(id) = pending.submission.block_id {
            self.conversation.remove_accepted_block(id);
        }
        Some(pending)
    }

    pub(super) fn abandon_pending_turn_submission(&mut self) {
        self.withdraw_submission();
    }

    pub(super) fn cancel_pending_turn_submission(&mut self) -> Option<PendingPromptRecovery> {
        self.roll_back_submission()?.restore_prompt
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
            self.end_failed_submission(submission.reply, submission.restore_prompt, message);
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
        self.invalidate_prompt_prediction();
        let lua = self.lua.execution();
        let block = crate::lua::scope_app(self, || {
            crate::app::transcript_rebuild::history_note_to_block(&lua, &history_note)
        });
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
                .then(|| self.conversation.transcript().history().record_count()),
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
        command: PreparingCommand,
        from_queue: bool,
    ) {
        let recovery = command.prompt_recovery(from_queue);
        if self.block_turn_start() {
            command.preparation.cancel();
            self.restore_rejected_input(recovery);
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
        self.conversation.submissions.pending = Some(PendingTurn {
            phase: PendingPhase::Command(command),
            submission: Submission {
                block_id: Some(block_id),
                restore_prompt: Some(recovery),
                ..Default::default()
            },
        });
        self.request_urgent_render();
    }

    fn preparing_command(&self) -> Option<&PreparingCommand> {
        match &self.conversation.submissions.pending.as_ref()?.phase {
            PendingPhase::Command(command) => Some(command),
            _ => None,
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
                schedule::steer(self);
            }
            return;
        };
        let sent_at_ms = command.sent_at_ms;
        let Some(command) = result else {
            self.return_preparing_command_to_prompt();
            return;
        };
        let (display, body, scope) = command.into_turn_parts();
        let Ok(turn) = self.prepare_command_turn(display, body, scope, sent_at_ms) else {
            self.return_preparing_command_to_prompt();
            return;
        };
        let pending = self
            .conversation
            .submissions
            .pending
            .take()
            .expect("matching command");
        self.dispatch_command_turn(turn, pending.submission);
        self.request_urgent_render();
    }

    pub(super) fn return_preparing_command_to_prompt(&mut self) {
        if self.preparing_command().is_some() {
            let recovery = self.cancel_pending_turn_submission();
            self.end_failed_submission(None, recovery, "command could not be prepared");
            self.request_urgent_render();
        }
    }

    pub(crate) fn begin_custom_command_turn(
        &mut self,
        cmd: CustomCommand,
        sent_at_ms: u64,
    ) -> TurnStart {
        let (display, evaluated, scope) = cmd.into_turn_parts();
        self.begin_command_request_turn(
            display,
            evaluated,
            scope,
            CommandTurnStart::Fresh,
            sent_at_ms,
        )
    }

    pub(crate) fn begin_custom_command_continuation(
        &mut self,
        cmd: CustomCommand,
        sent_at_ms: u64,
    ) -> TurnStart {
        let (display, evaluated, scope) = cmd.into_turn_parts();
        self.begin_command_request_turn(
            display,
            evaluated,
            scope,
            CommandTurnStart::ContinueFromLast,
            sent_at_ms,
        )
    }

    fn resolve_command_model_target(
        &mut self,
        overrides: &crate::app::custom_commands::CommandOverrides,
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
                transcript_records: Some(self.conversation.transcript().history().record_count()),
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

    fn record_finished_turn_state(&mut self, mut ui_meta: protocol::TurnMeta) {
        ui_meta.display_tps = ui_meta.display_tps.or_else(|| self.working.display_tps());
        smelt_harness::session_host::turn::record_end(self, ui_meta);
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
        smelt_harness::session_host::turn::TurnControl::Cancel.apply(self);
        self.forget_native_work();
        self.cancel_turn_lua_tasks();
        self.conversation.runtime.turns.invalidate_callbacks();
        self.busy_stack.clear();
        self.discard_pending_transcript_work();
        self.clear_compaction_preview();
    }

    /// Cancels the turn under way, running or still being prepared, before the
    /// conversation is rewound or left. What waited for a running turn goes
    /// with it.
    pub(crate) fn abandon_turn(&mut self) {
        if !self.conversation.is_active() && !self.turn_submission_is_pending() {
            return;
        }
        self.queue_mut().clear();
        self.discard_turn(crate::app::TurnEnd::Cancelled);
    }

    pub(crate) fn resume_paused_turn(&mut self, token: Option<u64>) -> bool {
        let Some(pause) = self.conversation.runtime.turns.pause else {
            return false;
        };
        if self.prompt_input_is_busy()
            || self.modal_blocks_agent()
            || token
                .is_some_and(|token| self.conversation.runtime.turns.continuation != Some(token))
        {
            return false;
        }
        let scope = self.conversation.command.clone();
        let sent_at_ms = protocol::clock::unix_time_ms(self.core.clock.as_ref());
        let started = self
            .begin_command_request_turn(
                String::new(),
                String::new(),
                scope,
                CommandTurnStart::ContinueFromLast,
                sent_at_ms,
            )
            .is_accepted();
        if !started {
            self.conversation.runtime.turns.pause = Some(pause);
            self.conversation.runtime.turns.continuation = None;
        }
        started
    }

    pub(crate) fn discard_turn(&mut self, end: crate::app::TurnEnd) {
        if matches!(end, crate::app::TurnEnd::Cancelled) && self.cancel_session_handoff() {
            return;
        }
        self.cancel_request_hook();
        if self.conversation.is_active() {
            let start_queued = self.finish_turn(end);
            self.conversation.clear_active();
            if start_queued {
                self.start_next_queued_input_if_idle();
            }
        } else if matches!(end, crate::app::TurnEnd::Cancelled) {
            if self.conversation.runtime.turns.pause.is_none() {
                self.conversation.runtime.turns.pause = Some(TurnPause {
                    kind: Some(protocol::ModelErrorKind::Cancelled),
                    retry_at_ms: None,
                });
            }
            self.cancel_turn_work();
            // Archive an interrupted outcome so the prompt bar shows
            // "interrupted" rather than falling back to idle/done.
            self.working.finish(TurnOutcome::Cancelled);
            self.cancel_pending_turn_submission();
            self.start_next_queued_input_if_idle();
        }
    }

    pub(crate) fn record_turn_end(&mut self, end: crate::app::TurnEnd) {
        smelt_harness::session_host::turn::announce_end(self, end);
    }

    pub(crate) fn finish_turn(&mut self, end: crate::app::TurnEnd) -> bool {
        self.cancel_request_hook();
        self.cancel_waiting_approvals(Origin::Turn);
        let _perf = smelt_perf::perf::begin("tui:finish_turn");
        use crate::app::TurnEnd;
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
        self.prompt.cleared_steer = None;
        self.restore_returned_inputs();
        {
            let _perf = smelt_perf::perf::begin("tui:finish_turn:pump_lua");
            self.pump_lua();
        }
        {
            let _perf = smelt_perf::perf::begin("tui:finish_turn:flush_streams");
            self.flush_streaming_thinking();
            self.flush_streaming_text();
            self.clear_tool_drafts();
            self.finish_transcript_turn();
        }

        let notes = self.conversation.runtime.pending.finish(end);
        if let Some(note) = notes.follow_up {
            self.queue_mut()
                .push_front(crate::app::QueueStage::Turn, QueuedInput::Delivery(note));
        }

        let (meta, start_queued) = {
            let _perf = smelt_perf::perf::begin("tui:finish_turn:working_finish");
            match end {
                TurnEnd::Complete => {
                    let start_queued = self.queued_input_can_start();
                    let meta = if start_queued {
                        self.working
                            .finish_and_continue(TurnOutcome::Complete, TurnPhase::Working)
                    } else {
                        self.working.finish(TurnOutcome::Complete)
                    };
                    self.clear_prompt_prediction();
                    (meta, start_queued)
                }
                TurnEnd::Cancelled => {
                    let meta = self.working.finish(TurnOutcome::Cancelled);
                    self.drain_queued_inputs_into_prompt();
                    self.restore_session_metadata_after_rewind(self.session_history_len());
                    (meta, self.queued_input_can_start())
                }
                TurnEnd::Errored { .. } | TurnEnd::NotStarted => {
                    let meta = self.working.finish(TurnOutcome::Failed);
                    (meta, self.queued_input_can_start())
                }
            }
        };

        {
            let _perf = smelt_perf::perf::begin("tui:finish_turn:document_state");
            self.record_finished_turn_state(meta);
        }
        self.apply_history_appends(notes.history);
        self.sync_agent_mode_applied();
        self.sync_reasoning_effort_applied();
        smelt_harness::session_host::turn::finish(self, end);
        if matches!(end, TurnEnd::Complete) {
            self.schedule_session_save();
        } else {
            self.save_session();
        }
        start_queued
    }

    fn queued_input_can_start(&self) -> bool {
        self.queue().has_waiting() && !schedule::is_held(self) && !self.busy_stack.is_busy()
    }

    /// Whether nothing continues the work that just ended, so a session
    /// completion it requested can apply. Background work does not count: it
    /// clears the completion once it wakes the agent.
    pub(super) fn completion_can_apply(&self) -> bool {
        !self.queue().has_waiting()
            && !self.busy_stack.is_busy()
            && !self.continuation_is_scheduled()
            && self.public_attention_reason().is_none()
    }

    pub(super) fn finish_lua_tool(
        &mut self,
        invocation: smelt_core::lua::ToolInvocationContext,
        call_id: String,
        outcome: protocol::ToolOutcome,
        cwd_change: Result<bool, String>,
    ) {
        let protocol::ToolOutcome {
            mut content,
            mut is_error,
            mut metadata,
            display_content,
            attachments,
        } = outcome;
        match cwd_change {
            Ok(true) => {
                annotate_cwd_metadata(&mut metadata, true, None);
            }
            Ok(false) => {}
            Err(error) => {
                if !content.trim().is_empty() {
                    content = format!("{error}\n\nOriginal tool result:\n{content}");
                } else {
                    content.clone_from(&error);
                }
                is_error = true;
                annotate_cwd_metadata(&mut metadata, false, Some(&error));
            }
        }
        smelt_harness::session_host::tools::send_result(
            &mut self.core,
            invocation,
            call_id,
            protocol::ToolOutcome::from_parts(
                content,
                is_error,
                metadata,
                display_content,
                attachments,
            ),
        );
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

    pub(crate) fn handle_job_completed(&mut self, completion: smelt_tools::process::JobCompletion) {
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
    pub(crate) fn enqueue_delivery(
        &mut self,
        note: protocol::HistoryNote,
    ) -> Result<(), &'static str> {
        if self.agent_is_running() || self.conversation.runtime.turns.pause.is_some() {
            self.queue_history_append(protocol::HistoryAppend::append(HistoryItem::note(note)))
        } else {
            self.queue_mut()
                .try_push(crate::app::QueueStage::Turn, QueuedInput::Delivery(note))
                .then_some(())
                .ok_or("delivery queue full")
        }
    }

    /// Ends the calls whose background work no longer runs. Work that ended
    /// unseen, such as before this process started, gets no end time. Work
    /// unknown here may still run in another process that owns the session.
    pub(crate) fn sync_background_calls(&mut self) {
        use smelt_tools::process::BackgroundJobState;

        let jobs = self
            .conversation
            .transcript()
            .history()
            .running_background_jobs();
        if jobs.is_empty() {
            return;
        }
        let session = self.conversation.session().id.clone();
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

    /// Resolves a confirm dialog choice; returns `true` if the agent should be cancelled.
    pub(crate) fn resolve_confirm(
        &mut self,
        (choice, message): (ConfirmChoice, Option<String>),
        entry: &smelt_core::confirms::ConfirmEntry,
    ) -> bool {
        let req = &entry.req;
        let invocation_id = req.invocation_id;
        let tool_name = req.tool_name.as_str();
        if let Some(ref msg) = message {
            let note = match choice {
                ConfirmChoice::Yes => format!("approved: {msg}"),
                ConfirmChoice::Session | ConfirmChoice::SessionPath => {
                    format!("approved for this session: {msg}")
                }
                ConfirmChoice::No => msg.clone(),
            };
            self.set_active_user_message(invocation_id, note);
        }
        match choice {
            ConfirmChoice::Yes | ConfirmChoice::Session | ConfirmChoice::SessionPath => {
                self.set_active_status(invocation_id, ToolStatus::Pending);
                smelt_harness::session_host::permissions::resolve(
                    &mut self.core,
                    entry,
                    choice,
                    message,
                );
                if matches!(choice, ConfirmChoice::Session | ConfirmChoice::SessionPath) {
                    self.recheck_confirms();
                }
                false
            }
            ConfirmChoice::No => {
                self.lua.release_tool_preparation(invocation_id);
                let stops_turn = message.is_none();
                smelt_harness::session_host::permissions::resolve(
                    &mut self.core,
                    entry,
                    choice,
                    message,
                );
                if stops_turn {
                    self.finish_tool(invocation_id, ToolStatus::Denied, None, None);
                    protocol::log::entry(
                        protocol::log::Level::Info,
                        "agent_stop",
                        &serde_json::json!({
                            "reason": "confirm_denied",
                            "tool": tool_name,
                        }),
                    );
                    self.conversation.clear_pending_tools();
                } else {
                    self.deny_pending_tool(req, None);
                }
                stops_turn
            }
        }
    }

    /// `path` as the permission prompt shows it: relative to the cwd or
    /// home, with a trailing `/` for a directory.
    fn prompt_path(&self, path: &std::path::Path) -> String {
        let cwd = self.core.env.cwd();
        let cwd = std::fs::canonicalize(&cwd).unwrap_or(cwd);
        let shown = smelt_tools::path_display::display_path_from(
            &path.to_string_lossy(),
            &cwd,
            self.core.env.home(),
        );
        match (shown.as_str(), path.is_dir()) {
            (".", _) => "./".into(),
            (_, true) if !shown.ends_with('/') => format!("{shown}/"),
            _ => shown,
        }
    }

    /// The decision for a pending request, and the path the prompt names. The
    /// mode or the session approvals may have changed since the engine asked.
    fn permission_check_for_confirm(
        &mut self,
        req: &ConfirmRequest,
    ) -> (Decision, Option<smelt_core::lua::PermissionTarget>) {
        let mode = self.engine_mode().clone();
        smelt_harness::session_host::permissions::recheck(self, mode, req)
    }

    fn deny_pending_tool(
        &mut self,
        req: &ConfirmRequest,
        dispatched: Option<&mut Vec<PendingTool>>,
    ) {
        // The kernel sends ToolRejected next. Keep the same block active until
        // that event retires it together with its pending invocation.
        if req.native.is_none() {
            self.set_active_status(req.invocation_id, ToolStatus::Pending);
            return;
        }
        // Native providers need not send a rejection event.
        self.finish_tool(req.invocation_id, ToolStatus::Denied, None, None);
        if let Some(pending) = dispatched {
            pending.retain(|tool| tool.invocation_id != req.invocation_id);
        } else {
            self.conversation.remove_pending_tool(req.invocation_id);
            self.native_ui
                .pending
                .retain(|tool| tool.invocation_id != req.invocation_id);
        }
    }

    fn resolve_confirm_by_policy(
        &mut self,
        req: &ConfirmRequest,
        approved: bool,
        handle_id: Option<u64>,
        dispatched: Option<&mut Vec<PendingTool>>,
    ) {
        if let Some(handle_id) = handle_id {
            let decision = if approved { "auto_allow" } else { "auto_deny" };
            self.core.settle_confirm(handle_id, decision);
        }

        if approved {
            self.set_active_status(req.invocation_id, ToolStatus::Pending);
            self.send_permission_decision(req.request_id, true, None);
        } else {
            self.send_permission_decision(req.request_id, false, None);
            self.deny_pending_tool(req, dispatched);
        }
    }

    fn deny_unanswered(&mut self, id: u64, pending: Option<&mut Vec<PendingTool>>) {
        if let Some(entry) = self.core.confirms.get(id) {
            self.resolve_confirm_by_policy(&entry.req.clone(), false, Some(id), pending);
        }
    }

    /// A modal closed without a decision, including plugin teardown. Deny only
    /// this invocation, without cancelling unrelated parallel calls.
    pub(crate) fn release_approval(&mut self, owner: crate::smelt_edit::ModalOwner) {
        if self.lua_candidate_loading() {
            return;
        }
        if let Some((_, id)) = self
            .overlays
            .open_approval
            .take_if(|(open, _)| *open == owner)
        {
            self.deny_unanswered(id, None);
        }
    }

    /// Run the permission policy again on every confirm, open or waiting,
    /// resolving the ones it now allows or denies.
    pub(crate) fn recheck_confirms(&mut self) {
        for handle_id in self.core.confirms.handles() {
            self.recheck_confirm(handle_id);
        }
    }

    /// Returns whether the policy settled the confirm.
    pub(crate) fn recheck_confirm(&mut self, handle_id: u64) -> bool {
        self.confirm_request(handle_id).is_some_and(|req| {
            self.settle_by_policy(&req, Some(handle_id), None)
                .is_break()
        })
    }

    fn confirm_request(&self, handle_id: u64) -> Option<ConfirmRequest> {
        self.core
            .confirms
            .get(handle_id)
            .map(|entry| entry.req.clone())
    }

    /// Settle `req` if the policy allows or denies it. Otherwise the user
    /// decides, about the target it continues with.
    fn settle_by_policy(
        &mut self,
        req: &ConfirmRequest,
        handle_id: Option<u64>,
        dispatched: Option<&mut Vec<PendingTool>>,
    ) -> ControlFlow<(), Option<smelt_core::lua::PermissionTarget>> {
        let (decision, target) = self.permission_check_for_confirm(req);
        let approved = match decision {
            Decision::Allow => true,
            Decision::Deny => false,
            Decision::Error(error) => {
                self.notify_workspace_error_sticky(error);
                return ControlFlow::Continue(target);
            }
            Decision::Ask => return ControlFlow::Continue(target),
        };
        self.resolve_confirm_by_policy(req, approved, handle_id, dispatched);
        ControlFlow::Break(())
    }

    /// Drop the approvals that wait on behalf of `ended`.
    pub(super) fn cancel_waiting_approvals(&mut self, ended: Origin) {
        for handle in self.overlays.deferred_dialogs().confirms_of(ended) {
            self.core.confirms.take(handle);
        }
    }

    /// Dispatches one engine-event control signal; returns the same
    /// `SessionControl` variant so callers can decide whether to continue
    /// draining, end the turn, or surface an error.
    pub(crate) fn dispatch_control(
        &mut self,
        ctrl: SessionControl,
        turn: &mut TurnState,
    ) -> SessionControl {
        self.dispatch_scoped_control(ctrl, &mut turn.pending, Origin::Turn)
    }

    /// `origin` is what the event belongs to. An approval that has to wait is
    /// dropped when its origin ends.
    pub(super) fn dispatch_scoped_control(
        &mut self,
        ctrl: SessionControl,
        pending: &mut Vec<PendingTool>,
        origin: Origin,
    ) -> SessionControl {
        match ctrl {
            SessionControl::Continue | SessionControl::End(_) => ctrl,
            SessionControl::NeedsConfirm(mut req) => {
                if req.tool_name.is_empty() {
                    req.tool_name = pending.last().map(|p| p.name.clone()).unwrap_or_default();
                }
                self.request_approval(*req, pending, origin);
                SessionControl::Continue
            }
        }
    }

    /// Settle `req` by policy, or ask the user once they are free for it.
    /// `pending` holds the tools of the event dispatch under way.
    fn request_approval(
        &mut self,
        req: ConfirmRequest,
        pending: &mut Vec<PendingTool>,
        origin: Origin,
    ) {
        let ControlFlow::Continue(target) = self.settle_by_policy(&req, None, Some(pending)) else {
            return;
        };
        self.set_active_status(req.invocation_id, ToolStatus::Confirm);
        let handle_id = self.core.confirms.wait(req);
        if self.agent_dialog_can_open() {
            self.open_approval(handle_id, target, Some(pending));
        } else {
            self.overlays
                .deferred_dialogs_mut()
                .push_confirm(handle_id, origin);
        }
    }

    /// Open the dialog of an approval whose turn has come, unless the policy
    /// settles it by now.
    pub(super) fn open_waiting_approval(&mut self, handle_id: u64) {
        let Some(req) = self.confirm_request(handle_id) else {
            return;
        };
        if let ControlFlow::Continue(target) = self.settle_by_policy(&req, Some(handle_id), None) {
            self.open_approval(handle_id, target, None);
        }
    }

    fn open_approval(
        &mut self,
        handle_id: u64,
        target: Option<smelt_core::lua::PermissionTarget>,
        dispatched: Option<&mut Vec<PendingTool>>,
    ) {
        let Some(req) = self.confirm_request(handle_id) else {
            return;
        };
        let snapshot = std::rc::Rc::new(smelt_core::signals::ConfirmRequested {
            handle_id,
            tool_name: protocol::displayed_tool_name(req.provider.as_deref(), &req.tool_name),
            summary: req.summary,
            args: req.args,
            access: req.access,
            path: target.as_ref().map(|target| self.prompt_path(&target.path)),
            intent: target.as_ref().map(|target| target.intent.as_str()),
            protected: target.as_ref().is_some_and(|target| target.protected),
            scope: target
                .as_ref()
                .and_then(|target| target.scope.as_deref())
                .map(|scope| self.prompt_path(scope)),
        });
        self.core
            .confirms
            .open(handle_id, target.and_then(|target| target.scope));
        self.guard_dialog_keys();
        self.core
            .signals
            .set_dyn("confirm_requested", snapshot.clone());
        let lua = self.lua.execution();
        let previous = self.ui.active_modal_owner();
        let opened = crate::lua::scope_app(self, move || lua.fire_confirm_open(snapshot));
        let owner = self
            .ui
            .active_modal_owner()
            .filter(|owner| Some(*owner) != previous);
        if let Some(owner) = owner.filter(|_| opened && self.modal_blocks_agent()) {
            self.overlays.open_approval = Some((owner, handle_id));
        } else {
            // Never leave the engine waiting for an absent or broken approval UI.
            self.deny_unanswered(handle_id, dispatched);
            if owner.is_some() {
                self.close_active_modal();
            }
        }
    }

    pub(crate) fn cancel_engine_work(&mut self) {
        if self.cancel_session_handoff() {
            return;
        }
        if self.conversation.runtime.turns.pause.is_some() {
            self.cancel_turn_work();
        } else if !self.drain_queued_inputs_into_prompt() {
            self.discard_turn(crate::app::TurnEnd::Cancelled);
        }
    }
}

fn display_safe_process_id(id: &str) -> String {
    id.chars()
        .map(|ch| if ch.is_control() { '\u{FFFD}' } else { ch })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session_reader(app: &crate::app::test_harness::TestApp) -> smelt_store::SessionReader {
        app.tui
            .core
            .sessions
            .reader(&app.session_id())
            .expect("open stored session")
    }

    fn stored_history(reader: &smelt_store::SessionReader) -> Vec<protocol::HistoryItem> {
        let head = reader.head().expect("read session head");
        reader
            .history_range(0, head.history_len.get())
            .expect("read session history")
    }

    fn stored_last_turn_id(app: &crate::app::test_harness::TestApp) -> u64 {
        session_reader(app)
            .state()
            .expect("read session state")
            .metadata
            .last_turn_id
    }

    fn save_record_backed_session(
        app: &crate::app::test_harness::TestApp,
        session: &smelt_session::Session,
        transcript_text: &str,
    ) {
        app.tui.core.sessions.save(session).expect("save session");
        let address = app.tui.core.sessions.address(session.id.clone());
        let mut transcript = smelt_transcript::content::transcript::Transcript::new();
        transcript.push(smelt_core::Block::Text {
            content: transcript_text.into(),
        });
        crate::session_fixtures::write_transcript_record_suffix(
            &address,
            0,
            &transcript.history.block_records(),
        )
        .expect("save canonical transcript records");
    }

    #[test]
    fn conversation_cancels_context_updates_that_restore_committed_state() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.tui.conversation.append_history_item(HistoryItem::note(
            protocol::HistoryNote::named_context("project", "committed"),
        ));

        app.tui
            .set_context_note("project".into(), Some("pending".into()));
        assert_eq!(app.tui.conversation.runtime.pending.appends().len(), 1);
        app.tui
            .set_context_note("project".into(), Some("committed".into()));
        assert_eq!(app.tui.conversation.runtime.pending.appends().len(), 0);

        app.tui.set_context_note("project".into(), None);
        assert_eq!(app.tui.conversation.runtime.pending.appends().len(), 1);
        app.tui
            .set_context_note("project".into(), Some("committed".into()));
        assert_eq!(app.tui.conversation.runtime.pending.appends().len(), 0);
    }

    #[test]
    fn turn_lifecycle_keeps_active_identity_while_state_is_dispatched() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.start_turn(41);

        let dispatch = app
            .tui
            .conversation
            .begin_dispatch()
            .expect("active turn enters dispatch");
        assert!(!app.tui.conversation.is_active());
        assert_eq!(app.tui.conversation.runtime.turns.active_id(), Some(41));

        app.tui.conversation.finish_dispatch(dispatch);
        assert_eq!(
            app.tui.conversation.active().map(|turn| turn.turn_id),
            Some(41)
        );
    }

    #[test]
    fn dispatched_turn_is_restored_before_panic_resumes() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.start_turn(42);

        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            app.tui.with_dispatched_turn::<()>(|_, _| panic!("boom"));
        }));

        assert!(panic.is_err());
        assert_eq!(app.tui.conversation.runtime.turns.active_id(), Some(42));
        assert_eq!(
            app.tui.conversation.active().map(|turn| turn.turn_id),
            Some(42)
        );
    }

    fn delivery_blocks(app: &crate::app::test_harness::TestApp) -> Vec<String> {
        let history = app.tui.conversation.transcript().history();
        history
            .window()
            .iter()
            .filter_map(|id| history.block(*id))
            .filter_map(|block| match block {
                Block::Delivery { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    fn user_blocks(app: &crate::app::test_harness::TestApp) -> Vec<String> {
        let history = app.tui.conversation.transcript().history();
        history
            .window()
            .iter()
            .filter_map(|id| history.block(*id))
            .filter_map(|block| match block {
                Block::User { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    fn perf_value_max(snapshot: &smelt_perf::perf::Snapshot, label: &str) -> u64 {
        snapshot
            .values
            .iter()
            .find(|row| row.label == label)
            .map(|row| row.max)
            .unwrap_or(0)
    }

    fn assert_perf_value_absent(snapshot: &smelt_perf::perf::Snapshot, label: &str) {
        let value = perf_value_max(snapshot, label);
        assert_eq!(value, 0, "{label} recorded {value}, expected no samples");
    }

    fn assert_perf_value_at_most(snapshot: &smelt_perf::perf::Snapshot, label: &str, max: u64) {
        let value = perf_value_max(snapshot, label);
        assert!(
            value <= max,
            "{label} recorded max {value}, expected <= {max}"
        );
    }

    fn assert_no_full_request_start_reads(snapshot: &smelt_perf::perf::Snapshot) {
        for label in [
            "store:history:read_all",
            "store:history:read_all_rows",
            "store:session:load_full_snapshot",
            "store:session:full_snapshot_rows_read",
            "store:transcript:search_blob_full",
            "store:transcript:read_records_full",
            "store:transcript:records_full_loaded",
            "session:rebuild_transcript_full_fallback",
            "session:display_only_load_full",
            "transcript:build_from_session:history_items",
        ] {
            assert_perf_value_absent(snapshot, label);
        }
    }

    fn large_saved_session_app(history_len: usize) -> crate::app::test_harness::TestApp {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        let mut session = app.new_session();
        session.first_user_message = Some("old user 0".into());
        session.history = (0..history_len)
            .map(|idx| {
                if idx.is_multiple_of(2) {
                    HistoryItem::user(Content::text(format!("old user {idx}")))
                } else {
                    HistoryItem::Assistant(protocol::AssistantStep::terminal(
                        Some(Content::text(format!("old assistant {idx}"))),
                        None,
                        Vec::new(),
                    ))
                }
            })
            .collect();
        app.load_session(session);
        app.tui.ensure_current_context_note();
        app.tui.apply_pending_history_appends_for_request();
        app.save_session();
        app.flush_persist();
        app
    }

    #[test]
    fn starting_user_turn_dismisses_visible_notification() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.tui
            .notify_turn_error_sticky("rate limit exceeded".to_string());
        assert!(app.toast().is_some());

        app.start_submitted_turn("try again");

        assert!(app.toast().is_none());
    }

    #[test]
    fn literal_submission_reports_missing_model_to_the_waiter() {
        let mut app = crate::app::test_harness::TestApp::builder()
            .without_model()
            .build();
        let (reply, receipt) = smelt_core::host::TurnReply::channel();
        schedule::submit(
            &mut app.tui,
            schedule::Literal {
                text: "hello".into(),
                sent_at_ms: 0,
                reply: Some(reply),
            },
        )
        .unwrap();
        app.tui.start_next_queued_input_if_idle();
        assert!(
            matches!(receipt.state(), smelt_core::host::SubmissionState::Failed { error } if error.to_string().contains("no model"))
        );
        assert!(!app.tui.queue().has_waiting());
    }

    #[test]
    fn steer_that_cannot_start_a_turn_stays_queued() {
        let mut app = crate::app::test_harness::TestApp::builder()
            .without_model()
            .build();
        schedule::submit(
            &mut app.tui,
            schedule::Literal {
                text: "hello".into(),
                sent_at_ms: 0,
                reply: None,
            },
        )
        .unwrap();
        app.tui.start_next_queued_input_if_idle();
        assert_eq!(app.state().queued_inputs, ["hello"]);
    }

    #[test]
    fn unqueueing_leaves_messages_from_agents_out_of_the_prompt() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        assert!(app.run_lua("_G.busy = smelt.work.busy('busy')"));
        app.push_queued_message("mine".to_string());
        app.tui
            .enqueue_delivery(protocol::HistoryNote::delivery(
                protocol::DeliveryEvent::AgentMessage {
                    from: "peer".into(),
                },
                "theirs",
            ))
            .unwrap();
        assert!(app.tui.drain_queued_inputs_into_prompt());
        assert_eq!(app.state().prompt_text, "mine");
        assert_eq!(app.tui.queue().len(), 1);
    }

    #[test]
    fn starting_user_turn_dismisses_turn_start_failure() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.tui.notify_operation_error_sticky(
            crate::app::NotificationOperation::TurnStart,
            "missing credentials".to_string(),
        );

        app.start_submitted_turn("try again");

        assert!(app.toast().is_none());
    }

    #[test]
    fn starting_user_turn_preserves_session_notification() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        let session_id = app.session_id();
        app.tui
            .notify_session_error_sticky("session failure".to_string());

        app.start_submitted_turn("try again");

        assert!(app.toast().is_some_and(|notification| {
            notification.scope == "session"
                && notification.session_id == Some(session_id)
                && notification.summary == "session failure"
        }));
    }

    #[test]
    fn starting_user_turn_preserves_application_notification() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.tui
            .notify_application_error_sticky("application failure".to_string());

        app.start_submitted_turn("try again");

        assert!(app.toast().is_some_and(|notification| {
            notification.scope == "application" && notification.summary == "application failure"
        }));
    }

    #[test]
    fn starting_command_continuation_dismisses_visible_notification() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.start_submitted_turn("previous");
        app.discard_turn(crate::app::TurnEnd::Complete);
        app.wait_for_turn_dispatch();
        app.tui
            .notify_turn_error_sticky("quota exceeded".to_string());
        assert!(app.toast().is_some());

        app.tui.begin_command_request_turn(
            "continue".into(),
            String::new(),
            crate::app::CommandScope::default(),
            crate::app::CommandTurnStart::ContinueFromLast,
            0,
        );
        app.wait_for_turn_dispatch();

        assert!(app.toast().is_none());
    }

    #[test]
    fn user_turn_commits_request_before_dispatch_without_duplicate_history() {
        let mut app = crate::app::test_harness::TestApp::builder().build();

        app.start_submitted_turn("first request");

        assert!(matches!(
            app.tui.conversation.document().history().items().last(),
            Some(HistoryItem::User { content, .. }) if content.text_content() == "first request"
        ));
        let payload = app
            .drain_engine_sends()
            .into_iter()
            .find_map(|cmd| match cmd {
                protocol::UiCommand::StartTurn(payload) => Some(payload),
                _ => None,
            })
            .expect("turn dispatched");
        assert_eq!(
            payload.history.items().unwrap().items.len(),
            app.tui.conversation.history_len() - 1
        );
        assert_eq!(
            payload.input.provider_content().text_content(),
            "first request"
        );

        app.flush_persist();
        let loaded = crate::app::history::load_saved_session(
            &app.tui.core.sessions,
            &app.tui.conversation.session().id,
        )
        .expect("session saved");
        assert!(matches!(
            loaded.history.last(),
            Some(HistoryItem::User { content, .. }) if content.text_content() == "first request"
        ));
    }

    #[test]
    fn terminal_turn_saves_final_history_and_turn_id() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.start_submitted_turn("finish me");
        let turn_id = app.current_turn_id().unwrap();
        app.session_append_history(HistoryItem::assistant(protocol::AssistantStep::terminal(
            Some(Content::text("finished")),
            None,
            Vec::new(),
        )));

        app.discard_turn(crate::app::TurnEnd::Complete);
        app.tui.save_session_and_flush();

        assert_eq!(stored_last_turn_id(&app), turn_id);
        assert!(matches!(
            stored_history(&session_reader(&app)).last(),
            Some(HistoryItem::Assistant { .. })
        ));
    }

    #[test]
    fn escape_interrupt_is_not_blocked_by_busy_persistence() {
        let mut app = crate::app::test_harness::TestApp::builder()
            .with_vim(true)
            .build();
        app.start_submitted_turn("interrupt while persistence is busy");
        app.press(crossterm::event::KeyCode::Esc);
        assert!(app.agent_running(), "first Escape is the local Vim action");
        app.flush_persist();
        let release = app.pause_persistence();

        let started = std::time::Instant::now();
        app.press(crossterm::event::KeyCode::Esc);
        let elapsed = started.elapsed();
        release.send(()).expect("resume persistence actor");

        assert!(!app.agent_running(), "Escape cancels the agent");
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "interrupt waited {elapsed:?} for busy session persistence"
        );
        let flush = app.flush_persist();
        assert!(
            matches!(
                flush,
                smelt_session::writer::PersistenceFlushOutcome::Durable
            ),
            "cancel did not become durable: {flush:?}"
        );
    }

    #[test]
    fn first_message_rewind_restores_input_while_the_writer_is_busy() {
        for vim in [false, true] {
            for to_start in [false, true] {
                let mut app = crate::app::test_harness::TestApp::builder()
                    .with_vim(vim)
                    .build();
                app.start_submitted_turn("first request");
                app.flush_persist();
                let turn_id = app.tui.conversation.runtime.turns.active_id().unwrap();
                let release = app.pause_persistence();

                if to_start {
                    app.rewind_to_history_index(None, vim);
                    app.type_text("first request");
                } else {
                    app.press(crossterm::event::KeyCode::Esc);
                    app.press(crossterm::event::KeyCode::Esc);
                    app.wait_for_rewind();
                }
                assert!(!app.agent_running());
                assert_eq!(app.state().prompt_text, "first request");
                assert!(app.tui.conversation.runtime.turns.pause.is_none());
                assert!(app
                    .model_history()
                    .iter()
                    .all(|item| !matches!(item, HistoryItem::User { .. })));

                app.press(crossterm::event::KeyCode::Enter);
                app.wait_for_turn_dispatch();
                assert!(app.agent_running());
                assert!(app.state().queued_inputs.is_empty());
                release.send(()).unwrap();
                let flush = app.flush_persist();
                assert!(
                    matches!(
                        flush,
                        smelt_session::writer::PersistenceFlushOutcome::Durable
                    ),
                    "{flush:?}"
                );
                assert!(!app.tui.queue().has_waiting());
                assert_eq!(
                    app.model_history().iter().filter(|item| matches!(item, HistoryItem::User { content, .. } if content.text_content() == "first request")).count(),
                    1
                );
                assert_ne!(
                    app.tui.conversation.runtime.turns.active_id(),
                    Some(turn_id)
                );
            }
        }
    }

    #[test]
    fn rewind_during_active_turn_is_not_blocked_by_persistence() {
        let mut app = large_saved_session_app(4);
        let rewind_history_idx = app.tui.rewind_turns().unwrap()[0].history_idx;
        app.start_submitted_turn("rewind this active turn");
        app.flush_persist();
        let release = app.pause_persistence();

        let started = std::time::Instant::now();
        app.rewind_to_history_index(Some(rewind_history_idx), false);
        let elapsed = started.elapsed();
        release.send(()).expect("resume persistence actor");

        assert!(!app.agent_running(), "rewind cancels the active turn");
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "rewind waited {elapsed:?} for canonical turn cancellation"
        );
        app.wait_for_rewind();
        app.flush_persist();
        assert_eq!(stored_history(&session_reader(&app)).len(), 0);
    }

    #[test]
    fn reset_fails_promptly_when_current_session_persistence_is_busy() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.session_append_history(protocol::HistoryItem::note(protocol::HistoryNote::context(
            "durable baseline",
        )));
        app.tui.save_session_and_flush();
        let original_id = app.session_id();
        app.session_append_history(protocol::HistoryItem::note(protocol::HistoryNote::context(
            "preserve this change",
        )));
        let release = app.pause_persistence();

        let started = std::time::Instant::now();
        app.reset_session();
        let elapsed = started.elapsed();

        assert_eq!(
            app.tui.conversation.session().id,
            original_id,
            "failed reset keeps the current session"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "reset waited {elapsed:?} for busy session persistence"
        );
        release.send(()).expect("resume persistence actor");
        app.flush_persist();
        assert_eq!(stored_history(&session_reader(&app)).len(), 2);
    }

    #[test]
    fn session_switch_fails_promptly_when_current_persistence_is_busy() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.session_append_history(protocol::HistoryItem::note(protocol::HistoryNote::context(
            "switch target",
        )));
        app.tui.push_block(smelt_core::Block::Text {
            content: "switch target transcript".into(),
        });
        app.tui.save_session_and_flush();
        let target_id = app.session_id();
        app.reset_session();
        let current_id = app.session_id();
        app.session_append_history(protocol::HistoryItem::note(protocol::HistoryNote::context(
            "current baseline",
        )));
        app.tui.save_session_and_flush();
        app.session_append_history(protocol::HistoryItem::note(protocol::HistoryNote::context(
            "preserve current change",
        )));
        let release = app.pause_persistence();

        let started = std::time::Instant::now();
        let loaded = app.tui.load_session_by_id(&target_id);
        let elapsed = started.elapsed();

        assert!(!loaded, "busy persistence prevents the session switch");
        assert_eq!(
            app.tui.conversation.session().id,
            current_id,
            "failed switch keeps the current session"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "session switch waited {elapsed:?} for busy session persistence"
        );
        release.send(()).expect("resume persistence actor");
        app.flush_persist();
        assert_eq!(stored_history(&session_reader(&app)).len(), 2);
    }

    #[test]
    fn fork_waits_for_busy_persistence_without_blocking_the_ui() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.session_append_history(protocol::HistoryItem::note(protocol::HistoryNote::context(
            "durable fork baseline",
        )));
        app.tui.save_session_and_flush();
        let original_id = app.session_id();
        app.session_append_history(protocol::HistoryItem::note(protocol::HistoryNote::context(
            "preserve before fork",
        )));
        let session_ids_before = app
            .tui
            .core
            .sessions
            .store()
            .ids_with_prefix("", u32::MAX)
            .expect("list sessions before fork");
        let release = app.pause_persistence();

        let started = std::time::Instant::now();
        app.tui.fork_session();
        let elapsed = started.elapsed();

        assert_eq!(
            app.tui.conversation.session().id,
            original_id,
            "a fork that is not saved keeps the current session"
        );
        assert_eq!(
            app.tui
                .core
                .sessions
                .store()
                .ids_with_prefix("", u32::MAX)
                .expect("list sessions after fork"),
            session_ids_before,
            "a waiting fork does not publish a partial destination"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "fork waited {elapsed:?} for busy session persistence"
        );
        release.send(()).expect("resume persistence actor");
        app.wait_for_session_lifecycle();
        assert_ne!(app.session_id(), original_id);
        assert_eq!(stored_history(&session_reader(&app)).len(), 2);
    }

    #[test]
    fn fork_that_cannot_be_saved_keeps_the_session_writable() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.session_append_history(protocol::HistoryItem::note(protocol::HistoryNote::context(
            "durable fork baseline",
        )));
        app.tui.save_session_and_flush();
        let original_id = app.session_id();
        app.session_append_history(protocol::HistoryItem::note(protocol::HistoryNote::context(
            "unsaved before fork",
        )));
        app.inject_commit_failure(smelt_store::StoreError::Cancelled);

        app.fork_session();

        assert_eq!(app.session_id(), original_id);
        assert!(!app.session_is_read_only());
        app.tui.save_session_and_flush();
        assert_eq!(stored_history(&session_reader(&app)).len(), 2);
    }

    #[test]
    fn deleting_a_fork_source_keeps_the_fork_while_its_writer_is_busy() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.session_append_history(protocol::HistoryItem::note(protocol::HistoryNote::context(
            "fork before delete",
        )));
        app.tui.push_block(smelt_core::Block::Text {
            content: "fork before delete transcript".into(),
        });
        app.tui.save_session_and_flush();
        let source_id = app.session_id();
        app.fork_session();
        assert_ne!(app.tui.conversation.session().id, source_id);
        app.set_lua_string_global("SOURCE_SESSION_ID", source_id.clone())
            .expect("install source session id");
        let release = app.pause_persistence();

        let result = app.run_lua_result("assert(smelt.sessions.delete(SOURCE_SESSION_ID))");

        release.send(()).expect("resume persistence actor");
        assert!(result.is_ok(), "{result:?}");
        assert!(app.tui.core.sessions.reader(&source_id).is_err());
        app.flush_persist();
        assert_eq!(stored_history(&session_reader(&app)).len(), 1);
    }

    #[test]
    fn session_load_rebuilds_the_transcript_of_a_session_saved_without_one() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        let mut target = app.new_session();
        target
            .history
            .push(protocol::HistoryItem::user(protocol::Content::text(
                "recordless prompt",
            )));
        target.history.push(protocol::HistoryItem::assistant(
            protocol::AssistantStep::terminal(
                Some(protocol::Content::text("recordless reply")),
                None,
                Vec::new(),
            ),
        ));
        let target_id = target.id.clone();
        app.tui
            .core
            .sessions
            .save(&target)
            .expect("save recordless resume target");
        app.set_lua_string_global("TARGET_SESSION_ID", target_id.clone())
            .expect("install target session id");

        app.run_lua_result("smelt.sessions.load(TARGET_SESSION_ID)")
            .expect("request session load through the user-facing API");
        app.wait_for_session_lifecycle();

        assert_eq!(app.tui.conversation.session().id, target_id);
        let shows_prompt = app
            .tui
            .conversation
            .transcript()
            .history()
            .block_records()
            .iter()
            .any(|record| {
                matches!(
                    &record.block,
                    smelt_transcript::transcript_model::Block::User { text, .. }
                        if text == "recordless prompt"
                )
            });
        assert!(shows_prompt, "the transcript is rebuilt from the history");
        app.save_session_and_flush();
        let head = session_reader(&app).state().expect("read session").head;
        assert!(
            head.transcript_record_count.get() > 0,
            "the rebuilt records are saved"
        );
        assert_eq!(head.history_len.get(), 2);
    }

    #[test]
    fn session_load_adoption_does_not_wait_for_writer_release() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.ensure_writer_ready();
        app.tui.show_user_message("retained source");
        app.save_session_and_flush();
        let source_id = app.session_snapshot().id.clone();
        let release = app.pause_persistence();
        let target = app.new_session();
        let target_id = target.id.clone();
        save_record_backed_session(&app, &target, "resume destination");
        app.set_lua_string_global("TARGET_SESSION_ID", target_id.clone())
            .unwrap();
        app.run_lua_result("smelt.sessions.load(TARGET_SESSION_ID)")
            .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let elapsed = loop {
            if let Some(event) = app.try_recv_app_event() {
                let completed = matches!(&event, crate::app::AppEvent::SessionLoadCompleted(_));
                let started = std::time::Instant::now();
                app.handle_app_event(event);
                if completed {
                    break started.elapsed();
                }
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        };
        wait_for_source_close(&mut app);
        let retained_id = app.session_snapshot().id.clone();
        let retained_actor = app.tui.conversation.open().has_saver();
        let display = app.render_unsettled_silent().text();
        app.animate_with_virtual_clock();
        let mut dots = std::collections::HashSet::new();
        for _ in 0..8 {
            let started = std::time::Instant::now();
            let rendered = app.advance_animation(150);
            let frame = rendered.text();
            let dot = app
                .working_dot_style(&rendered)
                .expect("styled working dot");
            assert!(frame.contains('●'), "{frame}");
            dots.insert(dot);
            assert!(started.elapsed() < std::time::Duration::from_millis(250));
        }
        assert!(
            dots.len() >= 4,
            "the coal must keep breathing while the UI waits"
        );
        app.type_text("draft during resume");
        assert_eq!(app.state().prompt_text, "draft during resume");
        for key in [3, 12] {
            let started = std::time::Instant::now();
            app.press(crossterm::event::KeyCode::F(key));
            app.render_unsettled_silent();
            assert!(started.elapsed() < std::time::Duration::from_millis(250));
            app.press(crossterm::event::KeyCode::F(key));
        }
        release.send(()).unwrap();
        assert!(
            elapsed < std::time::Duration::from_millis(100),
            "resume adoption blocked UI for {elapsed:?}"
        );
        assert_eq!(retained_id, source_id);
        assert!(retained_actor);
        assert!(display.contains("retained source"));
        app.wait_for_session_lifecycle();
        assert_eq!(app.session_snapshot().id, target_id);
        app.render_silent();
        assert!(app
            .render_unsettled_silent()
            .text()
            .contains("resume destination"));
        app.assert_invariants();
    }

    #[test]
    fn session_resume_reuses_preparation_only_when_head_and_layout_are_unchanged() {
        for change in ["unchanged", "head", "width", "height"] {
            let mut app = crate::app::test_harness::TestApp::builder().build();
            app.ensure_writer_ready();
            app.tui.show_user_message("source display");
            app.save_session_and_flush();
            let mut target = app.new_session();
            save_record_backed_session(&app, &target, "destination display");
            let release = app.pause_persistence();
            app.set_lua_string_global("TARGET_SESSION_ID", target.id.clone())
                .unwrap();
            smelt_perf::perf::clear();
            smelt_perf::perf::set_enabled(true);
            app.run_lua_result("smelt.sessions.load(TARGET_SESSION_ID)")
                .unwrap();
            wait_for_session_load_result(&mut app);
            wait_for_source_close(&mut app);
            match change {
                "head" => {
                    target
                        .history
                        .push(protocol::HistoryItem::user(Content::text(
                            "new destination user",
                        )));
                    save_record_backed_session(&app, &target, "updated destination display");
                }
                "width" => app.feed_one(crate::app::test_harness::SourceEvent::Resize {
                    width: app.tui.last_width + 10,
                    height: app.tui.last_height,
                }),
                "height" => app.feed_one(crate::app::test_harness::SourceEvent::Resize {
                    width: app.tui.last_width,
                    height: app.tui.last_height + 10,
                }),
                _ => {}
            }
            release.send(()).unwrap();
            app.wait_for_session_lifecycle();
            let perf = smelt_perf::perf::snapshot();
            smelt_perf::perf::set_enabled(false);
            let prepared = perf
                .durations
                .iter()
                .find(|row| row.label == "session:resume:prepare")
                .unwrap()
                .count;
            let reused = perf
                .values
                .iter()
                .find(|row| row.label == "session:resume:reused")
                .map_or(0, |row| row.count);
            assert_eq!(
                prepared,
                if change == "unchanged" { 1 } else { 2 },
                "{change}"
            );
            assert_eq!(reused, usize::from(change == "unchanged"), "{change}");
            assert_eq!(app.session_snapshot().id, target.id);
            assert_eq!(
                app.tui
                    .conversation
                    .document()
                    .history()
                    .navigation()
                    .user_turn_count(),
                usize::from(change == "head")
            );
            app.render_silent();
            let frame = app.render_unsettled_silent().text();
            assert!(
                frame.contains(if change == "head" {
                    "updated destination display"
                } else {
                    "destination display"
                }),
                "{frame}"
            );
            app.assert_invariants();
        }
    }

    fn wait_for_session_load_result(app: &mut crate::app::test_harness::TestApp) {
        let deadline = crate::app::test_harness::wait_deadline();
        loop {
            if let Some(event) = app.try_recv_app_event() {
                let completed = matches!(&event, crate::app::AppEvent::SessionLoadCompleted(_));
                app.handle_app_event(event);
                if completed {
                    return;
                }
            }
            crate::app::test_harness::assert_before(deadline, "session read");
            std::thread::yield_now();
        }
    }

    fn wait_for_source_close(app: &mut crate::app::test_harness::TestApp) {
        let deadline = crate::app::test_harness::wait_deadline();
        while !app.tui.session_load.is_releasing_source() {
            crate::app::test_harness::assert_before(deadline, "source session close");
            app.tui.drain_persist_reports();
            app.tui.poll_session_adoption();
            std::thread::yield_now();
        }
    }

    #[test]
    fn session_load_saves_the_source_before_adopting_the_target() {
        use crate::app::history::tests::{session_reader, stored_transcript};

        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.ensure_writer_ready();
        app.tui.show_user_message("first source message");
        app.save_session_and_flush();
        let source_id = app.session_id();
        let target = app.new_session();
        save_record_backed_session(&app, &target, "loaded destination");
        let release = app.pause_persistence();
        app.tui.show_user_message("last source message");
        app.tui.request_session_load(&target.id);
        wait_for_session_load_result(&mut app);
        app.tui.drain_persist_reports();
        assert_eq!(app.session_id(), source_id);

        release.send(()).unwrap();
        app.wait_for_session_lifecycle();

        assert_eq!(app.session_id(), target.id);
        assert!(app
            .render_unsettled_silent()
            .text()
            .contains("loaded destination"));
        let source = stored_transcript(&session_reader(&app, &source_id));
        assert!(source
            .iter()
            .any(|record| record.preview_text().contains("last source message")));
        app.assert_invariants();
    }

    #[test]
    fn cancelling_session_load_during_release_retains_and_reopens_source() {
        let mut app = crate::app::test_harness::TestApp::builder()
            .with_vim(false)
            .build();
        app.ensure_writer_ready();
        app.tui.show_user_message("retained source");
        app.save_session_and_flush();
        let source_id = app.session_snapshot().id.clone();
        let target = app.new_session();
        save_record_backed_session(&app, &target, "cancelled destination");
        let release = app.pause_persistence();
        app.tui.request_session_load(&target.id);
        wait_for_session_load_result(&mut app);
        wait_for_source_close(&mut app);
        app.tui.publish_diff_signals();
        app.render_unsettled_silent();
        let busy: bool = app.eval_lua("return smelt.work.is_busy()").unwrap();
        assert!(busy);
        app.press(crossterm::event::KeyCode::Esc);
        app.press(crossterm::event::KeyCode::Esc);
        app.tui.drain_persist_reports();
        assert_eq!(app.session_snapshot().id, source_id);
        assert!(app.tui.conversation.open().has_saver());
        release.send(()).unwrap();
        app.wait_for_session_lifecycle();
        assert_eq!(app.session_snapshot().id, source_id);
        assert!(app.tui.conversation.open().has_saver());
        assert!(!app.tui.busy_stack.is_busy());
        app.session_append_history(protocol::HistoryItem::user(Content::text(
            "after cancelled resume",
        )));
        app.save_session_and_flush();
        assert_eq!(app.session_message_count(), 1);
        app.assert_invariants();
    }

    #[test]
    fn latest_session_load_during_release_adopts_only_latest_destination() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.ensure_writer_ready();
        app.tui.show_user_message("retained source");
        app.save_session_and_flush();
        let source_id = app.session_snapshot().id.clone();
        let first = app.new_session();
        save_record_backed_session(&app, &first, "obsolete destination");
        let latest = app.new_session();
        save_record_backed_session(&app, &latest, "latest destination");
        let release = app.pause_persistence();
        app.tui.request_session_load(&first.id);
        wait_for_session_load_result(&mut app);
        wait_for_source_close(&mut app);
        app.tui.request_session_load(&latest.id);
        wait_for_session_load_result(&mut app);
        assert_eq!(app.session_snapshot().id, source_id);
        release.send(()).unwrap();
        app.wait_for_session_lifecycle();
        assert_eq!(app.session_snapshot().id, latest.id);
        assert!(!app.tui.busy_stack.is_busy());
        app.assert_invariants();
    }

    #[test]
    fn session_load_close_timeout_preserves_source_and_can_retry() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.ensure_writer_ready();
        app.tui.show_user_message("retained source");
        app.save_session_and_flush();
        let source_id = app.session_snapshot().id.clone();
        let target = app.new_session();
        save_record_backed_session(&app, &target, "retry destination");
        let resume = app.pause_persistence();
        app.tui.request_session_load(&target.id);
        wait_for_session_load_result(&mut app);
        wait_for_source_close(&mut app);
        let deadline_ms = smelt_session::writer::DEFAULT_PERSISTENCE_DEADLINE.as_millis() as u64;
        app.feed_one(crate::app::test_harness::SourceEvent::Tick(deadline_ms - 1));
        app.tui.drain_persist_reports();
        assert!(app.tui.session_load.is_pending());
        app.feed_one(crate::app::test_harness::SourceEvent::Tick(1));
        app.tui.drain_persist_reports();
        assert!(!app.tui.session_load.is_pending());
        assert_eq!(app.session_snapshot().id, source_id);
        assert!(app.tui.conversation.open().has_saver());
        assert!(!app.tui.busy_stack.is_busy());
        resume.send(()).unwrap();
        app.tui.request_session_load(&target.id);
        app.wait_for_session_lifecycle();
        assert_eq!(app.session_snapshot().id, target.id);
        app.assert_invariants();
    }

    #[test]
    fn source_mutation_during_release_cancels_adoption_without_losing_work() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.ensure_writer_ready();
        app.tui.show_user_message("retained source");
        app.save_session_and_flush();
        let source_id = app.session_snapshot().id.clone();
        let target = app.new_session();
        save_record_backed_session(&app, &target, "obsolete destination");
        let release = app.pause_persistence();
        app.tui.request_session_load(&target.id);
        wait_for_session_load_result(&mut app);
        wait_for_source_close(&mut app);
        app.session_append_history(protocol::HistoryItem::user(Content::text(
            "retained mutation",
        )));
        release.send(()).unwrap();
        app.wait_for_session_lifecycle();
        assert_eq!(app.session_snapshot().id, source_id);
        assert_eq!(app.session_message_count(), 1);
        app.save_session_and_flush();
        assert_eq!(session_reader(&app).head().unwrap().history_len.get(), 1);
        app.assert_invariants();
    }

    #[test]
    fn same_session_resume_refreshes_after_final_source_save() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.ensure_writer_ready();
        app.session_append_history(protocol::HistoryItem::user(Content::text("stored user")));
        app.tui.show_user_message("stored user");
        app.save_session_and_flush();
        let source_id = app.session_snapshot().id.clone();
        let resume = app.pause_persistence();
        app.session_append_history(protocol::HistoryItem::user(Content::text("unsaved user")));
        app.tui.show_user_message("unsaved user");
        app.tui.request_session_load(&source_id);
        wait_for_session_load_result(&mut app);
        resume.send(()).unwrap();
        app.wait_for_session_lifecycle();
        assert_eq!(app.session_snapshot().id, source_id);
        assert_eq!(app.session_message_count(), 2, "adopted pre-flush snapshot");
        app.render_silent();
        assert!(app
            .render_unsettled_silent()
            .text()
            .contains("unsaved user"));
        app.assert_invariants();
    }

    #[test]
    fn latest_session_load_request_wins_without_head_of_line_blocking() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        let mut first = app.new_session();
        first
            .history
            .push(protocol::HistoryItem::note(protocol::HistoryNote::context(
                "stale resume target",
            )));
        let first_id = first.id.clone();
        save_record_backed_session(&app, &first, "stale resume transcript");
        let mut latest = app.new_session();
        latest
            .history
            .push(protocol::HistoryItem::note(protocol::HistoryNote::context(
                "latest resume target",
            )));
        let latest_id = latest.id.clone();
        save_record_backed_session(&app, &latest, "latest resume transcript");
        let current_id = app.session_id();
        let (started, release) = app.tui.session_load.hold_next();
        app.set_lua_string_global("FIRST_SESSION_ID", first_id.clone())
            .expect("install first session id");
        app.set_lua_string_global("LATEST_SESSION_ID", latest_id.clone())
            .expect("install latest session id");

        app.run_lua_result("smelt.sessions.load(FIRST_SESSION_ID)")
            .expect("request first session load");
        started
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("first session load did not take a worker slot");
        app.run_lua_result("smelt.sessions.load(LATEST_SESSION_ID)")
            .expect("request latest session load");
        assert_eq!(app.tui.conversation.session().id, current_id);

        // The first worker slot stays occupied until the second load has been adopted.
        app.wait_for_session_lifecycle();
        assert_eq!(app.tui.conversation.session().id, latest_id);
        drop(release);
        assert_eq!(app.session_message_count(), 1);
    }

    #[test]
    fn title_target_beyond_current_history_is_rejected() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.session_append_history(HistoryItem::user(Content::text("current request")));
        let history_len = app.session_message_count();
        let snapshots = app.tui.conversation.session().metadata_snapshots.clone();

        app.set_session_title(
            "Future title".into(),
            "future-title".into(),
            Some(history_len + 1),
        );

        assert_eq!(app.tui.conversation.session().title, None);
        assert_eq!(app.tui.conversation.session().metadata_snapshots, snapshots);
    }

    #[test]
    fn session_resume_interrupts_running_turn_without_redispatch() {
        let runtime = tempfile::tempdir().expect("create shared runtime root");
        let session_id;
        let turn_id;
        {
            let mut app = crate::app::test_harness::TestApp::builder()
                .with_runtime_home(runtime.path())
                .build();
            app.start_submitted_turn("before restart");
            turn_id = app.current_turn_id().expect("turn starts");
            let _ = app.flush_persist();
            session_id = app.session_id();
            assert_eq!(stored_last_turn_id(&app), turn_id);
        }

        let mut resumed = crate::app::test_harness::TestApp::builder()
            .with_runtime_home(runtime.path())
            .build();
        resumed.clear_actions();
        let prepared = crate::app::session_load::prepare_session_load(
            &resumed.tui.core.sessions,
            &session_id,
            80,
            24,
            &|| false,
        )
        .unwrap();
        assert!(resumed.tui.install_prepared_session_load(prepared));
        assert!(resumed.tui.conversation.open().writer_is_opening());
        let title = resumed.tui.conversation.session().title.clone();
        resumed
            .eval_lua::<()>("smelt.session.set_title('blocked while opening')")
            .unwrap();
        assert_eq!(resumed.tui.conversation.session().title, title);
        assert!(resumed.toast().unwrap().summary.contains("still opening"));
        resumed.wait_for_session_lifecycle();

        assert_eq!(
            resumed.session_id(),
            session_id,
            "resume failed: {:?}",
            resumed.toast()
        );
        assert!(!resumed.agent_running());
        assert!(resumed.actions().iter().all(|action| !matches!(
            action,
            crate::app::test_harness::Action::EngineSend(command)
                if matches!(command.as_ref(), protocol::UiCommand::StartTurn(_))
        )));
        assert_eq!(
            resumed.tui.conversation.runtime.turns.last_terminal(),
            Some(turn_id)
        );
        assert!(!resumed.tui.conversation.open().is_read_only());
        resumed.start_submitted_turn("after restart");
        assert_eq!(resumed.current_turn_id(), Some(turn_id + 1));
    }

    #[test]
    fn request_start_dispatches_store_history_without_full_reads() {
        const BASE_HISTORY_LEN: usize = 128;
        let mut app = large_saved_session_app(BASE_HISTORY_LEN);
        let old_history_len = app.tui.session_history_len();
        assert!(old_history_len >= BASE_HISTORY_LEN);

        smelt_perf::perf::set_enabled(true);
        smelt_perf::perf::clear();
        app.start_submitted_turn("new request");
        let snapshot = smelt_perf::perf::snapshot();
        smelt_perf::perf::set_enabled(false);

        assert_no_full_request_start_reads(&snapshot);
        assert_perf_value_at_most(&snapshot, "store:history:dirty_suffix_rows", 1);
        assert_perf_value_at_most(&snapshot, "store:session:history_rows_inserted", 1);
        assert_perf_value_at_most(&snapshot, "store:transcript:dirty_record_suffix_rows", 1);
        assert_perf_value_at_most(&snapshot, "store:transcript:record_db_rows_inserted", 1);

        let payload = app
            .drain_engine_sends()
            .into_iter()
            .find_map(|cmd| match cmd {
                protocol::UiCommand::StartTurn(payload) => Some(payload),
                _ => None,
            })
            .expect("turn dispatched");
        assert_eq!(
            payload.history.items().unwrap().coordinates,
            protocol::ModelHistoryCoordinates::canonical()
        );
        assert_eq!(
            payload.history.items().unwrap().items.len(),
            old_history_len
        );
        assert_eq!(
            payload.input.provider_content().text_content(),
            "new request"
        );
        assert_eq!(app.tui.session_history_len(), old_history_len + 1);
    }

    #[test]
    fn request_start_appends_clear_for_deep_named_context() {
        const TRAILING_HISTORY_LEN: usize = 1024;
        let mut app = crate::app::test_harness::TestApp::builder().build();
        let mut session = app.new_session();
        session.first_user_message = Some("old user".into());
        session
            .history
            .push(HistoryItem::note(protocol::HistoryNote::named_context(
                "goal", "old goal",
            )));
        session.history.extend((0..TRAILING_HISTORY_LEN).map(|idx| {
            if idx.is_multiple_of(2) {
                HistoryItem::user(Content::text(format!("old user {idx}")))
            } else {
                HistoryItem::Assistant(protocol::AssistantStep::terminal(
                    Some(Content::text(format!("old assistant {idx}"))),
                    None,
                    Vec::new(),
                ))
            }
        }));
        app.load_session(session);
        app.tui.ensure_current_context_note();
        app.tui.apply_pending_history_appends_for_request();
        app.save_session();
        app.flush_persist();

        app.tui.set_context_note("goal".into(), None);
        smelt_perf::perf::set_enabled(true);
        smelt_perf::perf::clear();
        app.start_submitted_turn("new request");
        let snapshot = smelt_perf::perf::snapshot();
        smelt_perf::perf::set_enabled(false);

        assert_no_full_request_start_reads(&snapshot);
        assert_perf_value_at_most(&snapshot, "store:history:dirty_suffix_rows", 2);
        assert_perf_value_at_most(&snapshot, "store:session:history_rows_inserted", 2);
        assert_perf_value_at_most(&snapshot, "store:session:history_rows_deleted", 0);
        let tail = app
            .tui
            .session_history_range(
                app.session_message_count().saturating_sub(2)..app.session_message_count(),
            )
            .unwrap();
        assert!(tail[0]
            .as_note()
            .is_some_and(|note| note.context_name() == Some("goal") && note.text().is_empty()));
        assert!(matches!(tail[1], HistoryItem::User { .. }));
    }

    #[test]
    fn command_turn_metadata_snapshot_matches_committed_request() {
        let mut app = crate::app::test_harness::TestApp::builder().build();

        app.ensure_writer_ready();
        assert!(app
            .tui
            .begin_command_request_turn(
                "/fix".into(),
                "fix it".into(),
                crate::app::CommandScope::default(),
                crate::app::CommandTurnStart::Fresh,
                0,
            )
            .is_accepted());
        app.wait_for_turn_dispatch();
        assert!(app.agent_running(), "test app has a usable model");

        assert_eq!(
            app.tui.conversation.session().first_user_message.as_deref(),
            Some("/fix")
        );
        assert_eq!(
            app.tui
                .conversation
                .session()
                .metadata_snapshots
                .as_slice()
                .last()
                .map(|(idx, _)| *idx),
            Some(app.session_message_count())
        );
        assert!(matches!(
            app.session_history().last(),
            Some(HistoryItem::User {
                display: Some(display),
                command: true,
                ..
            }) if display == "/fix"
        ));
        let transcript = app.tui.conversation.transcript().history();
        assert!(transcript
            .window()
            .last()
            .and_then(|id| transcript.block(*id))
            .is_some_and(|block| matches!(
                block,
                Block::User {
                    text,
                    command: true,
                    ..
                } if text == "/fix"
            )));
        assert!(app.drain_engine_sends().into_iter().any(|command| matches!(
            command,
            protocol::UiCommand::StartTurn(payload)
                if matches!(payload.input, protocol::StartTurnInput::User { command: true, .. })
        )));
    }

    #[test]
    fn expanding_at_file_records_absolute_path_as_read() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("note.txt");
        std::fs::write(&file, "hello\nworld").unwrap();

        let mut app = crate::app::test_harness::TestApp::builder()
            .with_cwd(tmp.path())
            .build();
        app.type_text("summarize @note.txt");
        app.press(crossterm::event::KeyCode::Esc);
        app.press(crossterm::event::KeyCode::Enter);
        app.wait_for_turn_dispatch();
        let expanded = app
            .drain_engine_sends()
            .into_iter()
            .find_map(|command| match command {
                protocol::UiCommand::StartTurn(payload) => {
                    Some(payload.input.provider_content().text_content().into_owned())
                }
                _ => None,
            })
            .expect("prepared request");

        let path = file.to_string_lossy();
        assert!(expanded.contains(&format!(
            "<attached_file path=\"{path}\" tool=\"read_file\" already_read=\"true\" source=\"user_attachment\">"
        )));
        assert!(expanded.contains("Called the read_file tool with the following input:"));
        assert!(expanded.contains("\nhello"));
        assert!(app.tui.core.files.has(&path));
    }

    #[test]
    fn expanding_at_notebook_uses_notebook_renderer() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("nb.ipynb");
        std::fs::write(
            &file,
            r##"{"cells":[{"cell_type":"markdown","id":"intro","source":["# Title\n"]}]}"##,
        )
        .unwrap();

        let mut app = crate::app::test_harness::TestApp::builder()
            .with_cwd(tmp.path())
            .build();
        app.type_text("summarize @nb.ipynb");
        app.press(crossterm::event::KeyCode::Esc);
        app.press(crossterm::event::KeyCode::Enter);
        app.wait_for_turn_dispatch();
        let expanded = app
            .drain_engine_sends()
            .into_iter()
            .find_map(|command| match command {
                protocol::UiCommand::StartTurn(payload) => {
                    Some(payload.input.provider_content().text_content().into_owned())
                }
                _ => None,
            })
            .expect("prepared request");

        let path = file.to_string_lossy();
        assert!(expanded.contains(&format!(
            "<attached_file path=\"{path}\" tool=\"read_file\" already_read=\"true\" source=\"user_attachment\">"
        )));
        assert!(expanded.contains("Called the read_file tool with the following input:"));
        assert!(expanded.contains("--- Cell 0 [markdown] id=intro ---"));
        assert!(app.tui.core.files.has(&path));
    }

    #[test]
    fn lua_delivery_starts_idle_turn_and_stages_messages_while_running() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.eval_lua::<()>("assert(smelt.session.deliver({event='custom', topic='alarm', label='Review due', body='Check CI'}))").unwrap();
        app.tui.start_next_queued_input_if_idle();
        app.wait_for_turn_dispatch();
        assert_eq!(delivery_blocks(&app), vec!["Review due"]);
        assert!(user_blocks(&app).is_empty());
        app.eval_lua::<()>(
            "assert(smelt.session.deliver({event='agent_message', from='peer', body='CI passed'}))",
        )
        .unwrap();
        assert_eq!(delivery_blocks(&app), vec!["Review due"]);
        assert_eq!(
            app.tui
                .conversation
                .runtime
                .pending
                .appends()
                .last()
                .unwrap()
                .item,
            protocol::HistoryItem::note(protocol::HistoryNote::delivery(
                protocol::DeliveryEvent::AgentMessage {
                    from: "peer".into()
                },
                "CI passed"
            ))
        );
    }

    #[test]
    fn idle_job_completion_starts_turn_with_delivery_block() {
        let mut app = crate::app::test_harness::TestApp::builder().build();

        app.tui
            .handle_job_completed(smelt_tools::process::JobCompletion {
                id: "1234".into(),
                name: None,
                exit_code: Some(0),
                termination: protocol::JobTermination::Exited,
                output: String::new(),
            });

        app.wait_for_turn_dispatch();
        assert!(app.tui.agent_is_running());
        assert_eq!(user_blocks(&app), Vec::<String>::new());
        assert_eq!(
            delivery_blocks(&app),
            vec!["background process 1234 finished successfully"]
        );
    }

    #[test]
    fn idle_oom_completion_starts_turn_with_distinct_delivery() {
        let mut app = crate::app::test_harness::TestApp::builder().build();

        app.tui
            .handle_job_completed(smelt_tools::process::JobCompletion {
                id: "proc_123".into(),
                name: None,
                exit_code: None,
                termination: protocol::JobTermination::OutOfMemory,
                output: String::new(),
            });

        app.wait_for_turn_dispatch();
        assert!(app.tui.agent_is_running());
        assert_eq!(
            delivery_blocks(&app),
            vec!["background process proc_123 was terminated after an out-of-memory event"]
        );
    }

    #[test]
    fn delivery_resize_keeps_transcript_cursor_in_bounds() {
        let mut app = crate::app::test_harness::TestApp::builder().build();

        app.tui
            .handle_job_completed(smelt_tools::process::JobCompletion {
                id: String::new(),
                name: None,
                exit_code: None,
                termination: protocol::JobTermination::Signaled,
                output: String::new(),
            });
        app.render_silent();
        app.feed_one(crate::app::test_harness::SourceEvent::Resize {
            width: 1,
            height: 12,
        });
        app.render_silent();
        app.feed_one(crate::app::test_harness::SourceEvent::Resize {
            width: 50,
            height: 1,
        });
        app.render_silent();

        app.assert_invariants();
    }

    #[test]
    fn running_agent_job_completion_queues_delivery_append() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.start_turn(7);

        let before = app
            .tui
            .conversation
            .runtime
            .pending
            .appends()
            .iter()
            .map(|append| append.item.clone())
            .collect::<Vec<_>>();

        app.tui
            .handle_job_completed(smelt_tools::process::JobCompletion {
                id: "4242".into(),
                name: None,
                exit_code: Some(9),
                termination: protocol::JobTermination::Exited,
                output: String::new(),
            });

        assert!(delivery_blocks(&app).is_empty());
        let expected = protocol::HistoryItem::note(protocol::HistoryNote::delivery(
            protocol::DeliveryEvent::process_ended(
                "4242",
                Some(9),
                protocol::JobTermination::Exited,
            )
            .ended_at(protocol::clock::unix_time_ms(app.tui.core.clock.as_ref())),
            "",
        ));
        let after = app
            .tui
            .conversation
            .runtime
            .pending
            .appends()
            .iter()
            .map(|append| append.item.clone())
            .collect::<Vec<_>>();
        assert_eq!(&after[..before.len()], before.as_slice());
        assert_eq!(&after[before.len()..], std::slice::from_ref(&expected));

        let delivery_appends: Vec<_> = app
            .tui
            .conversation
            .runtime
            .pending
            .appends()
            .iter()
            .filter(|append| append.is_delivery())
            .collect();
        assert_eq!(delivery_appends.len(), 1);
        assert_eq!(delivery_appends[0].item, expected);
    }

    #[test]
    fn queued_delivery_starts_delivery_turn() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        let note = protocol::HistoryNote::notice("background process 77 exited");
        let text = note.text().to_string();

        assert!(
            app.tui
                .start_queued_input(crate::app::QueuedInput::Delivery(note))
                .is_ok(),
            "test app has a usable model"
        );

        app.wait_for_turn_dispatch();
        assert!(app.tui.agent_is_running());
        assert_eq!(delivery_blocks(&app), vec![text]);
        assert!(user_blocks(&app).is_empty());
    }

    #[test]
    fn process_status_history_update_stays_out_of_lua_conversation() {
        let mut app = crate::app::test_harness::TestApp::builder().build();

        app.tui
            .handle_job_completed(smelt_tools::process::JobCompletion {
                id: "751225".into(),
                name: None,
                exit_code: Some(1),
                termination: protocol::JobTermination::Exited,
                output: String::new(),
            });
        app.wait_for_turn_dispatch();
        let turn_id = app
            .tui
            .active_agent_turn_id()
            .expect("process turn started");
        let (start_content, current_note) = app
            .drain_engine_sends()
            .into_iter()
            .find_map(|cmd| match cmd {
                protocol::UiCommand::StartTurn(payload) => Some((
                    payload.input.provider_content(),
                    payload.input.note_ref().cloned(),
                )),
                _ => None,
            })
            .expect("process turn dispatched to engine");
        let current_note = current_note.expect("process turn carries typed note");
        let expected_note = protocol::HistoryNote::delivery(
            protocol::DeliveryEvent::process_ended(
                "751225",
                Some(1),
                protocol::JobTermination::Exited,
            )
            .ended_at(protocol::clock::unix_time_ms(app.tui.core.clock.as_ref())),
            "",
        );
        assert_eq!(current_note, expected_note);
        assert_eq!(
            start_content.text_content(),
            protocol::delivery_note(
                protocol::DeliveryChannel::Process,
                "background process 751225 exited with code 1",
                ""
            )
        );

        app.feed_one(crate::app::test_harness::SourceEvent::engine(
            protocol::EngineEvent::Turn(protocol::TurnEvent::HistoryUpdated {
                turn_id,
                update: protocol::HistoryDelta::new(
                    0,
                    vec![
                        HistoryItem::user(Content::text("previous user message")),
                        HistoryItem::note(current_note.clone()),
                    ],
                ),
            }),
        ));

        assert!(matches!(
            &app.session_history()[1],
            HistoryItem::Note(protocol::HistoryNote::Delivery { text, event, .. })
                if text == "background process 751225 exited with code 1"
                    && event.job_id() == Some("751225")
                    && event.exit_code() == Some(1)
        ));

        app.run_lua_result(
            r#"
                smelt.spawn(function()
                    local rows = smelt.sessions.current():conversation({ view = "content" }).rows
                    local contains_marker = false
                    for _, row in ipairs(rows) do
                        if string.find(row.text, "%[smelt:process%]") then
                            contains_marker = true
                        end
                    end
                    read = { #rows, rows[1] and rows[1].text or "", contains_marker }
                end)
                "#,
        )
        .expect("conversation query succeeds");
        app.drive_lua_tasks();
        let (count, first_content, contains_marker): (i64, String, bool) = app
            .eval_lua("return read[1], read[2], read[3]")
            .expect("conversation query returns");

        assert_eq!(count, 1);
        assert_eq!(first_content, "previous user message");
        assert!(!contains_marker);
    }

    #[test]
    fn lua_conversation_limit_returns_recent_rows() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.tui.conversation.replace_history_for_harness(vec![
            HistoryItem::user(Content::text("first user")),
            HistoryItem::note(protocol::HistoryNote::named_context("hidden", "note")),
            protocol::HistoryItem::Assistant(protocol::AssistantStep::terminal(
                Some(Content::text("first assistant")),
                None,
                Vec::new(),
            )),
            HistoryItem::user(Content::text("second user")),
            protocol::HistoryItem::Assistant(protocol::AssistantStep::terminal(
                Some(Content::text("second assistant")),
                None,
                Vec::new(),
            )),
        ]);

        app.run_lua_result(
            r#"
                smelt.spawn(function()
                    local rows = smelt.sessions.current():messages({ limit = 2, view = "content" }).rows
                    read = { #rows, rows[1] and rows[1].text or "", rows[2] and rows[2].text or "" }
                end)
                "#,
        )
        .expect("conversation limit query succeeds");
        app.drive_lua_tasks();
        let (count, first, second): (i64, String, String) = app
            .eval_lua("return read[1], read[2], read[3]")
            .expect("conversation limit query returns");

        assert_eq!(count, 2);
        assert_eq!(first, "second user");
        assert_eq!(second, "second assistant");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelling_turn_does_not_kill_registered_background_process() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        let supervisor = app.tui.core.jobs.clone();
        let id = supervisor
            .spawn_background(
                "echo alive; sleep 30",
                &smelt_tools::process::ShellSpec::default(),
                &app.tui.core.env.cwd(),
                std::time::Instant::now(),
            )
            .await
            .unwrap();
        app.start_turn(1);

        app.cancel();

        assert!(supervisor.snapshot_output(&id).unwrap().running);
        assert_eq!(supervisor.running_count(), 1);
        let _ = supervisor.stop(&id).await;
    }
}
