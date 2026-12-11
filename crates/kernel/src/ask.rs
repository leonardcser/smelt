//! One request outside the conversation, such as a title or a summary.

use crate::errors::classify_provider_error;
use crate::request_log::RequestContext;
use crate::services::{Events, Hooks};
use crate::usage::usage_event;
use protocol::{
    AskResponseFormat, EngineAskError, EngineEvent, Message, ModelTarget, ReasoningEffort,
    RequestRuntimeConfig,
};
use smelt_llm::{
    CancellationToken, ChatOptions, ChatRequestOptions, Provider, ProviderClient, ProviderError,
    ProviderStreamEvent, RequestAttemptInfo, ResponseFormat, ToolDefinition,
};

/// A request outside the conversation.
pub struct Ask {
    /// Names the request in its events and audit.
    pub id: u64,
    pub system: String,
    pub messages: Vec<Message>,
    pub target: ModelTarget,
    pub request_config: RequestRuntimeConfig,
    pub response_format: Option<AskResponseFormat>,
    pub reasoning_effort: ReasoningEffort,
    pub fast_mode: bool,
    /// Tools to describe to the model. A request that carries the session's
    /// exact tools shares its prompt cache.
    pub tools: Vec<ToolDefinition>,
    /// Keys the provider's prompt cache, as for the session's turns.
    pub session_id: String,
    /// Whether to report text as it streams, with `EngineAskDelta`.
    pub stream: bool,
    /// Whether to report provider retries, with `Retrying`.
    pub visible_retries: bool,
}

/// Sends `ask` to its model through `client` and returns the model's answer.
/// Its usage is reported to `events` as background usage.
pub async fn ask(
    ask: Ask,
    client: &ProviderClient,
    cancel: &CancellationToken,
    events: Events<'_>,
    hooks: &dyn Hooks,
) -> Result<Message, EngineAskError> {
    let Ask {
        id,
        system,
        mut messages,
        target,
        request_config,
        response_format,
        reasoning_effort,
        fast_mode,
        mut tools,
        session_id,
        stream,
        visible_retries,
    } = ask;
    let provider = Provider::for_model(&target, client);
    messages.insert(0, Message::system(&system));
    // Offered like the turn's tools, so a request that carries them hits the
    // same prompt cache slot.
    if provider.tool_calling() {
        smelt_llm::sort_tools_for_cache_stability(&mut tools);
    } else {
        tools.clear();
    }

    let mut request_opts = ChatRequestOptions {
        cache: provider.default_cache_config(request_config.cache_ttl_long, Some(&session_id)),
        fast_mode,
        ..ChatRequestOptions::default()
    };
    if let Some(format) = response_format {
        request_opts.response_format = Some(ResponseFormat {
            name: format.name,
            schema: format.schema,
        });
    }

    let target = &target;
    let session_id = session_id.as_str();
    let on_retry = |delay: std::time::Duration, attempt: u32| {
        events(EngineEvent::Retrying {
            delay_ms: delay.as_millis() as u64,
            attempt,
        });
    };
    let on_delta = |delta: ProviderStreamEvent| match delta {
        ProviderStreamEvent::TextDelta(text) => events(EngineEvent::EngineAskDelta {
            id,
            delta: text.to_string(),
        }),
        ProviderStreamEvent::DraftRejected => events(EngineEvent::EngineAskDraftRejected { id }),
        _ => {}
    };
    let on_attempt = |info: RequestAttemptInfo<'_>| {
        if let Err(ProviderError::MalformedResponse { usage, .. }) = info.result {
            if usage.has_any() {
                events(usage_event(target, usage.as_ref().clone(), None, true));
            }
        }
        let pricing = smelt_llm::resolve_pricing(
            info.model,
            &target.provider_type,
            &target.api_base,
            &target.config,
        );
        crate::request_log::report(
            hooks,
            session_id,
            RequestContext {
                request_id: id,
                kind: "engine_ask",
                turn_id: None,
                ask_id: Some(id),
                history_len: None,
                background: true,
            },
            &info,
            &pricing,
            request_config.request_audit,
        );
    };
    let mut opts = ChatOptions::new(cancel);
    if visible_retries {
        opts.on_retry = Some(&on_retry);
    }
    if stream {
        opts.on_delta = Some(&on_delta);
    }
    opts.on_attempt = Some(&on_attempt);

    match provider
        .chat(
            &messages,
            &tools,
            &target.model,
            reasoning_effort,
            &request_opts,
            &opts,
        )
        .await
    {
        Ok(response) => {
            events(usage_event(target, response.usage, None, true));
            let message = Message::assistant_with_reasoning(
                response.content.map(protocol::Content::text),
                response.reasoning_content,
                response.reasoning_details,
                (!response.tool_calls.is_empty()).then_some(response.tool_calls),
            );
            if message.is_empty_answer() {
                Err(EngineAskError::empty_answer(
                    response.metadata.finish_reason.as_deref(),
                ))
            } else {
                Ok(message)
            }
        }
        Err(error) => Err(EngineAskError {
            kind: classify_provider_error(&error),
            message: error.to_string().replace('\n', " "),
        }),
    }
}
