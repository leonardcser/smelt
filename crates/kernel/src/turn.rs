//! One turn of the model loop: requests to the model, the tool calls
//! it makes, and the history they leave.

mod calls;
mod history;

use crate::control::{Control, Controls};
use crate::errors::{classify_provider_error, is_context_window_error, provider_retry_at_ms};
use crate::request_log::{serialized_json_len, RequestContext};
use crate::services::{
    Events, Hooks, Policy, PreparedRequestMessages, RequestDecision, Services, Tools,
};
use crate::steer::SteerLedger;
use crate::stream::{normalize_reasoning_part, ProviderStreamState};
use crate::trim::ToolOutputBudget;
use crate::usage::usage_event;
use calls::{ToolReplayGuard, ToolRound};
use protocol::clock::Clock;
use protocol::log;
use protocol::{
    AssistantStep, Content, HistoryItem, Message, ModelErrorKind, ModelHistoryCoordinates,
    ModelTarget, ReasoningEffort, ReasoningKind, RequestRuntimeConfig, StartTurnInput, TurnEvent,
    TurnMeta,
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
    /// Keys the provider's prompt cache, so every turn of a session shares it.
    pub session_id: String,
    /// The conversation so far, without the system prompt.
    pub history: Vec<HistoryItem>,
    /// Where `history` sits in the session's canonical history.
    pub coordinates: ModelHistoryCoordinates,
    /// What the user said, or a note, to start the turn with.
    pub input: StartTurnInput,
    pub system_prompt: String,
    pub reasoning_effort: ReasoningEffort,
    pub fast_mode: bool,
    pub request_config: RequestRuntimeConfig,
    /// How much of each tool result the model sees.
    pub tool_output: ToolOutputBudget,
    /// The model the turn talks to.
    pub model: ModelTarget,
}

impl Turn {
    /// The first turn of a conversation with `model`, starting with `input`:
    /// no history, no system prompt, default settings. Set fields to change
    /// any of them.
    pub fn new(model: ModelTarget, input: impl Into<StartTurnInput>) -> Self {
        Self {
            turn_id: 1,
            session_id: String::new(),
            history: Vec::new(),
            coordinates: ModelHistoryCoordinates::canonical(),
            input: input.into(),
            system_prompt: String::new(),
            reasoning_effort: ReasoningEffort::default(),
            fast_mode: false,
            request_config: RequestRuntimeConfig::default(),
            tool_output: ToolOutputBudget::default(),
            model,
        }
    }
}

/// How a turn ended.
pub struct Outcome {
    /// The conversation after the turn, without the system prompt.
    pub history: Vec<HistoryItem>,
    pub coordinates: ModelHistoryCoordinates,
    pub meta: TurnMeta,
    /// Why the turn failed, as its `TurnError` event said.
    pub error: Option<String>,
}

/// Runs one turn to its end. Every step is reported to
/// [`Services::events`] as it happens, ending with `TurnComplete`. Input
/// from `controls` steers the turn while it runs. Dropping the future
/// cancels the turn without reporting its end.
pub async fn run(turn: Turn, services: Services<'_>, controls: &mut Controls) -> Outcome {
    let tools = services.tools;
    tools.begin_turn(turn.turn_id);
    let _scope = TurnScope {
        tools,
        turn_id: turn.turn_id,
    };
    let mut runner = Runner::new(turn, services, controls);
    let meta = runner.run().await;
    Outcome {
        history: runner
            .history
            .into_iter()
            .filter(|item| !matches!(item, HistoryItem::System { .. }))
            .collect(),
        coordinates: runner.coordinates,
        meta,
        error: runner.error,
    }
}

/// Ends the tools' turn however the turn ends, dropped included.
struct TurnScope<'a> {
    tools: &'a dyn Tools,
    turn_id: u64,
}

impl Drop for TurnScope<'_> {
    fn drop(&mut self) {
        self.tools.end_turn(self.turn_id);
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
    coordinates: ModelHistoryCoordinates,
    reasoning_effort: ReasoningEffort,
    fast_mode: bool,
    turn_id: u64,
    model: ModelTarget,
    /// Bumped on every model switch, so a request prepared for the previous
    /// model is prepared again.
    model_revision: u64,
    request_config: RequestRuntimeConfig,
    tool_output: ToolOutputBudget,
    system_prompt: String,
    pending_history_items: Vec<HistoryItem>,
    next_history_changed_from: usize,
    history_revision: u64,
    session_id: String,
    started_at: Instant,
    tps_samples: Vec<f64>,
    /// The steers the host sent this turn.
    steers: SteerLedger,
    error: Option<String>,
}

struct PreparedRequest {
    messages: PreparedRequestMessages,
    history_revision: u64,
}

enum Prepared {
    Continue(PreparedRequest),
    /// The hook replaced the history the request would carry.
    Replaced,
    Stop,
    Abort(String),
}

enum Recovery {
    /// Retry with the shorter history, then apply these steers.
    Retry(Vec<Control>),
    Fail,
    Stop,
    Abort(String),
}

struct LlmCall {
    result: Result<ChatResponse, ProviderError>,
    partial_text: String,
    partial_reasoning: String,
    /// Steers received during the call, for its commit boundary.
    steers: Vec<Control>,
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
            provider: Provider::for_model(&turn.model, &client),
            client,
            clock,
            tools,
            policy,
            hooks,
            events,
            controls,
            cancel: CancellationToken::new(),
            history: Vec::new(),
            coordinates: turn.coordinates,
            reasoning_effort: turn.reasoning_effort,
            fast_mode: turn.fast_mode,
            turn_id: turn.turn_id,
            model: turn.model,
            model_revision: 0,
            request_config: turn.request_config,
            tool_output: turn.tool_output,
            system_prompt: turn.system_prompt,
            pending_history_items: Vec::new(),
            next_history_changed_from: 0,
            history_revision: 0,
            session_id: turn.session_id,
            started_at: clock.instant_now(),
            tps_samples: Vec::new(),
            steers: SteerLedger::default(),
            error: None,
        };
        runner.install_history(turn.input, turn.history);
        runner
    }
}

impl Runner<'_> {
    fn emit(&self, event: TurnEvent) {
        (self.events)(event)
    }

    fn fail(&mut self, message: String, kind: Option<ModelErrorKind>, retry_at_ms: Option<u64>) {
        self.error = Some(message.clone());
        self.emit(TurnEvent::TurnError {
            message,
            kind,
            retry_at_ms,
        });
    }

    fn elapsed_ms_since(&self, start: Instant) -> u64 {
        self.clock.instant_now().duration_since(start).as_millis() as u64
    }

    async fn run(&mut self) -> TurnMeta {
        self.drain_controls();
        self.emit_messages_snapshot();

        let mut first = true;
        let mut unusable_retries: u8 = 0;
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

            let request_model_revision = self.model_revision;
            let tool_defs = self.tool_definitions();

            if self.cancel.is_cancelled() {
                return self.complete(true);
            }

            self.apply_pending_history_items();

            let prepared = match self.prepare_request(&tool_defs).await {
                Prepared::Continue(prepared) => Some(prepared),
                Prepared::Replaced if !history_replaced => {
                    history_replaced = true;
                    continue;
                }
                Prepared::Replaced => {
                    log::entry(
                        log::Level::Warn,
                        "prepare_request_replaced_again",
                        &serde_json::json!({}),
                    );
                    None
                }
                Prepared::Stop => return self.complete(true),
                Prepared::Abort(message) => {
                    self.fail(message, None, None);
                    return self.complete(false);
                }
            };
            self.drain_controls();
            self.apply_pending_history_items();
            if self.model_revision != request_model_revision {
                continue;
            }
            if self.cancel.is_cancelled() {
                return self.complete(true);
            }
            let prepared_messages = prepared
                .filter(|prepared| prepared.history_revision == self.history_revision)
                .map(|prepared| prepared.messages);

            let LlmCall {
                result,
                partial_text,
                partial_reasoning,
                mut steers,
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
                    return self.complete(true);
                }
                Err(ProviderError::QuotaExceeded { body, resets_at }) => {
                    log::entry(
                        log::Level::Warn,
                        "agent_stop",
                        &serde_json::json!({"reason": "quota_exceeded", "error": body}),
                    );
                    self.fail(
                        quota_exceeded_message().to_string(),
                        Some(ModelErrorKind::Quota),
                        resets_at.map(|epoch| epoch.saturating_mul(1000)),
                    );
                    return self.complete(false);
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
                        match self.recover_context_limit().await {
                            Recovery::Retry(more) => {
                                steers.extend(more);
                                self.apply_all(steers);
                                continue;
                            }
                            Recovery::Fail => {}
                            Recovery::Stop => return self.complete(true),
                            Recovery::Abort(message) => {
                                self.fail(message, None, None);
                                return self.complete(false);
                            }
                        }
                    }
                    let message = if context_limit {
                        "Context limit reached.".to_string()
                    } else {
                        message
                    };
                    self.fail(
                        message,
                        Some(classify_provider_error(&error)),
                        provider_retry_at_ms(&error),
                    );
                    return self.complete(false);
                }
            };

            context_recovery_attempted = false;
            if let Some(tps) = response.tokens_per_sec {
                self.tps_samples.push(tps);
            }
            if response.usage.has_any() {
                self.emit(usage_event(
                    &self.model,
                    response.usage,
                    response.tokens_per_sec,
                    false,
                ));
            }

            let output_limited = response.metadata.finish_reason.as_deref() == Some("length");
            let reasoning_parts = response.reasoning_parts;
            let original = Message::assistant_with_reasoning(
                response.content.map(Content::text),
                response.reasoning_content,
                response.reasoning_details,
                (!response.tool_calls.is_empty()).then_some(response.tool_calls),
            );
            let hooks = self.hooks;
            let hooked = match self
                .wait(hooks.on_response(self.turn_id, original.clone()))
                .await
            {
                Some((replacement, more)) => {
                    steers.extend(more);
                    replacement.unwrap_or_else(|| original.clone())
                }
                None => original.clone(),
            };
            let terminal_response = hooked.tool_calls.as_ref().is_none_or(Vec::is_empty);

            if terminal_response
                && !output_limited
                && hooked
                    .content
                    .as_ref()
                    .is_none_or(|content| smelt_text::trim_whitespace(content.as_text()).is_empty())
            {
                let history_len = self.public_history_len();
                self.apply_all(std::mem::take(&mut steers));
                self.emit(TurnEvent::ResponseDraftRejected);
                if self.public_history_len() > history_len {
                    continue;
                }
                if unusable_retries < MAX_UNUSABLE_RETRIES {
                    unusable_retries += 1;
                    log::entry(
                        log::Level::Warn,
                        "unusable_response_retry",
                        &serde_json::json!({ "attempt": unusable_retries }),
                    );
                    self.emit(TurnEvent::Retrying {
                        delay_ms: 0,
                        attempt: u32::from(unusable_retries),
                    });
                    continue;
                }
                self.fail(
                    format!(
                        "The response contained no answer or tool calls after {} attempts.",
                        MAX_UNUSABLE_RETRIES + 1
                    ),
                    Some(ModelErrorKind::InvalidResponse),
                    None,
                );
                return self.complete(false);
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
                    hooked.content,
                    hooked.reasoning_content,
                    hooked.reasoning_details.unwrap_or_default(),
                );
                let first_index = self.public_history_len();
                self.push_assistant_step(step);
                self.emit_history_appended_from(first_index);
                // Steering changes the next request, not the answer already streamed.
                // Commit that answer before acknowledging the follow-up's history boundary.
                self.apply_all(steers);
                if output_limited {
                    self.fail_output_limited();
                } else if self.public_history_len() > first_index + 1 {
                    unusable_retries = 0;
                    continue;
                }
                return self.complete(false);
            }

            unusable_retries = 0;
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
                self.fail(message, None, None);
                return self.complete(false);
            }

            let ToolRound {
                cancelled,
                steers: tool_steers,
                mut invocations,
            } = self.run_tools(&dispatched_calls).await;
            self.hooks.on_tool_results(&mut invocations, &self.history);
            self.tool_output.apply(&mut invocations);
            let first_index = self.public_history_len();
            self.push_assistant_step(AssistantStep::with_invocations(
                hooked.content,
                hooked.reasoning_content,
                hooked.reasoning_details.unwrap_or_default(),
                invocations,
            ));
            tool_replay_guard.finish_round(&dispatched_calls);
            self.emit_history_appended_from(first_index);
            if !cancelled {
                steers.extend(tool_steers);
                self.apply_all(steers);
                if output_limited {
                    self.fail_output_limited();
                    return self.complete(false);
                }
            }
        }
    }

    fn fail_output_limited(&mut self) {
        self.fail(
            "Response incomplete: provider reached the output token limit (finish_reason=length)."
                .into(),
            None,
            None,
        );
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

    fn request_messages(&self) -> PreparedRequestMessages {
        let _perf = smelt_perf::perf::begin("kernel:request:messages");
        PreparedRequestMessages::new(
            protocol::history_to_messages(&self.history),
            self.system_history_offset(),
        )
    }

    async fn prepare_request(&mut self, tool_defs: &[ToolDefinition]) -> Prepared {
        let _perf = smelt_perf::perf::begin("kernel:request:prepare");
        let messages = self.request_messages();
        let history_revision = self.history_revision;
        let estimated_tokens =
            estimate_prompt_tokens(&self.system_prompt, messages.model(), tool_defs);
        let hooks = self.hooks;
        let decision = hooks.prepare_request(self.turn_id, messages.clone(), estimated_tokens);
        let Some((decision, steers)) = self.wait(decision).await else {
            return Prepared::Stop;
        };
        let (replacement, coordinates) = match decision {
            RequestDecision::Continue => {
                self.apply_all(steers);
                return Prepared::Continue(PreparedRequest {
                    messages,
                    history_revision,
                });
            }
            RequestDecision::Stop => return Prepared::Stop,
            RequestDecision::Abort(message) => return Prepared::Abort(message),
            RequestDecision::Replace {
                messages: replacement,
                coordinates,
            } => {
                warn_if_replacement_has_orphans(&replacement, "prepare_request");
                (protocol::history_from_messages(replacement), coordinates)
            }
            RequestDecision::ReplaceModelHistory {
                history,
                coordinates,
            } => (history, coordinates),
        };
        if replacement.is_empty() {
            log::entry(
                log::Level::Warn,
                "prepare_request_empty_replacement",
                &serde_json::json!({}),
            );
            self.apply_all(steers);
            return Prepared::Continue(PreparedRequest {
                messages,
                history_revision,
            });
        }
        log::entry(
            log::Level::Info,
            "prepare_request_replaced",
            &serde_json::json!({
                "estimated_tokens_before": estimated_tokens,
                "new_message_count": replacement.len() + 1,
            }),
        );
        self.replace_model_history(replacement, coordinates);
        self.apply_all(steers);
        Prepared::Replaced
    }

    /// Asks the hooks for a shorter conversation after a context-limit error.
    /// The view they get is the wire shape; a canonical replacement keeps its
    /// metadata, while message replacements are folded back into history
    /// items and repaired for orphan tool calls.
    async fn recover_context_limit(&mut self) -> Recovery {
        let messages = protocol::history_to_messages(self.history.get(1..).unwrap_or_default());
        let hooks = self.hooks;
        let decision = hooks.recover_context_limit(self.turn_id, messages);
        let (history, coordinates, steers) = match self.wait(decision).await {
            None | Some((RequestDecision::Stop, _)) => return Recovery::Stop,
            Some((RequestDecision::Abort(message), _)) => return Recovery::Abort(message),
            Some((RequestDecision::Continue, _)) => return Recovery::Fail,
            Some((
                RequestDecision::Replace {
                    messages,
                    coordinates,
                },
                steers,
            )) => {
                warn_if_replacement_has_orphans(&messages, "context_limit_recovery");
                (
                    protocol::history_from_messages(messages),
                    coordinates,
                    steers,
                )
            }
            Some((
                RequestDecision::ReplaceModelHistory {
                    history,
                    coordinates,
                },
                steers,
            )) => (history, coordinates, steers),
        };
        log::entry(
            log::Level::Info,
            "context_limit_recovered",
            &serde_json::json!({"new_message_count": history.len() + 1}),
        );
        self.replace_model_history(history, coordinates);
        Recovery::Retry(steers)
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
        let mut steers = Vec::new();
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
            // Resolved once so the audit can price every attempt.
            let pricing = smelt_llm::resolve_pricing(
                &self.model.model,
                &self.model.provider_type,
                &self.model.api_base,
                &self.model.config,
            );
            let hooks = self.hooks;
            let session_id = self.session_id.as_str();
            let model = &self.model;
            let turn_id = self.turn_id;
            let history_len = self.history.len();
            let audit_mode = self.request_config.request_audit;
            // Controls may change history after the prepare hook. Reuse its
            // messages in the common unchanged case.
            let messages = prepared_messages.unwrap_or_else(|| self.request_messages());
            let on_attempt = move |info: RequestAttemptInfo<'_>| {
                if let Err(ProviderError::MalformedResponse { usage, .. }) = info.result {
                    if usage.has_any() {
                        events(usage_event(model, usage.as_ref().clone(), None, false));
                    }
                }
                crate::request_log::report(
                    hooks,
                    session_id,
                    RequestContext {
                        request_id: turn_id,
                        kind: "turn",
                        turn_id: Some(turn_id),
                        ask_id: None,
                        history_len: Some(history_len),
                        background: false,
                    },
                    &info,
                    &pricing,
                    audit_mode,
                );
            };
            let request_opts = ChatRequestOptions {
                cache: self
                    .provider
                    .default_cache_config(self.request_config.cache_ttl_long, Some(session_id)),
                fast_mode: self.fast_mode,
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
                &self.model.model,
                self.reasoning_effort.clone(),
                &request_opts,
                &opts,
            );
            tokio::pin!(chat);

            let mut cancel_received = false;
            loop {
                if cancel_received {
                    break (&mut chat).await;
                }
                tokio::select! {
                    biased;
                    result = &mut chat => break result,
                    Some(control) = self.controls.recv() => match control {
                        Control::Cancel => {
                            self.cancel.cancel();
                            cancel_received = true;
                        }
                        Control::Append(append) => appends.push(append),
                        steer @ Control::Steer { .. } => steers.push(steer),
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
            steers,
        }
    }

    /// Awaits `future`, a hook or a policy decision, while applying controls
    /// as they come. Steers wait for the caller, which applies them only
    /// once it decided to go on. `None` when the turn was cancelled meanwhile.
    async fn wait<T>(&mut self, future: impl Future<Output = T>) -> Option<(T, Vec<Control>)> {
        tokio::pin!(future);
        let mut steers = Vec::new();
        loop {
            tokio::select! {
                biased;
                value = &mut future => return Some((value, steers)),
                Some(control) = self.controls.recv() => {
                    match control {
                        steer @ Control::Steer { .. } => steers.push(steer),
                        other => self.apply(other),
                    }
                    if self.cancel.is_cancelled() {
                        return None;
                    }
                }
            }
        }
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
            Control::FastMode(enabled) => self.fast_mode = enabled,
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
            self.reasoning_effort = effort;
        }
    }

    fn switch_model(&mut self, target: ModelTarget, system_prompt: String) {
        self.provider = Provider::for_model(&target, &self.client);
        self.model = target;
        self.model_revision = self.model_revision.wrapping_add(1);
        self.install_system_prompt(system_prompt);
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

fn estimate_prompt_tokens(
    system_prompt: &str,
    messages: &[Message],
    tool_defs: &[ToolDefinition],
) -> u32 {
    let _perf = smelt_perf::perf::begin("kernel:request:estimate_prompt_tokens");
    let bytes = system_prompt
        .len()
        .saturating_add(serialized_json_len(&messages))
        .saturating_add(serialized_json_len(&tool_defs));
    let tokens = bytes.div_ceil(4);
    tokens.min(u32::MAX as usize) as u32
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
