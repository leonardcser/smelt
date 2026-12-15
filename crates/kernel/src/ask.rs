//! One request outside the conversation, such as a title or a summary.

use crate::errors::classify_provider_error;
use crate::services::{Events, Hooks, RequestAttempt, RequestPurpose};
use crate::settings::TurnSettings;
use crate::usage::usage_event;
use protocol::{AskResponseFormat, Message, ModelError, TurnEvent};
use smelt_llm::{
    CancellationToken, ChatOptions, ChatRequestOptions, Provider, ProviderClient,
    ProviderStreamEvent, RequestAttemptInfo, ResponseFormat, ToolDefinition,
};

/// A request outside the conversation.
pub struct Ask {
    /// Names the request in [`RequestPurpose::Ask`].
    pub id: u64,
    /// The model and how to talk to it, its system prompt included. With a
    /// conversation's settings, the ask shares the turns' prompt cache.
    pub settings: TurnSettings,
    pub messages: Vec<Message>,
    pub response_format: Option<AskResponseFormat>,
    /// Tools to describe to the model. A request that carries the session's
    /// exact tools shares its prompt cache.
    pub tools: Vec<ToolDefinition>,
    /// Whether to report text as it streams, with `TextDelta`.
    pub stream: bool,
    /// Whether to report provider retries, with `Retrying`.
    pub visible_retries: bool,
}

impl Ask {
    /// Asks the model of `settings` with `messages`, quietly and with no
    /// tools. Set fields to change any of that.
    pub fn new(settings: TurnSettings, messages: Vec<Message>) -> Self {
        Self {
            id: 0,
            settings,
            messages,
            response_format: None,
            tools: Vec::new(),
            stream: false,
            visible_retries: false,
        }
    }
}

/// Sends `ask` to its model through `client` and returns the model's answer.
/// Its usage is reported to `events` as background usage.
pub async fn ask(
    ask: Ask,
    client: &ProviderClient,
    cancel: &CancellationToken,
    events: Events<'_>,
    hooks: &dyn Hooks,
) -> Result<Message, ModelError> {
    ask.execute(client, cancel, events, hooks, &Default::default())
        .await
}

impl Ask {
    pub(crate) async fn execute(
        self,
        client: &ProviderClient,
        cancel: &CancellationToken,
        events: Events<'_>,
        hooks: &dyn Hooks,
        accounting: &crate::usage::Accounting,
    ) -> Result<Message, ModelError> {
        let Ask {
            id,
            settings,
            mut messages,
            response_format,
            mut tools,
            stream,
            visible_retries,
        } = self;
        let target = &settings.model;
        let provider = Provider::for_model(target, client);
        messages.insert(0, Message::system(&settings.system_prompt));
        // Offered like the turn's tools, so a request that carries them hits the
        // same prompt cache slot.
        if provider.tool_calling() {
            smelt_llm::sort_tools_for_cache_stability(&mut tools);
        } else {
            tools.clear();
        }

        let mut request_opts = ChatRequestOptions {
            cache: provider
                .default_cache_config(settings.cache_ttl_long, Some(&settings.session_id)),
            fast_mode: settings.fast_mode,
            ..ChatRequestOptions::default()
        };
        if let Some(format) = response_format {
            request_opts.response_format = Some(ResponseFormat {
                name: format.name,
                schema: format.schema,
            });
        }

        let on_retry = |delay: std::time::Duration, attempt: u32| {
            events(TurnEvent::Retrying {
                delay_ms: delay.as_millis() as u64,
                attempt,
            });
        };
        let on_delta = |delta: ProviderStreamEvent| match delta {
            ProviderStreamEvent::TextDelta(text) => events(TurnEvent::TextDelta {
                delta: text.to_string(),
            }),
            ProviderStreamEvent::DraftRejected => events(TurnEvent::ResponseDraftRejected),
            _ => {}
        };
        let on_attempt = |info: RequestAttemptInfo<'_>| {
            accounting.record(
                RequestAttempt {
                    session_id: &settings.session_id,
                    model: target,
                    purpose: RequestPurpose::Ask { id },
                    info: &info,
                },
                hooks,
                events,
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
                settings.reasoning_effort.clone(),
                &request_opts,
                &opts,
            )
            .await
        {
            Ok(response) => {
                events(usage_event(target, response.usage, None, true));
                if let Err(error) = crate::errors::require_complete(response.metadata.ending) {
                    if stream {
                        events(TurnEvent::ResponseDraftRejected);
                    }
                    return Err(error);
                }
                let message = Message::assistant_with_reasoning(
                    response.content.map(protocol::Content::text),
                    response.reasoning_content,
                    response.reasoning_details,
                    (!response.tool_calls.is_empty()).then_some(response.tool_calls),
                );
                if message.is_empty_answer() {
                    Err(ModelError::empty_answer(
                        response.metadata.finish_reason.as_deref(),
                    ))
                } else {
                    Ok(message)
                }
            }
            Err(error) => Err(ModelError {
                kind: classify_provider_error(&error),
                message: error.to_string().replace('\n', " "),
            }),
        }
    }
}
