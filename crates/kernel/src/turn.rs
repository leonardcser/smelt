//! One turn of the model loop: requests to the model, the tool calls
//! it makes, and the history they leave.

mod calls;
mod history;

use crate::control::{Control, Controls};
use crate::errors::{classify_provider_error, is_context_window_error, provider_retry_at_ms};
use crate::estimate::estimate_prompt_tokens;
use crate::services::{
    Events, Hooks, Policy, PreparedRequestMessages, RequestAttempt, RequestDecision,
    RequestPurpose, Services, Tools,
};
use crate::settings::TurnSettings;
use crate::steer::SteerLedger;
use crate::stream::{normalize_reasoning_part, ProviderStreamState};
use crate::usage::usage_event;
use crate::{Budget, BudgetKind, Completion, Outcome, TurnError, TurnStats};
use calls::{ToolReplayGuard, ToolRound};
use protocol::clock::Clock;
use protocol::log;
use protocol::{
    AssistantStep, Content, HistoryItem, Message, ModelError, ModelErrorKind, ModelTarget,
    ReasoningEffort, ReasoningKind, StartTurnInput, TurnEvent, TurnMeta,
};
use smelt_llm::{
    quota_exceeded_message, CancellationToken, ChatOptions, ChatRequestOptions, ChatResponse,
    CompletedReasoningPart, Provider, ProviderClient, ProviderError, ProviderStreamEvent,
    RequestAttemptInfo, ToolDefinition,
};
use std::future::Future;
use std::time::Instant;

/// What a turn runs on.
pub struct Turn {
    pub turn_id: u64,
    pub settings: TurnSettings,
    /// The conversation so far, without the system prompt. History events
    /// index into it.
    pub history: Vec<HistoryItem>,
    /// What the user said, or a note, to start the turn with.
    pub input: StartTurnInput,
    pub budget: Budget,
    /// Reject text answers and require a successful standalone terminal call.
    pub require_terminal_tool: bool,
    pub compaction: Option<crate::Compaction>,
    /// External cancellation only propagates into this turn, never to siblings.
    pub cancel: CancellationToken,
}

impl Turn {
    /// The first turn of a conversation, starting with `input`.
    pub fn new(settings: TurnSettings, input: impl Into<StartTurnInput>) -> Self {
        Self {
            turn_id: 1,
            settings,
            history: Vec::new(),
            input: input.into(),
            budget: Budget::default(),
            require_terminal_tool: false,
            compaction: None,
            cancel: CancellationToken::new(),
        }
    }
}

/// Runs one turn to its end. Every step is reported to
/// [`Services::events`] as it happens, ending with `TurnComplete`. Input
/// from `controls` steers the turn while it runs. Dropping the future
/// cancels the turn without reporting its end.
pub async fn run(turn: Turn, services: Services<'_>, controls: &mut Controls) -> Outcome {
    let timeout = turn.budget.timeout;
    let mut runner = Runner::new(turn, services, controls);
    let cancel = runner.cancel.clone();
    let guard = cancel.clone().drop_guard();
    let result = match timeout {
        None => runner.run().await,
        Some(limit) if limit.is_zero() => {
            runner.emit_messages_snapshot();
            Err(TurnError::BudgetExhausted(BudgetKind::Timeout))
        }
        Some(limit) => {
            let run = runner.run();
            tokio::pin!(run);
            tokio::select! {
                biased;
                () = tokio::time::sleep(limit) => {
                    // Let the interrupted round commit paired results before returning.
                    cancel.cancel();
                    let _ = run.await;
                    Err(TurnError::BudgetExhausted(BudgetKind::Timeout))
                }
                result = &mut run => result,
            }
        }
    };
    guard.disarm();
    if matches!(result, Err(TurnError::BudgetExhausted(_))) {
        runner.commit_steers();
    }
    let meta = runner.complete(matches!(result, Err(TurnError::Interrupted)));
    let totals = runner.accounting.finish();
    runner.stats.provider_attempts = totals.attempts;
    Outcome {
        history: runner
            .history
            .into_iter()
            .filter(|item| !matches!(item, HistoryItem::System { .. }))
            .collect(),
        meta,
        result,
        stats: runner.stats,
        usage: totals.usage,
    }
}

pub(crate) struct Runner<'a> {
    client: ProviderClient,
    provider: Provider,
    clock: &'a dyn Clock,
    tools: &'a dyn Tools,
    policy: &'a dyn Policy,
    hooks: &'a dyn Hooks,
    events: Events<'a>,
    controls: &'a mut Controls,
    cancel: CancellationToken,
    /// Committed conversation history, the system prompt first. Invariant:
    /// every `Assistant` step either has no `invocations` (terminal) or has a
    /// `ToolOutcome` paired with every `ToolCall` the model emitted. In-flight
    /// tool state lives on the stack of a tool round and is folded into a
    /// single `HistoryItem::Assistant` when the round commits.
    history: Vec<HistoryItem>,
    turn_id: u64,
    /// The turn's settings, as controls changed them.
    settings: TurnSettings,
    /// Bumped on every model switch, so a request prepared for the previous
    /// model is prepared again.
    model_revision: u64,
    pending_history_items: Vec<HistoryItem>,
    next_history_changed_from: usize,
    history_revision: u64,
    started_at: Instant,
    tps_samples: Vec<f64>,
    /// Received input waiting for the current request or tool batch to commit.
    pending_steers: Vec<Control>,
    steers: SteerLedger,
    budget: Budget,
    require_terminal_tool: bool,
    unusable_retries: u8,
    stats: TurnStats,
    accounting: crate::usage::Accounting,
    compaction: Option<crate::Compaction>,
}

enum RequestAction {
    Proceed,
    Replaced,
    Finish,
}

struct PreparedRequest {
    estimated_tokens: u32,
    messages: PreparedRequestMessages,
    history_revision: u64,
}

struct LlmCall {
    result: Result<ChatResponse, ProviderError>,
    partial_text: String,
    partial_reasoning: String,
}

const MAX_UNUSABLE_RETRIES: u8 = 2;

impl<'a> Runner<'a> {
    pub(crate) fn new(turn: Turn, services: Services<'a>, controls: &'a mut Controls) -> Self {
        let Services {
            client,
            clock,
            tools,
            policy,
            hooks,
            events,
        } = services;
        let mut runner = Self {
            provider: Provider::for_model(&turn.settings.model, &client),
            client,
            clock,
            tools,
            policy,
            hooks,
            events,
            controls,
            cancel: turn.cancel.child_token(),
            history: Vec::new(),
            turn_id: turn.turn_id,
            settings: turn.settings,
            model_revision: 0,
            pending_history_items: Vec::new(),
            next_history_changed_from: 0,
            history_revision: 0,
            started_at: clock.instant_now(),
            tps_samples: Vec::new(),
            pending_steers: Vec::new(),
            steers: SteerLedger::default(),
            budget: turn.budget,
            require_terminal_tool: turn.require_terminal_tool,
            unusable_retries: 0,
            stats: TurnStats::default(),
            accounting: Default::default(),
            compaction: turn.compaction,
        };
        runner.install_history(turn.input, turn.history);
        runner
    }
}

impl Runner<'_> {
    fn context(&self) -> crate::TurnContext {
        crate::TurnContext::new(
            self.settings.session_id.as_str(),
            self.turn_id,
            self.cancel.child_token(),
        )
    }

    fn emit(&self, event: TurnEvent) {
        (self.events)(event)
    }

    fn fail(
        &self,
        message: String,
        kind: Option<ModelErrorKind>,
        retry_at_ms: Option<u64>,
    ) -> TurnError {
        self.emit(TurnEvent::TurnError {
            message: message.clone(),
            kind,
            retry_at_ms,
        });
        TurnError::Failed(ModelError {
            kind: kind.unwrap_or(ModelErrorKind::Other),
            message,
        })
    }

    fn elapsed_ms_since(&self, start: Instant) -> u64 {
        self.clock.instant_now().duration_since(start).as_millis() as u64
    }

    async fn run(&mut self) -> Result<Completion, TurnError> {
        self.drain_controls();
        self.emit_messages_snapshot();

        let mut first = true;
        let mut context_recovery_attempted = false;
        // A hook may replace the history once per request; a second
        // replacement goes out as it is, so a hook cannot loop the turn.
        let mut history_replaced = false;
        let mut tool_replay_guard = ToolReplayGuard::default();

        loop {
            if !first {
                self.drain_controls();
            }
            first = false;

            if self.cancel.is_cancelled() {
                return Err(TurnError::Interrupted);
            }
            if !context_recovery_attempted
                && self
                    .budget
                    .max_rounds
                    .is_some_and(|max| self.stats.rounds >= max)
            {
                return Err(TurnError::BudgetExhausted(BudgetKind::Rounds));
            }
            self.apply_pending_history_items();
            let request_model_revision = self.model_revision;
            let tool_defs = self.tool_definitions();
            if self.require_terminal_tool
                && !tool_defs
                    .iter()
                    .any(|def| self.tools.is_terminal(&def.function.name))
            {
                return Err(self.fail(
                    "No terminal tool is available for this model.".into(),
                    None,
                    None,
                ));
            }
            let (action, prepared) = self.prepare_request(&tool_defs).await?;
            match action {
                RequestAction::Finish => return Ok(Completion::Finished),
                RequestAction::Replaced if !history_replaced => {
                    history_replaced = true;
                    continue;
                }
                RequestAction::Replaced => log::entry(
                    log::Level::Warn,
                    "prepare_request_replaced_again",
                    &serde_json::json!({}),
                ),
                RequestAction::Proceed => self.commit_steers(),
            }
            if !context_recovery_attempted && self.model_revision == request_model_revision {
                self.compact_if_needed(
                    crate::CompactionReason::Threshold,
                    &tool_defs,
                    Some(&prepared),
                )
                .await?;
            }
            self.drain_controls();
            self.apply_pending_history_items();
            if self.model_revision != request_model_revision {
                continue;
            }
            if self.cancel.is_cancelled() {
                return Err(TurnError::Interrupted);
            }
            if !context_recovery_attempted {
                self.stats.rounds += 1;
            }
            let prepared_messages =
                (prepared.history_revision == self.history_revision).then_some(prepared.messages);
            let LlmCall {
                result,
                partial_text,
                partial_reasoning,
            } = self.call_llm(&tool_defs, prepared_messages).await;
            history_replaced = false;
            let response = match result {
                Ok(response) => response,
                Err(ProviderError::Cancelled) => {
                    if let Some(first_index) =
                        self.commit_partial_assistant(partial_text, partial_reasoning)
                    {
                        self.emit_history_appended_from(first_index);
                    }
                    return Err(TurnError::Interrupted);
                }
                Err(ProviderError::QuotaExceeded { body, resets_at }) => {
                    log::entry(
                        log::Level::Warn,
                        "agent_stop",
                        &serde_json::json!({"reason": "quota_exceeded", "error": body}),
                    );
                    return Err(self.fail(
                        quota_exceeded_message().to_string(),
                        Some(ModelErrorKind::Quota),
                        resets_at.map(|epoch| epoch.saturating_mul(1000)),
                    ));
                }
                Err(error) => {
                    let message = error.to_string().replace('\n', " ");
                    let context_limit = is_context_window_error(&error);
                    log::entry(
                        log::Level::Warn,
                        if context_limit {
                            "context_limit_reached"
                        } else {
                            "agent_stop"
                        },
                        &serde_json::json!({"reason": "llm_error", "error": message.clone()}),
                    );
                    if context_limit && !context_recovery_attempted {
                        context_recovery_attempted = true;
                        match self.recover_context_limit(&tool_defs).await? {
                            RequestAction::Finish => return Ok(Completion::Finished),
                            RequestAction::Replaced => continue,
                            RequestAction::Proceed => {}
                        }
                    }
                    let message = if context_limit {
                        "Context limit reached.".to_string()
                    } else {
                        message
                    };
                    return Err(self.fail(
                        message,
                        Some(classify_provider_error(&error)),
                        provider_retry_at_ms(&error),
                    ));
                }
            };

            context_recovery_attempted = false;
            if let Some(tps) = response.tokens_per_sec {
                self.tps_samples.push(tps);
            }
            if response.usage.has_any() {
                self.emit(usage_event(
                    &self.settings.model,
                    response.usage,
                    response.tokens_per_sec,
                    false,
                ));
            }

            if let Err(error) = crate::errors::require_complete(response.metadata.ending) {
                // Keep partial prose for the transcript, never speculative invocations.
                if !response.tool_calls.is_empty() {
                    self.emit(TurnEvent::ResponseDraftRejected);
                } else {
                    self.emit(TurnEvent::ResponseDraftAccepted);
                }
                let first_index = self.public_history_len();
                self.push_assistant_step(AssistantStep::terminal(
                    response.content.map(Content::text),
                    response.reasoning_content,
                    response.reasoning_details.unwrap_or_default(),
                ));
                self.emit_history_appended_from(first_index);
                self.commit_steers();
                return Err(self.fail(error.message, Some(error.kind), None));
            }
            let reasoning_parts = response.reasoning_parts;
            let original = Message::assistant_with_reasoning(
                response.content.map(Content::text),
                response.reasoning_content,
                response.reasoning_details,
                (!response.tool_calls.is_empty()).then_some(response.tool_calls),
            );
            let hooks = self.hooks;
            let hooked = match self
                .wait(hooks.on_response(self.context(), original.clone()))
                .await
            {
                Some(replacement) => replacement.unwrap_or_else(|| original.clone()),
                None => return Err(TurnError::Interrupted),
            };
            let terminal_response = hooked.tool_calls.as_ref().is_none_or(Vec::is_empty);

            if terminal_response
                && (self.require_terminal_tool
                    || hooked.content.as_ref().is_none_or(|content| {
                        smelt_text::trim_whitespace(content.as_text()).is_empty()
                    }))
            {
                let history_len = self.public_history_len();
                self.commit_steers();
                self.emit(TurnEvent::ResponseDraftRejected);
                if self.public_history_len() > history_len {
                    continue;
                }
                if self.unusable_retries < MAX_UNUSABLE_RETRIES {
                    self.unusable_retries += 1;
                    log::entry(
                        log::Level::Warn,
                        "unusable_response_retry",
                        &serde_json::json!({ "attempt": self.unusable_retries }),
                    );
                    self.emit(TurnEvent::Retrying {
                        delay_ms: 0,
                        attempt: u32::from(self.unusable_retries),
                    });
                    continue;
                }
                return Err(self.fail(
                    if self.require_terminal_tool {
                        "The model did not call a required terminal tool.".into()
                    } else {
                        format!(
                            "The response contained no answer or tool calls after {} attempts.",
                            MAX_UNUSABLE_RETRIES + 1
                        )
                    },
                    Some(ModelErrorKind::InvalidResponse),
                    None,
                ));
            }
            let rewritten = hooked.content != original.content
                || hooked.reasoning_content != original.reasoning_content
                || hooked.tool_calls != original.tool_calls;
            if rewritten {
                // Tool drafts are speculative too, even when their surrounding text is unchanged.
                self.emit(TurnEvent::ResponseDraftRejected);
            }
            if rewritten || (partial_text.is_empty() && partial_reasoning.is_empty()) {
                let parts = if hooked.reasoning_content == original.reasoning_content {
                    reasoning_parts.as_slice()
                } else {
                    &[]
                };
                self.emit_response(&hooked, parts);
            }
            self.emit(TurnEvent::ResponseDraftAccepted);

            if terminal_response {
                let step = AssistantStep::terminal(
                    hooked.content.clone(),
                    hooked.reasoning_content,
                    hooked.reasoning_details.unwrap_or_default(),
                );
                let first_index = self.public_history_len();
                self.push_assistant_step(step);
                self.emit_history_appended_from(first_index);
                // Steering changes the next request, not the answer already streamed.
                // Commit that answer before acknowledging the follow-up's history boundary.
                self.commit_steers();
                if self.public_history_len() > first_index + 1 {
                    self.unusable_retries = 0;
                    continue;
                }
                return Ok(Completion::Assistant(
                    hooked.content.expect("validated terminal answer"),
                ));
            }

            self.unusable_retries = 0;
            // The calls that run are the hook's: plugins that synthesize calls
            // do so through the hook's return value.
            let dispatched_calls = hooked.tool_calls.unwrap_or_default();

            if let Err(replayed) = tool_replay_guard.begin_round(&dispatched_calls) {
                let message = replayed.message();
                log::entry(
                    log::Level::Warn,
                    "agent_stop",
                    &serde_json::json!({
                        "reason": replayed.reason(),
                        "error": &message,
                    }),
                );
                return Err(self.fail(message, None, None));
            }

            let calls = self.stats.tool_calls.saturating_add(dispatched_calls.len());
            if self
                .budget
                .max_tool_calls
                .is_some_and(|limit| calls > limit)
            {
                return Err(TurnError::BudgetExhausted(BudgetKind::ToolCalls));
            }
            self.stats.tool_calls = calls;
            let ToolRound {
                cancelled,
                finish,
                mut invocations,
            } = self.run_tools(&dispatched_calls).await;
            self.hooks
                .on_tool_results(self.context(), &mut invocations, &self.history);
            self.settings.tool_output.apply(&mut invocations);
            let first_index = self.public_history_len();
            self.push_assistant_step(AssistantStep::with_invocations(
                hooked.content,
                hooked.reasoning_content,
                hooked.reasoning_details.unwrap_or_default(),
                invocations,
            ));
            tool_replay_guard.finish_round(&dispatched_calls);
            self.emit_history_appended_from(first_index);
            if cancelled {
                return Err(TurnError::Interrupted);
            }
            self.commit_steers();
            if let Some(completion) = finish {
                return Ok(completion);
            }
        }
    }

    async fn compact_if_needed(
        &mut self,
        reason: crate::CompactionReason,
        tools: &[ToolDefinition],
        prepared: Option<&PreparedRequest>,
    ) -> Result<bool, TurnError> {
        let Some(policy) = &self.compaction else {
            return Ok(false);
        };
        if reason == crate::CompactionReason::ContextLimit && !policy.recover_on_context_limit {
            return Ok(false);
        }
        if reason == crate::CompactionReason::Threshold && policy.threshold.is_none() {
            return Ok(false);
        }
        let history = &self.history[self.system_history_offset()..];
        let fresh;
        let (messages, estimate) =
            match prepared.filter(|p| p.history_revision == self.history_revision) {
                Some(p) => (p.messages.model(), p.estimated_tokens),
                None => {
                    fresh = protocol::history_to_messages(history);
                    (
                        fresh.as_slice(),
                        estimate_prompt_tokens(&self.settings.system_prompt, &fresh, tools),
                    )
                }
            };
        if reason == crate::CompactionReason::Threshold
            && !policy.should_compact(estimate, self.settings.model.config.context_window)
        {
            return Ok(false);
        }
        let summarizer = crate::compaction::Summarizer {
            settings: &self.settings,
            turn_id: Some(self.turn_id),
            client: &self.client,
            tools,
            hooks: self.hooks,
            events: self.events,
            cancel: &self.cancel,
            accounting: &self.accounting,
        };
        let mut deferred = Vec::new();
        let result = {
            let compact = summarizer.compact(policy, history, messages, estimate, reason);
            tokio::pin!(compact);
            loop {
                match wait_step(&self.cancel, self.controls, compact.as_mut()).await {
                    Wait::Control(steer @ Control::Steer { .. }) => self.pending_steers.push(steer),
                    Wait::Control(control) => deferred.push(control),
                    Wait::Ready(value) => break Some(value),
                    Wait::Cancelled => break None,
                }
            }
        };
        let changed = match result {
            Some(Ok(Some(replacement))) => {
                self.replace_model_history(replacement);
                self.stats.compactions += 1;
                Ok(true)
            }
            Some(Ok(None)) => Ok(false),
            Some(Err(error)) => Err(self.fail(error.message, Some(error.kind), None)),
            None => Err(TurnError::Interrupted),
        };
        self.apply_all(deferred);
        if reason == crate::CompactionReason::Threshold || matches!(changed, Ok(true)) {
            self.commit_steers();
        }
        changed
    }

    /// Reports the end of the turn. A finished turn first commits the notes
    /// that arrived during its last request, which would otherwise be lost.
    fn complete(&mut self, interrupted: bool) -> TurnMeta {
        if !interrupted {
            self.apply_pending_history_items();
        }
        let meta = self.build_meta(interrupted);
        let history = interrupted.then(|| self.unreported_history());
        self.emit(TurnEvent::TurnComplete {
            turn_id: self.turn_id,
            history,
            meta: Some(meta.clone()),
        });
        meta
    }

    fn build_meta(&self, interrupted: bool) -> TurnMeta {
        let avg_tps = if self.tps_samples.is_empty() {
            None
        } else {
            let sum: f64 = self.tps_samples.iter().sum();
            Some(sum / self.tps_samples.len() as f64)
        };
        TurnMeta {
            elapsed_ms: self.elapsed_ms_since(self.started_at),
            avg_tps,
            display_tps: None,
            interrupted,
        }
    }

    /// The tools offered in the current mode, sorted by name so the request
    /// prefix stays byte-identical across turns.
    fn tool_definitions(&self) -> Vec<ToolDefinition> {
        if !self.provider.tool_calling() {
            return Vec::new();
        }
        let mut defs = self.tools.definitions();
        smelt_llm::sort_tools_for_cache_stability(&mut defs);
        defs
    }

    fn request_messages(&self, tools: &[ToolDefinition]) -> PreparedRequestMessages {
        let _perf = smelt_perf::perf::begin("kernel:request:messages");
        let mut messages = protocol::history_to_messages(&self.history);
        if self.require_terminal_tool && self.unusable_retries > 0 {
            let names = tools
                .iter()
                .map(|def| def.function.name.as_str())
                .filter(|name| self.tools.is_terminal(name))
                .collect::<Vec<_>>()
                .join(", ");
            messages.push(Message::user(Content::text(format!(
                "Text cannot finish this turn. Call one of these tools alone to finish: {names}."
            ))));
        }
        PreparedRequestMessages::new(messages, self.system_history_offset())
    }

    /// A replacement invalidates the prepared request. The caller may prepare it once more.
    async fn prepare_request(
        &mut self,
        tool_defs: &[ToolDefinition],
    ) -> Result<(RequestAction, PreparedRequest), TurnError> {
        let _perf = smelt_perf::perf::begin("kernel:request:prepare");
        let messages = self.request_messages(tool_defs);
        let history_revision = self.history_revision;
        let estimated_tokens =
            estimate_prompt_tokens(&self.settings.system_prompt, messages.model(), tool_defs);
        let decision =
            self.hooks
                .prepare_request(self.context(), messages.clone(), estimated_tokens);
        let action = self
            .apply_request_decision(decision, "prepare_request")
            .await?;
        Ok((
            action,
            PreparedRequest {
                estimated_tokens,
                messages,
                history_revision,
            },
        ))
    }

    /// A host replacement takes precedence over automatic compaction.
    async fn recover_context_limit(
        &mut self,
        tools: &[ToolDefinition],
    ) -> Result<RequestAction, TurnError> {
        let messages = protocol::history_to_messages(&self.history[self.system_history_offset()..]);
        let decision = self.hooks.recover_context_limit(self.context(), messages);
        let action = self
            .apply_request_decision(decision, "context_limit_recovery")
            .await?;
        if matches!(action, RequestAction::Proceed)
            && self
                .compact_if_needed(crate::CompactionReason::ContextLimit, tools, None)
                .await?
        {
            return Ok(RequestAction::Replaced);
        }
        Ok(action)
    }

    async fn apply_request_decision(
        &mut self,
        decision: impl Future<Output = RequestDecision>,
        site: &'static str,
    ) -> Result<RequestAction, TurnError> {
        let history = match self.wait(decision).await {
            None | Some(RequestDecision::Stop) => return Err(TurnError::Interrupted),
            Some(RequestDecision::Finish) if self.require_terminal_tool => {
                return Err(self.fail(
                    "Turn finished without a required terminal tool call.".into(),
                    Some(ModelErrorKind::InvalidResponse),
                    None,
                ));
            }
            Some(RequestDecision::Finish) => return Ok(RequestAction::Finish),
            Some(RequestDecision::Abort(message)) => return Err(self.fail(message, None, None)),
            Some(RequestDecision::Continue) => return Ok(RequestAction::Proceed),
            Some(RequestDecision::Replace(messages)) => {
                warn_if_replacement_has_orphans(&messages, site);
                protocol::history_from_messages(messages)
            }
            Some(RequestDecision::ReplaceHistory(history)) => history,
        };
        if history.is_empty() {
            log::entry(
                log::Level::Warn,
                "empty_history_replacement",
                &serde_json::json!({"site": site}),
            );
            return Ok(RequestAction::Proceed);
        }
        log::entry(
            log::Level::Info,
            "history_replaced",
            &serde_json::json!({"site": site, "items": history.len()}),
        );
        self.replace_model_history(history);
        self.commit_steers();
        Ok(RequestAction::Replaced)
    }

    /// Emit a complete response for batch delivery or after replacing a draft.
    fn emit_response(&self, message: &Message, reasoning_parts: &[CompletedReasoningPart]) {
        if reasoning_parts.is_empty() {
            if let Some(reasoning) = &message.reasoning_content {
                let trimmed = smelt_text::trim_whitespace(reasoning);
                if !trimmed.is_empty() {
                    self.emit(TurnEvent::Reasoning {
                        kind: ReasoningKind::Raw,
                        title: None,
                        content: trimmed.to_string(),
                    });
                }
            }
        } else {
            for part in reasoning_parts {
                let (title, content) = normalize_reasoning_part(part.kind, &part.content);
                self.emit(TurnEvent::Reasoning {
                    kind: part.kind,
                    title,
                    content,
                });
            }
        }
        if let Some(content) = &message.content {
            let trimmed = smelt_text::trim_whitespace(content.as_text());
            if !trimmed.is_empty() {
                self.emit(TurnEvent::Text {
                    content: trimmed.to_string(),
                });
            }
        }
    }

    /// Calls the model, holding steers back for the response's commit
    /// boundary. Settings received meanwhile apply once the call resolves,
    /// in the order they came; appends are facts and apply either way.
    async fn call_llm(
        &mut self,
        tool_defs: &[ToolDefinition],
        prepared_messages: Option<PreparedRequestMessages>,
    ) -> LlmCall {
        let mut settings = Vec::new();
        let mut appends = Vec::new();
        let stream = ProviderStreamState::default();
        let events = self.events;

        let result = {
            let on_retry = |delay: std::time::Duration, attempt: u32| {
                events(TurnEvent::Retrying {
                    delay_ms: delay.as_millis() as u64,
                    attempt,
                });
            };
            let on_delta = |delta: ProviderStreamEvent<'_>| stream.apply(delta, events);
            let hooks = self.hooks;
            let session_id = self.settings.session_id.as_str();
            let model = &self.settings.model;
            let purpose = RequestPurpose::Turn {
                turn_id: self.turn_id,
                history_len: self.history.len(),
            };
            // Controls may change history after the prepare hook. Reuse its
            // messages in the common unchanged case.
            let messages = prepared_messages.unwrap_or_else(|| self.request_messages(tool_defs));
            let on_attempt = |info: RequestAttemptInfo<'_>| {
                self.accounting.record(
                    RequestAttempt {
                        session_id,
                        model,
                        purpose,
                        info: &info,
                    },
                    hooks,
                    events,
                );
            };
            let request_opts = ChatRequestOptions {
                cache: self
                    .provider
                    .default_cache_config(self.settings.cache_ttl_long, Some(session_id)),
                fast_mode: self.settings.fast_mode,
                ..ChatRequestOptions::default()
            };
            let opts = ChatOptions {
                cancel: &self.cancel,
                on_retry: Some(&on_retry),
                on_delta: Some(&on_delta),
                on_attempt: Some(&on_attempt),
            };
            let chat = self.provider.chat(
                messages.wire(),
                tool_defs,
                &self.settings.model.model,
                self.settings.reasoning_effort.clone(),
                &request_opts,
                &opts,
            );
            tokio::pin!(chat);

            loop {
                tokio::select! {
                    biased;
                    result = &mut chat => break result,
                    () = self.cancel.cancelled() => break Err(ProviderError::Cancelled),
                    Some(control) = self.controls.recv() => match control {
                        Control::Cancel => self.cancel.cancel(),
                        Control::Append(append) => appends.push(append),
                        steer @ Control::Steer { .. } => self.pending_steers.push(steer),
                        Control::Withdraw(ids) => {
                            withdraw_steers(&mut self.steers, events, self.turn_id, &ids);
                        }
                        setting => settings.push(setting),
                    },
                }
            }
        };

        let (partial_text, partial_reasoning, parts) = stream.finish(events);
        let result = result.map(|mut response| {
            if response.reasoning_parts.is_empty() {
                response.reasoning_parts = parts;
            }
            response
        });

        self.apply_all(settings);
        for append in appends {
            self.queue_history_item(append);
        }
        LlmCall {
            result,
            partial_text,
            partial_reasoning,
        }
    }

    /// Apply controls while waiting, except for input that must follow the
    /// current response or history replacement.
    async fn wait<T>(&mut self, future: impl Future<Output = T>) -> Option<T> {
        tokio::pin!(future);
        loop {
            match wait_step(&self.cancel, self.controls, future.as_mut()).await {
                Wait::Cancelled => return None,
                Wait::Ready(value) => return Some(value),
                Wait::Control(steer @ Control::Steer { .. }) => self.pending_steers.push(steer),
                Wait::Control(other) => self.apply(other),
            }
        }
    }

    fn commit_steers(&mut self) {
        let steers = std::mem::take(&mut self.pending_steers);
        self.apply_all(steers);
    }

    fn drain_controls(&mut self) {
        while let Ok(control) = self.controls.try_recv() {
            self.apply(control);
        }
    }

    fn apply_all(&mut self, controls: Vec<Control>) {
        for control in controls {
            self.apply(control);
        }
    }

    fn apply(&mut self, control: Control) {
        match control {
            Control::Cancel => self.cancel.cancel(),
            Control::Steer { id, input } => self.commit_steer(id, input),
            Control::Withdraw(ids) => {
                withdraw_steers(&mut self.steers, self.events, self.turn_id, &ids);
            }
            Control::Append(append) => self.queue_history_item(append),
            Control::ReasoningEffort(effort) => self.apply_reasoning_effort(effort),
            Control::FastMode(enabled) => self.settings.fast_mode = enabled,
            Control::Model {
                target,
                system_prompt,
            } => self.switch_model(*target, system_prompt),
            Control::SystemPrompt(prompt) => self.install_system_prompt(prompt),
        }
    }

    fn apply_reasoning_effort(&mut self, effort: ReasoningEffort) {
        // Kimi's Anthropic-compatible endpoint rejects requests when reasoning
        // is toggled mid-turn because earlier assistant tool-call messages lack
        // the reasoning_content the backend now expects. The host already
        // records the new choice; keep this turn on its starting effort.
        if self.provider.supports_mid_turn_reasoning_changes() {
            self.settings.reasoning_effort = effort;
        }
    }

    fn switch_model(&mut self, target: ModelTarget, system_prompt: String) {
        self.provider = Provider::for_model(&target, &self.client);
        self.settings.model = target;
        self.model_revision = self.model_revision.wrapping_add(1);
        self.install_system_prompt(system_prompt);
    }
}

enum Wait<T> {
    Ready(T),
    Control(Control),
    Cancelled,
}

/// Hooks can apply settings immediately; compaction must defer them until
/// after replacing history. Both stop waiting as soon as cancellation wins.
async fn wait_step<T>(
    cancel: &CancellationToken,
    controls: &mut Controls,
    future: impl Future<Output = T>,
) -> Wait<T> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Wait::Cancelled,
        value = future => Wait::Ready(value),
        Some(control) = controls.recv() => match control {
            Control::Cancel => {
                cancel.cancel();
                Wait::Cancelled
            }
            other => Wait::Control(other),
        },
    }
}

/// Withdraws the steers of `ids` the turn has not committed, and tells the
/// host which. A free function, as the turn's control loops hold borrows of
/// other fields.
fn withdraw_steers(
    ledger: &mut SteerLedger,
    events: Events<'_>,
    turn_id: u64,
    ids: &[protocol::SteerId],
) {
    let ids = ledger.withdraw(ids);
    if !ids.is_empty() {
        events(TurnEvent::Withdrawn { turn_id, ids });
    }
}

/// Log a warning when a hook returns messages with assistant `tool_calls`
/// whose ids aren't satisfied by following `Role::Tool` messages. The
/// orphans are auto-repaired by `history_from_messages`; this makes the
/// repair visible so a misbehaving plugin can be found instead of silently
/// fixed.
fn warn_if_replacement_has_orphans(replacement: &[Message], site: &str) {
    use protocol::Role;
    let mut orphans: Vec<String> = Vec::new();
    let mut i = 0;
    while i < replacement.len() {
        if matches!(replacement[i].role, Role::Assistant) {
            if let Some(ref calls) = replacement[i].tool_calls {
                let mut satisfied: std::collections::HashSet<&str> =
                    std::collections::HashSet::new();
                let mut j = i + 1;
                while j < replacement.len() && matches!(replacement[j].role, Role::Tool) {
                    if let Some(ref id) = replacement[j].tool_call_id {
                        satisfied.insert(id.as_str());
                    }
                    j += 1;
                }
                for call in calls {
                    if !satisfied.contains(call.id.as_str()) {
                        orphans.push(call.id.clone());
                    }
                }
                i = j;
                continue;
            }
        }
        i += 1;
    }
    if !orphans.is_empty() {
        log::entry(
            log::Level::Warn,
            "host_hook_orphan_tool_calls",
            &serde_json::json!({
                "site": site,
                "orphan_call_ids": orphans,
                "note": "auto-repaired with synthetic 'interrupted' results",
            }),
        );
    }
}
