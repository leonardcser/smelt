use super::agent::PendingTool;
use super::conversation::StreamKind;
use super::queue::QueuedInput;
use super::turn::{is_resumable_turn_error, TurnEnd};
use super::working::{TurnOutcome, TurnPhase};
use super::Session;
use crate::lifecycle::Configured;
use protocol::{EngineEvent, HistoryItem, TurnEvent};
use smelt_core::busy::BusyToken;
use smelt_core::confirms::{ConfirmEntry, Origin};
use smelt_core::part::Part;
use smelt_core::ConfirmRequest;
use smelt_kernel::queue::QueueStage;
use smelt_transcript::content::stream_parser::ToolStart;
use smelt_transcript::transcript_model::{Block, ToolOutput, ToolStatus};
use std::time::Duration;

/// How much engine output one pass of the main loop handles.
const DRAIN_MAX_ITEMS: usize = 64;
const DRAIN_MAX_DURATION: Duration = Duration::from_millis(8);

/// What a native agent does on its own, outside the turns.
#[derive(Default)]
pub(super) struct NativeSession {
    busy: Option<BusyToken>,
    /// A session the host ended. Its reports until the engine confirms the
    /// end predate it.
    ending: Option<String>,
}

/// What an event changes in the turn that it is part of.
#[derive(Default)]
struct EventEffect {
    assistant_output_started: bool,
    end: Option<TurnEnd>,
}

impl EventEffect {
    fn output(started: bool) -> Self {
        Self {
            assistant_output_started: started,
            end: None,
        }
    }

    fn end(end: TurnEnd) -> Self {
        Self {
            assistant_output_started: false,
            end: Some(end),
        }
    }
}

/// Whether a live preview ends at the job's truncation notice, so the final
/// bounded output must replace it.
fn live_output_truncated(live: &smelt_transcript::transcript_content::TranscriptContent) -> bool {
    let read = live.read();
    read.logical_line_count()
        .checked_sub(1)
        .and_then(|last| read.line(last))
        .is_some_and(|line| {
            line.trim_end_matches('\n') == smelt_tools::process::LIVE_OUTPUT_TRUNCATION_NOTICE
        })
}

/// Whether the agent answered with `delta`.
fn holds_answer(delta: &protocol::HistoryDelta) -> bool {
    let mut items = delta.items.iter();
    items.any(|item| matches!(item, HistoryItem::Assistant(_)))
}

impl Session {
    fn dispatch_engine_ask_event(&mut self, event: &EngineEvent) {
        self.with_lua(|lua| lua.answer_ask(event));
    }

    pub(crate) fn publish_visible_token_usage(&mut self, usage: protocol::TokenUsage) {
        self.core
            .signals
            .set_dyn("tokens_used", std::rc::Rc::new(usage));
    }

    pub(crate) fn reset_visible_context_tokens(&mut self) {
        self.publish_visible_token_usage(protocol::TokenUsage {
            context_tokens: Some(0),
            prompt_tokens: Some(0),
            ..Default::default()
        });
    }

    /// A native agent compacts its own context: show the phase while it runs.
    /// Its outcome reaches the transcript as a history note.
    fn show_native_compaction(&mut self, state: protocol::CompactionState) {
        use protocol::CompactionState;
        match state {
            CompactionState::Started => self.begin_native_compaction(),
            CompactionState::Finished { .. } | CompactionState::Stopped => {
                self.end_native_compaction()
            }
            CompactionState::Failed { message } => {
                self.end_native_compaction();
                self.notify_warn(match message {
                    Some(message) => format!("compaction failed: {message}"),
                    None => "compaction failed".into(),
                });
            }
        }
    }

    fn resolve_tool_summary_for_engine_event(
        &mut self,
        tool_name: &str,
        args: &std::collections::HashMap<String, serde_json::Value>,
        summary: protocol::StyledLines,
    ) -> protocol::StyledLines {
        if !summary.is_empty() {
            return summary;
        }
        self.with_lua(|lua| lua.tool_summary(tool_name, args))
    }

    fn begin_tool_block_for_engine_event(&mut self, origin: Origin, start: ToolStart) {
        let ToolStart {
            invocation_id,
            call_id,
            name: tool_name,
            summary,
            args,
            called_at_ms,
            ..
        } = start;
        if self
            .conversation
            .pending_tools()
            .iter()
            .any(|pending| pending.invocation_id == invocation_id)
            || self.core.agents.runs(self.conversation.id()).any(|agent| {
                agent
                    .live_tools
                    .iter()
                    .any(|tool| tool.invocation_id == invocation_id)
            })
        {
            return;
        }
        self.conversation.flush_streaming_thinking();
        self.conversation.flush_streaming_text();
        if !self.promote_tool_draft(
            invocation_id,
            call_id.clone(),
            tool_name.clone(),
            summary.clone(),
            args.clone(),
            called_at_ms,
        ) {
            let now = self.core.clock.instant_now();
            let start = ToolStart {
                invocation_id,
                call_id: call_id.clone(),
                name: tool_name.clone(),
                summary,
                args: args.clone(),
                preview_output: None,
                called_at_ms,
            };
            self.conversation.start_tool(start, now);
        }
        let args = smelt_core::signals::ToolArgs::new(args);
        self.conversation.add_pending_tool(PendingTool {
            origin,
            invocation_id,
            call_id,
            name: tool_name.clone(),
            started_at: self.core.clock.instant_now(),
            args: args.clone(),
        });
        self.core.signals.emit_dyn(
            "tool_start",
            std::rc::Rc::new(smelt_core::signals::ToolStart {
                tool: tool_name,
                args,
            }),
        );
        self.pump_lua();
    }

    fn finish_tool_for_engine_event(
        &mut self,
        invocation_id: protocol::InvocationId,
        result: protocol::ToolOutcome,
        elapsed_ms: Option<u64>,
        status: ToolStatus,
    ) {
        let Some(tool) = self.conversation.take_pending_tool(invocation_id) else {
            return;
        };
        let is_error = result.is_error;
        let mut output = ToolOutput::from_outcome(result);
        if let Some(live) = self
            .conversation
            .active_tool_output_content(invocation_id)
            .filter(|live| !live_output_truncated(live))
        {
            output.content = live;
        }
        let output = Some(Box::new(output));
        let elapsed = elapsed_ms.map(Duration::from_millis);
        let now = self.core.clock.instant_now();
        self.conversation
            .finish_tool(invocation_id, status, output, elapsed, now);
        self.core.signals.emit_dyn(
            "tool_end",
            std::rc::Rc::new(smelt_core::signals::ToolEnd {
                tool: tool.name,
                args: tool.args,
                is_error,
                elapsed_ms,
            }),
        );
        self.pump_lua();
    }

    fn complete_reasoning_summary_part(&mut self, title: Option<String>, content: String) -> bool {
        if title.as_deref().is_none_or(|title| title.trim().is_empty()) && content.trim().is_empty()
        {
            return false;
        }
        self.conversation.flush_streaming_thinking();
        let previous = self.conversation.promote_last_reasoning_summary();
        let block = crate::transcript::reasoning_summary_block(previous.as_ref(), title, &content);
        if let Some(previous) = previous {
            self.conversation.rewrite_block(previous.id, block);
        } else {
            self.push_block(block);
        }
        true
    }

    /// Handles what the engine reports or asks, during a turn and between
    /// turns. Returns `false` if that ended the turn.
    pub fn dispatch_engine_event(&mut self, ev: EngineEvent) -> bool {
        let _perf = smelt_perf::perf::begin("session:dispatch_engine_event");
        if self.clients.questions.answer(&ev) {
            return true;
        }
        self.report_event(&ev);
        let ev = match ev {
            EngineEvent::NativeSessionState {
                session_id,
                active,
                working,
            } => {
                if !active {
                    self.native.ending.take_if(|ending| *ending == session_id);
                    if self.core.native_session.as_deref() == Some(&session_id) {
                        self.end_native_session();
                        self.start_next_queued_input_if_idle();
                    }
                    return true;
                }
                if session_id != self.conversation.id() {
                    self.core.engine.send(protocol::UiCommand::EndNativeSession);
                    return true;
                }
                if self.native.ending.as_deref() == Some(&session_id) {
                    return true;
                }
                self.core.native_session = Some(session_id.clone());
                self.set_native_working(&session_id, working);
                return true;
            }
            EngineEvent::AgentModelsChanged { .. } => {
                if let Err(error) = self.reconcile_runtime() {
                    self.notify_workspace_error_sticky(error);
                }
                return true;
            }
            EngineEvent::NativeHeldNotes { notes } => {
                self.conversation.pending.set_held(notes);
                return true;
            }
            EngineEvent::NativeSessionEvent { session_id, event } => {
                if self.core.native_session.as_deref() == Some(&session_id)
                    && session_id == self.conversation.id()
                    && !self.session_is_read_only()
                {
                    smelt_core::lua::with_task_scope(
                        smelt_core::lua::TaskScope::NativeSession,
                        || {
                            self.dispatch_native_session_event(*event);
                        },
                    );
                }
                return true;
            }
            event => event,
        };
        if self.serve_outside_turn(&ev) {
            return true;
        }
        if !self.agent_is_running() {
            self.handle_idle_engine_event(ev);
            return true;
        }

        match self.handle_turn_event(ev, Origin::Turn) {
            None => {
                self.resume_interrupt();
                true
            }
            Some(end) => {
                self.discard_turn(end);
                false
            }
        }
    }

    /// Handles an event that the running turn shows. Returns how it ended the
    /// turn. Lua that heard of the event may have ended it already.
    fn handle_turn_event(&mut self, event: EngineEvent, origin: Origin) -> Option<TurnEnd> {
        let turn = self.active_agent_turn_id();
        let effect = self.handle_engine_event(event, origin);
        if effect.assistant_output_started {
            self.conversation.turn_answered(turn);
        }
        effect.end.filter(|_| turn == self.active_agent_turn_id())
    }

    /// Handles an event that is no part of the conversation: what agents and
    /// their processes report, and the calls of tools. Returns whether `event`
    /// was one.
    fn serve_outside_turn(&mut self, event: &EngineEvent) -> bool {
        let finished = match event {
            EngineEvent::AgentOutput { event, .. } => event,
            event => event,
        };
        if let EngineEvent::Turn(
            TurnEvent::ToolFinished { invocation_id, .. }
            | TurnEvent::ToolRejected { invocation_id, .. },
        ) = finished
        {
            self.lua.release_tool_preparation(*invocation_id);
        }
        if self.core.observe_agent_event(event) {
            return true;
        }
        match event {
            EngineEvent::NativeProcesses { processes } => {
                self.core.set_native_processes(processes.clone());
            }
            EngineEvent::ActionFailed { action, error } => {
                if let Some(message) = self.core.action_failed(*action, error) {
                    self.notify_error(message);
                }
            }
            EngineEvent::ToolDispatch {
                request_id,
                invocation_id,
                call_id,
                tool_name,
                args,
            } => self.dispatch_tool(
                *request_id,
                *invocation_id,
                call_id.clone(),
                tool_name.clone(),
                args.clone(),
            ),
            EngineEvent::ToolEvaluationRequest {
                request_id,
                invocation_id,
                tool_name,
                args,
                mode,
                ..
            } => self.evaluate_tool(
                *request_id,
                *invocation_id,
                tool_name.clone(),
                args.clone(),
                mode.clone(),
            ),
            _ => return false,
        }
        true
    }

    /// Stops the Lua work of a call the engine cancelled, and settles the
    /// confirmations it was waiting on.
    fn cancel_call(&mut self, id: protocol::InvocationId) {
        self.lua.cancel_tool_tasks(id);
        self.core
            .cancel_confirms(|entry: &ConfirmEntry| entry.req.invocation_id == id);
    }

    pub fn dispatch_engine_output(&mut self, output: engine::EngineOutput) -> bool {
        match output {
            engine::EngineOutput::Event(event) => self.dispatch_engine_event(event),
            engine::EngineOutput::HostCall(call) => {
                self.dispatch_host_call(call);
                true
            }
        }
    }

    /// Handles what the engine said by now, in batches that leave the rest of
    /// the main loop its turn.
    pub fn drain_engine_outputs(&mut self) {
        let started_at = self.core.clock.instant_now();
        for _ in 0..DRAIN_MAX_ITEMS {
            let output = match self.core.engine.try_recv_output() {
                Ok(output) => output,
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => return,
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                    protocol::log::entry(
                        protocol::log::Level::Warn,
                        "engine_stop",
                        &serde_json::json!({
                            "reason": "channel_disconnected",
                            "source": "try_recv_drain",
                        }),
                    );
                    self.clients
                        .questions
                        .fail("engine disconnected before answering the question");
                    if self.agent_is_running() {
                        self.notify_turn_error_sticky("the engine stopped during the turn".into());
                    }
                    self.discard_turn(TurnEnd::FAILED);
                    return;
                }
            };
            let goes_on = self.dispatch_engine_output(output);
            let now = self.core.clock.instant_now();
            let elapsed = now.saturating_duration_since(started_at);
            if !goes_on || elapsed >= DRAIN_MAX_DURATION {
                return;
            }
        }
    }

    /// Brings what the session shows up to date before anyone looks at it.
    pub fn settle_session(&mut self) {
        self.sync_running_tools();
        self.describe_outgrown_drafts();
        // Published after the engine's reports, which can end the turn.
        self.publish_diff_signals();
        self.drain_signals_pending();
        self.conversation.sync_pending_transcript();
    }

    /// Shows how long the running calls take. Their time stands still while the
    /// session waits for its user.
    fn sync_running_tools(&mut self) {
        let now = self.core.clock.instant_now();
        let core = &self.core;
        let blocked = !core.confirms.is_empty() || !core.questions.is_empty();
        self.working.set_paused(blocked);
        self.conversation.set_active_tools_paused(blocked, now);
        self.conversation
            .set_tools_in_background(|call| core.call_in_background(call), now);
        self.conversation.sync_active_tool_elapsed(now);
    }

    /// Drops the queued engine output that belongs to replaced history. What
    /// outlives the history still applies, as the engine reports it only once.
    pub(super) fn discard_stale_engine_events(&mut self) {
        while let Ok(event) = self.core.engine.try_recv() {
            match event {
                EngineEvent::Turn(_)
                | EngineEvent::NativeSessionEvent { .. }
                | EngineEvent::NativeModeChanged { .. }
                | EngineEvent::ContextTokens { .. }
                | EngineEvent::RequestSpeed { .. }
                | EngineEvent::RequestPermission { .. }
                | EngineEvent::ToolDispatch { .. }
                | EngineEvent::ToolEvaluationRequest { .. }
                | EngineEvent::ToolExecutionCancelled { .. }
                | EngineEvent::TurnPreparationError { .. } => {}
                EngineEvent::Ready
                | EngineEvent::Shutdown { .. }
                | EngineEvent::NativeSessionState { .. }
                | EngineEvent::NativeProcesses { .. }
                | EngineEvent::NativeHeldNotes { .. }
                | EngineEvent::AgentUpdated { .. }
                | EngineEvent::AgentOutput { .. }
                | EngineEvent::AgentModelsChanged { .. }
                | EngineEvent::ActionFailed { .. }
                | EngineEvent::RequestAuditError { .. }
                | EngineEvent::EngineAskDelta { .. }
                | EngineEvent::EngineAskDraftRejected { .. }
                | EngineEvent::EngineAskResponse { .. } => {
                    self.dispatch_engine_event(event);
                }
            }
        }
    }

    /// Claude Code works between turns too, such as when it wakes to report a
    /// background task. That work shows as busy and can complete the session
    /// like a turn.
    fn set_native_working(&mut self, session_id: &str, working: bool) {
        let between_turns = !self.agent_is_running();
        if working {
            if between_turns {
                self.core.session_control.begin_native_work(session_id);
                self.conversation.document_mut().set_completed(false);
            }
            if self.native.busy.is_none() {
                // The indicator continues the turn's timer.
                let elapsed = self.working.elapsed().unwrap_or_default();
                let since = std::time::Instant::now()
                    .checked_sub(elapsed)
                    .unwrap_or_else(std::time::Instant::now);
                self.native.busy = Some(self.core.busy.push_token_since("working".into(), since));
            }
            return;
        }
        if let Some(busy) = self.native.busy.take() {
            busy.release();
        }
        if between_turns {
            let applies = self.completion_can_apply();
            let completion = self
                .core
                .session_control
                .finish_native_work(session_id, applies);
            match completion {
                Some(Ok(())) => {
                    self.conversation.document_mut().set_completed(true);
                    self.save_session();
                }
                Some(Err(warning)) => self.notify_warn(warning.into()),
                None => {}
            }
        }
        self.start_next_queued_input_if_idle();
    }

    /// A limit error that the turn can resume from goes to the message log; the
    /// pause line already tells the user. Other errors raise a sticky notice.
    fn report_turn_error(&mut self, message: String, kind: Option<protocol::ModelErrorKind>) {
        let message = if kind == Some(protocol::ModelErrorKind::ContextWindow) {
            format!("{message} Run /compact to retry.")
        } else {
            message
        };
        if is_resumable_turn_error(kind) {
            if let Ok(mut messages) = self.lua.shared().services.messages.lock() {
                messages.append(
                    smelt_core::messages::MessageKind::Error,
                    "smelt".into(),
                    message,
                );
            }
        } else {
            self.notify_turn_error_sticky(message);
        }
    }

    /// Appends what the native session recorded outside the open turn.
    fn append_native_history(&mut self, delta: protocol::HistoryDelta) {
        self.conversation.flush_streaming_thinking();
        self.conversation.flush_streaming_text();
        self.append_engine_history_items(delta.first_index, delta.items);
        self.save_session();
    }

    fn dispatch_native_session_event(&mut self, event: EngineEvent) {
        if self.serve_outside_turn(&event) {
            return;
        }
        if self.agent_is_running()
            && matches!(
                event,
                EngineEvent::RequestPermission { .. } | EngineEvent::ToolExecutionCancelled { .. }
            )
        {
            // The turn shows the call, but the call can outlive the turn, as a
            // background agent's does.
            self.handle_turn_event(event, Origin::NativeSession);
            return;
        }
        match event {
            EngineEvent::Turn(TurnEvent::HistoryAppended { delta, .. })
            | EngineEvent::Turn(TurnEvent::Steered { delta, .. }) => {
                self.append_native_history(delta);
            }
            EngineEvent::NativeModeChanged { mode, .. } => self.sync_native_mode(mode),
            // The session's error does not pause a turn that started after it.
            EngineEvent::Turn(TurnEvent::TurnError { message, kind, .. })
                if self.agent_is_running() =>
            {
                self.report_turn_error(message, kind)
            }
            EngineEvent::Turn(TurnEvent::TurnError {
                message,
                kind,
                retry_at_ms,
            }) => self.record_idle_turn_error(message, kind, retry_at_ms),
            EngineEvent::Turn(TurnEvent::TurnComplete { .. })
            | EngineEvent::TurnPreparationError { .. }
            | EngineEvent::NativeSessionState { .. }
            | EngineEvent::NativeSessionEvent { .. } => {}
            event => {
                self.handle_engine_event(event, Origin::NativeSession);
                self.resume_interrupt();
            }
        }
    }

    fn preserve_submitted_item_in_history_update(
        &mut self,
        first_index: usize,
        mut items: Vec<protocol::HistoryItem>,
    ) -> Vec<protocol::HistoryItem> {
        let Some(submitted_history_idx) = self
            .conversation
            .active()
            .map(|turn| turn.submitted_history_idx)
        else {
            return items;
        };
        let Some(relative_idx) = submitted_history_idx.checked_sub(first_index) else {
            return items;
        };
        let Some(incoming) = items.get(relative_idx) else {
            return items;
        };
        let existing =
            match self.session_history_range(submitted_history_idx..submitted_history_idx + 1) {
                Ok(existing) => existing,
                Err(err) => {
                    self.notify_session_error_sticky(format!(
                        "failed to read canonical session history: {err}"
                    ));
                    return items;
                }
            };
        if let Some(submitted) = existing.first() {
            if submitted != incoming {
                items[relative_idx] = submitted.clone();
            }
        }
        items
    }

    /// Appends what the turn added to the history. Returns how many items were
    /// new.
    fn append_turn_history(&mut self, delta: protocol::HistoryDelta) -> usize {
        self.append_engine_history_items(delta.first_index, delta.items)
    }

    /// The input that the turn took meanwhile joins the history.
    fn take_steers(&mut self, ids: &[protocol::SteerId], delta: protocol::HistoryDelta) {
        self.conversation.flush_streaming_thinking();
        self.conversation.flush_streaming_text();
        // A rejected delta leaves the input in the queue.
        if self.append_turn_history(delta) > 0 {
            for queued in self.queue_mut().steered(ids) {
                if let QueuedInput::Command {
                    line, sent_at_ms, ..
                } = queued
                {
                    self.run_command_line(&line, QueueStage::Request, sent_at_ms);
                }
            }
        }
        self.give_back_returned();
        self.save_session();
    }

    /// The turn ended with an error. The engine tells no more of it.
    fn fail_turn(&mut self, message: String, end: TurnEnd) -> EventEffect {
        self.announce_error(&message);
        let kind = match end {
            TurnEnd::Errored { kind, .. } => kind,
            _ => None,
        };
        self.report_turn_error(message, kind);
        EventEffect::end(end)
    }

    /// Whether `event` is of another turn than the one that runs.
    fn is_stale(&self, event: &EngineEvent) -> bool {
        let turn = match event {
            EngineEvent::Turn(
                TurnEvent::HistoryAppended { turn_id, .. }
                | TurnEvent::HistoryUpdated { turn_id, .. }
                | TurnEvent::Steered { turn_id, .. }
                | TurnEvent::Withdrawn { turn_id, .. }
                | TurnEvent::TurnComplete { turn_id, .. },
            )
            | EngineEvent::ToolExecutionCancelled { turn_id, .. }
            | EngineEvent::NativeModeChanged { turn_id, .. } => *turn_id,
            EngineEvent::TurnPreparationError {
                turn_id,
                session_id,
                ..
            } => {
                if session_id != self.conversation.id() {
                    return true;
                }
                *turn_id
            }
            _ => return false,
        };
        Some(turn) != self.active_agent_turn_id()
    }

    /// Handles an event of the running turn, or of what a native agent does
    /// beside it.
    fn handle_engine_event(&mut self, ev: EngineEvent, origin: Origin) -> EventEffect {
        let turn = self.active_agent_turn_id();
        if origin == Origin::Turn {
            if let (Some(turn), EngineEvent::Turn(ev)) = (turn, &ev) {
                self.clients.observations.observe(turn, ev);
            }
            if self.is_stale(&ev) {
                return EventEffect::default();
            }
            if let EngineEvent::Turn(
                TurnEvent::HistoryAppended { delta, .. }
                | TurnEvent::HistoryUpdated { update: delta, .. }
                | TurnEvent::Steered { delta, .. }
                | TurnEvent::TurnComplete {
                    history: Some(delta),
                    ..
                },
            ) = &ev
            {
                self.conversation.turns.observe_reply(delta);
            }
        }
        let draft_boundary = matches!(
            ev,
            EngineEvent::Turn(TurnEvent::Text { .. })
                | EngineEvent::Turn(TurnEvent::Reasoning { .. })
                | EngineEvent::Turn(TurnEvent::ReasoningPartStarted { .. })
                | EngineEvent::Turn(TurnEvent::ReasoningPartFinished { .. })
                | EngineEvent::Turn(TurnEvent::ToolCallDraftStarted { .. })
                | EngineEvent::Turn(TurnEvent::ToolCallDraftDelta { .. })
                | EngineEvent::Turn(TurnEvent::ToolCallDraftFinished { .. })
        )
        .then(|| self.conversation.response_draft_boundary());
        let effect = match ev {
            EngineEvent::Ready
            | EngineEvent::NativeSessionState { .. }
            | EngineEvent::NativeSessionEvent { .. }
            | EngineEvent::NativeProcesses { .. }
            | EngineEvent::AgentModelsChanged { .. }
            | EngineEvent::ActionFailed { .. }
            | EngineEvent::NativeHeldNotes { .. }
            | EngineEvent::AgentUpdated { .. }
            | EngineEvent::AgentOutput { .. }
            | EngineEvent::ToolDispatch { .. }
            | EngineEvent::ToolEvaluationRequest { .. } => EventEffect::default(),
            EngineEvent::Turn(TurnEvent::HistoryAppended { delta, .. }) => {
                let answered = holds_answer(&delta);
                self.append_turn_history(delta);
                self.save_session();
                EventEffect::output(answered)
            }
            EngineEvent::Turn(TurnEvent::HistoryUpdated { update, .. }) => {
                let answered = holds_answer(&update);
                self.set_history_from(update.first_index, update.items);
                self.save_session();
                EventEffect::output(answered)
            }
            EngineEvent::Turn(TurnEvent::Steered { ids, delta, .. }) => {
                self.take_steers(&ids, delta);
                EventEffect::default()
            }
            EngineEvent::Turn(TurnEvent::TurnComplete { history, meta, .. }) => {
                if let Some(delta) = history {
                    let first = delta.first_index;
                    let items = self.preserve_submitted_item_in_history_update(first, delta.items);
                    self.set_history_from(first, items);
                }
                self.conversation.turns.completed(meta.clone());
                self.announce_complete(meta);
                EventEffect::end(if self.conversation.turns.interrupted() {
                    TurnEnd::Cancelled
                } else {
                    TurnEnd::Complete
                })
            }
            EngineEvent::Turn(TurnEvent::TurnError {
                message,
                kind,
                retry_at_ms,
            }) => self.fail_turn(message, TurnEnd::Errored { kind, retry_at_ms }),
            EngineEvent::TurnPreparationError { message, .. } => {
                self.fail_turn(message, TurnEnd::FAILED)
            }
            EngineEvent::Shutdown { .. } => EventEffect::end(TurnEnd::FAILED),
            EngineEvent::ToolExecutionCancelled { invocation_id, .. } => {
                self.cancel_call(invocation_id);
                EventEffect::default()
            }
            EngineEvent::Turn(TurnEvent::TokenUsage(call)) => {
                self.record_usage(&call);
                if !call.background {
                    self.publish_visible_token_usage(call.usage);
                    if let Some(tps) = call.tokens_per_sec {
                        self.working.record_tokens_per_sec(tps);
                    }
                    self.working.begin(TurnPhase::Working);
                }
                EventEffect::default()
            }
            EngineEvent::ContextTokens { tokens } => {
                let usage = protocol::TokenUsage {
                    context_tokens: Some(tokens),
                    ..Default::default()
                };
                self.record_context(usage.clone());
                self.publish_visible_token_usage(usage);
                EventEffect::default()
            }
            EngineEvent::RequestSpeed { tokens_per_sec } => {
                self.working.record_tokens_per_sec(tokens_per_sec);
                EventEffect::default()
            }
            EngineEvent::Turn(TurnEvent::Compaction { state }) => {
                self.show_native_compaction(state);
                EventEffect::default()
            }
            EngineEvent::Turn(TurnEvent::ToolOutput {
                invocation_id,
                line,
                ..
            }) => {
                self.conversation
                    .append_tool_output_line(invocation_id, line);
                EventEffect::output(true)
            }
            EngineEvent::Turn(TurnEvent::Withdrawn { ids, .. }) => {
                self.queue_mut().withdrawn(&ids);
                self.give_back_returned();
                EventEffect::default()
            }
            EngineEvent::NativeModeChanged { mode, .. } => {
                self.sync_native_mode(mode);
                EventEffect::default()
            }
            EngineEvent::Turn(TurnEvent::ReasoningPartStarted { id, kind }) => {
                if kind == protocol::ReasoningKind::Raw {
                    self.conversation.flush_streaming_thinking();
                } else {
                    self.conversation.start_summary_part(id);
                }
                EventEffect::default()
            }
            EngineEvent::Turn(TurnEvent::ReasoningPartDelta {
                id,
                kind,
                title,
                delta,
            }) => {
                let started = !delta.is_empty();
                let bytes = delta.len();
                match kind {
                    protocol::ReasoningKind::Raw => self
                        .conversation
                        .append_stream_delta(StreamKind::Thinking, delta.clone()),
                    protocol::ReasoningKind::Summary => {
                        self.conversation
                            .append_summary_delta(id, title, delta.clone());
                    }
                }
                self.core.signals.emit_dyn(
                    "stream_delta",
                    std::rc::Rc::new(smelt_core::signals::StreamDelta {
                        kind: "thinking".to_string(),
                        bytes,
                        text: delta,
                        call_id: None,
                        tool_name: None,
                    }),
                );
                EventEffect::output(started)
            }
            EngineEvent::Turn(TurnEvent::ReasoningPartFinished {
                id,
                kind,
                title,
                content,
            }) => {
                if kind == protocol::ReasoningKind::Raw {
                    self.conversation.flush_streaming_thinking();
                    EventEffect::default()
                } else {
                    let finished =
                        self.conversation
                            .finish_summary_part(&id, title.as_deref(), &content);
                    EventEffect::output(
                        finished || self.complete_reasoning_summary_part(title, content),
                    )
                }
            }
            EngineEvent::Turn(TurnEvent::Reasoning {
                kind: protocol::ReasoningKind::Summary,
                title,
                content,
            }) => EventEffect::output(self.complete_reasoning_summary_part(title, content)),
            EngineEvent::Turn(TurnEvent::Reasoning {
                kind,
                title,
                content,
            }) => {
                self.conversation.flush_streaming_thinking();
                EventEffect::output(self.conversation.append_block(Block::Thinking {
                    title,
                    summary_titles: Vec::new(),
                    content: content.into(),
                    kind,
                }))
            }
            EngineEvent::Turn(TurnEvent::ResponseDraftAccepted) => {
                self.conversation.accept_response_draft();
                EventEffect::default()
            }
            EngineEvent::Turn(TurnEvent::ResponseDraftRejected) => {
                self.conversation.reject_response_draft();
                EventEffect::default()
            }
            EngineEvent::Turn(TurnEvent::TextDelta { delta }) => {
                let started = !delta.is_empty();
                let bytes = delta.len();
                self.conversation
                    .append_stream_delta(StreamKind::Text, delta.clone());
                self.core.signals.emit_dyn(
                    "stream_delta",
                    std::rc::Rc::new(smelt_core::signals::StreamDelta {
                        kind: "text".to_string(),
                        bytes,
                        text: delta,
                        call_id: None,
                        tool_name: None,
                    }),
                );
                EventEffect::output(started)
            }
            EngineEvent::Turn(TurnEvent::ToolCallDraftStarted {
                stream_id,
                call_id,
                tool_name,
                native,
            }) => {
                self.handle_tool_draft_started(stream_id, call_id, tool_name, native);
                EventEffect::output(true)
            }
            EngineEvent::Turn(TurnEvent::ToolCallDraftDelta {
                stream_id,
                call_id,
                tool_name,
                delta,
            }) => {
                let started = !delta.is_empty();
                self.handle_tool_draft_delta(stream_id, call_id, tool_name, delta);
                EventEffect::output(started)
            }
            EngineEvent::Turn(TurnEvent::ToolCallDraftFinished {
                stream_id,
                call_id,
                tool_name,
                arguments,
            }) => {
                self.handle_tool_draft_finished(stream_id, call_id, tool_name, arguments);
                EventEffect::output(true)
            }
            EngineEvent::Turn(TurnEvent::Text { content }) => {
                self.conversation.flush_streaming_text();
                let started = self.conversation.append_block(Block::Text {
                    content: content.into(),
                });
                EventEffect::output(started)
            }
            EngineEvent::Turn(TurnEvent::ToolStarted {
                invocation_id,
                call_id,
                tool_name,
                args,
                called_at_ms,
            }) => {
                let summary = self.resolve_tool_summary_for_engine_event(
                    &tool_name,
                    &args,
                    protocol::StyledLines::empty(),
                );
                self.begin_tool_block_for_engine_event(
                    origin,
                    ToolStart {
                        invocation_id,
                        call_id,
                        name: tool_name,
                        summary,
                        args,
                        preview_output: None,
                        called_at_ms,
                    },
                );
                EventEffect::output(true)
            }
            EngineEvent::Turn(TurnEvent::ToolFinished {
                invocation_id,
                result,
                elapsed_ms,
                ..
            }) => {
                let status = if result.is_error {
                    ToolStatus::Err
                } else {
                    ToolStatus::Ok
                };
                self.finish_tool_for_engine_event(invocation_id, result, elapsed_ms, status);
                EventEffect::output(true)
            }
            EngineEvent::Turn(TurnEvent::ToolRejected {
                invocation_id,
                call_id,
                tool_name,
                args,
                result,
                elapsed_ms,
                called_at_ms,
            }) => {
                let summary = self.resolve_tool_summary_for_engine_event(
                    &tool_name,
                    &args,
                    protocol::StyledLines::empty(),
                );
                self.begin_tool_block_for_engine_event(
                    origin,
                    ToolStart {
                        invocation_id,
                        call_id: call_id.clone(),
                        name: tool_name,
                        summary,
                        args,
                        preview_output: None,
                        called_at_ms,
                    },
                );
                let status = if result.is_error {
                    ToolStatus::Err
                } else {
                    ToolStatus::Denied
                };
                self.finish_tool_for_engine_event(invocation_id, result, elapsed_ms, status);
                EventEffect::output(true)
            }
            EngineEvent::RequestPermission {
                request_id,
                invocation_id,
                call_id,
                tool_name,
                provider,
                native,
                args,
                called_at_ms,
                summary,
                access,
            } => {
                let name = protocol::displayed_tool_name(provider.as_deref(), &tool_name);
                let summary = self.resolve_tool_summary_for_engine_event(&name, &args, summary);
                // The turn shows a call made while it runs.
                let shown_by = turn.map_or(origin, |_| Origin::Turn);
                self.begin_tool_block_for_engine_event(
                    shown_by,
                    ToolStart {
                        invocation_id,
                        call_id: call_id.clone(),
                        name,
                        summary: summary.clone(),
                        args: args.clone(),
                        preview_output: None,
                        called_at_ms,
                    },
                );
                let request = ConfirmRequest {
                    invocation_id,
                    call_id,
                    tool_name,
                    provider,
                    native,
                    args,
                    access,
                    summary,
                    request_id,
                };
                if origin == Origin::Turn && self.active_agent_turn_id() != turn {
                    return EventEffect::default();
                }
                self.request_approval(request, origin);
                EventEffect::output(true)
            }
            EngineEvent::Turn(TurnEvent::Retrying { delay_ms, attempt }) => {
                // The retry restarts the turn from the last committed
                // message - any partial streaming text/thinking captured
                // before the failure is obsolete and must not bleed into
                // the next attempt's stream.
                self.conversation.flush_streaming_thinking();
                self.conversation.flush_streaming_text();
                self.conversation.clear_stream_tool_drafts();
                self.working.begin(TurnPhase::Retrying {
                    delay: Duration::from_millis(delay_ms),
                    attempt,
                });
                EventEffect::default()
            }
            EngineEvent::RequestAuditError { message } => {
                self.notify_warn(message);
                EventEffect::default()
            }
            event @ (EngineEvent::EngineAskDelta { .. }
            | EngineEvent::EngineAskDraftRejected { .. }
            | EngineEvent::EngineAskResponse { .. }) => {
                self.dispatch_engine_ask_event(&event);
                EventEffect::default()
            }
        };
        if let Some(first) = draft_boundary {
            self.conversation.track_response_draft_from(first);
        }
        effect
    }

    /// Handle engine events that arrive when no turn is active.
    pub fn handle_idle_engine_event(&mut self, ev: EngineEvent) {
        match ev {
            // A native session keeps what it records before it learns that the
            // host ended the turn, and numbers what follows from there.
            EngineEvent::Turn(
                TurnEvent::HistoryAppended { turn_id, delta }
                | TurnEvent::Steered { turn_id, delta, .. },
            ) if self.core.native_session.is_some()
                && !self.session_is_read_only()
                && !self.conversation.turns.history_replaced_since(turn_id) =>
            {
                self.append_native_history(delta);
            }
            // Stale history snapshots from cancelled/completed turns would overwrite a freshly cleared history.
            EngineEvent::Turn(TurnEvent::HistoryUpdated { .. }) => {}
            EngineEvent::Turn(TurnEvent::TurnComplete {
                turn_id,
                history: Some(history),
                ..
            }) if !history.items.is_empty()
                && !self.conversation.turns.history_replaced_since(turn_id) =>
            {
                // Persist final messages from a cancelled turn without rebuilding the screen.
                self.set_history_from(history.first_index, history.items);
                self.save_session();
            }
            event @ (EngineEvent::EngineAskDelta { .. }
            | EngineEvent::EngineAskDraftRejected { .. }
            | EngineEvent::EngineAskResponse { .. }) => {
                self.dispatch_engine_ask_event(&event);
            }
            EngineEvent::Turn(TurnEvent::TurnError {
                message,
                kind,
                retry_at_ms,
            }) => self.record_idle_turn_error(message, kind, retry_at_ms),
            EngineEvent::RequestAuditError { message } => {
                self.notify_warn(message);
            }
            _ => {}
        }
    }

    /// An error without an open turn. A limit pauses the last turn so it can
    /// resume like a turn the limit stopped.
    fn record_idle_turn_error(
        &mut self,
        message: String,
        kind: Option<protocol::ModelErrorKind>,
        retry_at_ms: Option<u64>,
    ) {
        self.working.finish(TurnOutcome::Failed);
        if is_resumable_turn_error(kind) {
            self.record_turn_end(TurnEnd::Errored { kind, retry_at_ms });
            self.save_session();
        }
        self.report_turn_error(message, kind);
    }

    /// Whether the native session working between turns is all that holds
    /// queued input back. Claude Code takes a prompt while it works on its
    /// own, so the user can send one before that work ends.
    pub(super) fn only_native_work_is_busy(&self) -> bool {
        self.native
            .busy
            .as_ref()
            .is_some_and(|busy| self.core.busy.holds_only(busy))
    }

    /// Forgets the native session's work state. The session outlives a
    /// cancelled turn and reports its work again.
    pub(super) fn forget_native_work(&mut self) {
        self.native.busy = None;
    }

    /// Ends the native session with everything it runs, for history it no
    /// longer matches.
    pub(crate) fn cancel_native_session(&mut self) {
        if self.core.native_session.is_some() {
            self.core.engine.send(protocol::UiCommand::EndNativeSession);
            self.native.ending = self.core.native_session.clone();
            self.end_native_session();
        }
    }

    /// Forgets the retained native session and releases everything scoped to it.
    pub(super) fn end_native_session(&mut self) {
        if let Some(session) = self.core.native_session.take() {
            let completion = self
                .core
                .session_control
                .finish_native_work(&session, false);
            if let Some(Err(warning)) = completion {
                self.notify_warn(warning.into());
            }
        }
        if let Some(busy) = self.native.busy.take() {
            busy.release();
        }
        self.conversation.drop_pending_tools(Origin::NativeSession);
        self.end_native_compaction();
        self.core
            .cancel_confirms(|asked| asked.origin == Origin::NativeSession);
        self.lua.cancel_native_session_tasks();
    }
}
