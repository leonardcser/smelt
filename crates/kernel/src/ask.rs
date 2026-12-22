//! One request outside the conversation, such as a title or a summary.

use crate::errors::classify_provider_error;
use crate::services::{Events, Hooks, RequestAttempt, RequestPurpose};
use crate::settings::TurnSettings;
use crate::usage::usage_event;
use futures_util::future::BoxFuture;
use protocol::{AskResponseFormat, Message, ModelError, ModelErrorKind, TurnEvent};
use smelt_llm::{
    CancellationToken, ChatOptions, ChatRequestOptions, Provider, ProviderClient,
    ProviderStreamEvent, RequestAttemptInfo, ResponseFormat, ToolDefinition,
};

const TOOL_DENIED: &str = "Tool use is not allowed here. Respond with text only.";

/// Retries after an empty answer.
const EMPTY_RETRIES: usize = 2;
/// Fresh starts after the model calls tools again despite the denial.
const TOOL_CALL_RESTARTS: usize = 2;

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

/// Gets an answer in text to a request that offers tools only to share the
/// conversation's prompt cache. `answer` sends one request and returns the
/// model's reply. Tool calls are answered with a denial and the request is
/// retried, as is an empty answer.
pub async fn text_answer<'a>(
    request: Vec<Message>,
    mut answer: impl FnMut(Vec<Message>) -> BoxFuture<'a, Result<Message, ModelError>>,
) -> Result<Message, ModelError> {
    let mut empty_retries = 0;
    let mut restarts = 0;
    let mut denied: Option<Vec<Message>> = None;
    loop {
        let reply = match answer(denied.clone().unwrap_or_else(|| request.clone())).await {
            Err(error) if error.kind == ModelErrorKind::EmptyAnswer => None,
            Err(error) => return Err(error),
            Ok(reply) => Some(reply),
        };
        let calls = reply
            .as_ref()
            .and_then(|reply| reply.tool_calls.as_ref())
            .filter(|calls| !calls.is_empty());
        if let (Some(reply), Some(calls)) = (&reply, calls) {
            if denied.is_none() {
                let mut retry = request.clone();
                retry.push(reply.clone());
                retry.extend(
                    calls
                        .iter()
                        .map(|call| Message::tool(call.id.clone(), TOOL_DENIED, true)),
                );
                denied = Some(retry);
                continue;
            }
            if restarts == TOOL_CALL_RESTARTS {
                return Err(ModelError {
                    kind: ModelErrorKind::InvalidResponse,
                    message: "The model kept calling tools instead of answering.".into(),
                });
            }
            restarts += 1;
            denied = None;
            continue;
        }
        match reply.filter(has_text) {
            Some(reply) => return Ok(reply),
            None if empty_retries == EMPTY_RETRIES => return Err(ModelError::empty_answer(None)),
            None => {
                empty_retries += 1;
                denied = None;
            }
        }
    }
}

fn has_text(message: &Message) -> bool {
    message
        .content
        .as_ref()
        .is_some_and(|content| !content.text_content().trim().is_empty())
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

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{Content, FunctionCall, ToolCall};

    fn text(text: &str) -> Message {
        Message::assistant(Some(Content::text(text)), None, None)
    }

    fn calling(id: &str) -> Message {
        let function = FunctionCall {
            name: "read".into(),
            arguments: "{}".into(),
        };
        Message::assistant(None, None, Some(vec![ToolCall::new(id.into(), function)]))
    }

    /// Answers one question with `replies` in order. Returns the outcome and
    /// each request.
    async fn run(
        replies: Vec<Result<Message, ModelError>>,
    ) -> (Result<Message, ModelError>, Vec<Vec<Message>>) {
        let mut replies = replies.into_iter();
        let mut requests = Vec::new();
        let outcome = text_answer(vec![Message::user(Content::text("why"))], |request| {
            requests.push(request);
            Box::pin(std::future::ready(replies.next().unwrap()))
        })
        .await;
        (outcome, requests)
    }

    #[tokio::test]
    async fn tool_calls_are_denied_then_the_request_starts_over() {
        let (outcome, requests) = run(vec![
            Ok(calling("x")),
            Ok(calling("y")),
            Ok(text("because")),
        ])
        .await;

        assert_eq!(outcome, Ok(text("because")));
        let [first, denied, restarted] = &requests[..] else {
            panic!("expected three requests");
        };
        assert_eq!(denied[..first.len()], first[..]);
        assert_eq!(
            denied[first.len()..],
            [calling("x"), Message::tool("x".into(), TOOL_DENIED, true)]
        );
        assert_eq!(restarted, first);
    }

    #[tokio::test]
    async fn endless_tool_calls_fail_the_request() {
        let (outcome, requests) = run((0..6).map(|_| Ok(calling("x"))).collect()).await;

        assert_eq!(outcome.unwrap_err().kind, ModelErrorKind::InvalidResponse);
        assert_eq!(requests.len(), 6);
    }

    #[tokio::test]
    async fn empty_answers_are_retried_before_giving_up() {
        let empty = || Err(ModelError::empty_answer(None));
        let (outcome, requests) = run(vec![empty(), Ok(text("  ")), empty()]).await;

        assert_eq!(outcome.unwrap_err().kind, ModelErrorKind::EmptyAnswer);
        assert_eq!(requests.len(), 3);
    }
}
