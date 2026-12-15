//! Compaction: a summary that stands in for a conversation's older messages,
//! so the conversation fits its model's context window again.

use futures_util::future::BoxFuture;
use protocol::{Compaction, Content, Message, ModelError, ModelErrorKind, Role};

/// What the model is asked to write. Everything before it mirrors the
/// conversation, so the request shares the conversation's prompt cache.
const SUMMARY_TASK: &str = include_str!("compact_task.md");

const INSTRUCTIONS_PREAMBLE: &str =
    "The user has asked you to pay special attention to the following when summarizing:";

const INTENT_PREAMBLE: &str = "Recent user intent anchors, verbatim. These may include completed requests. Use them as evidence for task priority and return/resume instructions, while distinguishing completed work, the current focus, and the overall objective. Do not assume the latest user message replaces the overall objective.";

const TOOL_DENIED: &str = "Tool use is not allowed during compaction. Respond with text only.";

/// Recent user messages quoted to the summarizer, and their byte budgets.
const INTENT_MESSAGES: usize = 3;
const INTENT_BUDGET: usize = 12_000;
const INTENT_MESSAGE_MAX: usize = 6_000;

/// Retries after an empty answer.
const EMPTY_RETRIES: usize = 2;
/// Fresh starts after the model calls tools again despite the denial.
const TOOL_CALL_RESTARTS: usize = 2;

/// Where the messages kept by `keep_recent` begin, or `None` when nothing
/// before them is worth summarizing: no messages, or only an earlier summary.
pub fn message_boundary(messages: &[Message], keep_recent: usize) -> Option<usize> {
    let starts = exchange_starts(messages);
    let count = plan(
        starts.len(),
        keep_recent,
        messages.first().is_some_and(is_summary),
    )?;
    Some(starts.get(count).copied().unwrap_or(messages.len()))
}

/// Both wire and semantic histories count whole exchanges. A checkpoint
/// with no new exchanges is never a useful summary request.
pub(crate) fn plan(exchanges: usize, keep_recent: usize, checkpoint: bool) -> Option<usize> {
    let count = exchanges.saturating_sub(keep_recent);
    (count > usize::from(checkpoint)).then_some(count)
}

/// Summarizes the older messages of `messages`, keeping the recent ones
/// `compaction` names. `answer` sends one request and returns the model's
/// reply; it decides the model, the system prompt and the tools, so a
/// request carrying the conversation's own shares its prompt cache.
///
/// The model may not call tools. Calls are answered with a denial and the
/// request is retried, as is an empty answer. `Ok(None)` means nothing was
/// old enough to summarize.
pub async fn summarize_messages<'a>(
    messages: &[Message],
    compaction: &Compaction,
    answer: impl FnMut(Vec<Message>) -> BoxFuture<'a, Result<Message, ModelError>>,
) -> Result<Option<String>, ModelError> {
    let Some(first_kept) = message_boundary(messages, compaction.keep_recent) else {
        return Ok(None);
    };
    let prompt = task(&compaction.prompt, messages);
    summarize(&messages[..first_kept], prompt, answer)
        .await
        .map(Some)
}

pub(crate) async fn summarize<'a>(
    messages: &[Message],
    prompt: String,
    mut answer: impl FnMut(Vec<Message>) -> BoxFuture<'a, Result<Message, ModelError>>,
) -> Result<String, ModelError> {
    let mut request = messages.to_vec();
    request.push(Message::user(Content::text(prompt)));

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
                    message: "The model kept calling tools instead of summarizing.".into(),
                });
            }
            restarts += 1;
            denied = None;
            continue;
        }
        let summary = reply
            .and_then(|reply| reply.content)
            .map(|content| smelt_text::trim_whitespace(&content.text_content()).to_string())
            .filter(|summary| !summary.is_empty());
        match summary {
            Some(summary) => return Ok(summary),
            None if empty_retries == EMPTY_RETRIES => {
                return Err(ModelError {
                    kind: ModelErrorKind::EmptyAnswer,
                    message: "The model returned an empty summary.".into(),
                })
            }
            None => {
                empty_retries += 1;
                denied = None;
            }
        }
    }
}

/// Where each exchange of `messages` starts. An assistant message that calls
/// tools forms one exchange with the tool results after it.
fn exchange_starts(messages: &[Message]) -> Vec<usize> {
    let mut starts = Vec::new();
    let mut index = 0;
    while index < messages.len() {
        starts.push(index);
        let calls_tools = messages[index].role == Role::Assistant
            && messages[index]
                .tool_calls
                .as_ref()
                .is_some_and(|calls| !calls.is_empty());
        index += 1;
        if calls_tools {
            while messages.get(index).is_some_and(|m| m.role == Role::Tool) {
                index += 1;
            }
        }
    }
    starts
}

pub(crate) fn is_summary(message: &Message) -> bool {
    message.role == Role::User
        && message.content.as_ref().is_some_and(|content| {
            matches!(
                protocol::classify_user_history_content(content),
                protocol::UserHistoryContent::CompactionSummary { .. }
            )
        })
}

fn text(message: &Message) -> String {
    message
        .content
        .as_ref()
        .map(|content| smelt_text::trim_whitespace(&content.text_content()).to_string())
        .unwrap_or_default()
}

/// The final request message: the summary task, then what to pay attention
/// to, from `instructions` and the latest user messages of `messages`.
pub(crate) fn task(prompt: &protocol::CompactionPrompt, messages: &[Message]) -> String {
    use protocol::CompactionPrompt;
    let instructions = match prompt {
        CompactionPrompt::Replace(task) => return task.clone(),
        CompactionPrompt::Append(extra) => Some(extra.as_str()),
        CompactionPrompt::Default => None,
    };
    let instructions = instructions
        .map(smelt_text::trim_whitespace)
        .filter(|text| !text.is_empty());
    let attention: Vec<String> = instructions
        .map(str::to_string)
        .into_iter()
        .chain(recent_intent(messages))
        .collect();
    let task = smelt_text::trim_whitespace(SUMMARY_TASK);
    if attention.is_empty() {
        return task.to_string();
    }
    format!(
        "{task}\n\n{INSTRUCTIONS_PREAMBLE}\n{}",
        attention.join("\n\n")
    )
}

/// The latest user messages, quoted, so the summary keeps what the user
/// asked for in their own words.
fn recent_intent(messages: &[Message]) -> Option<String> {
    let mut quoted = Vec::new();
    let mut budget = INTENT_BUDGET;
    for message in messages.iter().rev() {
        if quoted.len() == INTENT_MESSAGES || budget == 0 {
            break;
        }
        if message.role != Role::User || is_summary(message) {
            continue;
        }
        let text = text(message);
        if text.is_empty() {
            continue;
        }
        let clipped = clip(&text, INTENT_MESSAGE_MAX.min(budget));
        budget = budget.saturating_sub(clipped.len());
        quoted.push(clipped);
    }
    if quoted.is_empty() {
        return None;
    }
    let anchors = quoted.iter().rev().enumerate().map(|(i, text)| {
        format!(
            "<user_message index=\"{}\">\n{text}\n</user_message>",
            i + 1
        )
    });
    Some(
        std::iter::once(INTENT_PREAMBLE.to_string())
            .chain(anchors)
            .collect::<Vec<_>>()
            .join("\n\n"),
    )
}

/// `text` cut to at most `max` bytes, marked when cut.
fn clip(text: &str, max: usize) -> String {
    const MARK: &str = "\n[truncated]";
    if text.len() <= max {
        return text.to_string();
    }
    let end = smelt_text::prev_char_boundary(text, max.saturating_sub(MARK.len()) + 1);
    format!("{}{MARK}", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{FunctionCall, ToolCall};

    fn user(text: &str) -> Message {
        Message::user(Content::text(text))
    }

    fn assistant(text: &str) -> Message {
        Message::assistant(Some(Content::text(text)), None, None)
    }

    fn calling(id: &str) -> Message {
        Message::assistant(
            None,
            None,
            Some(vec![ToolCall::new(
                id.into(),
                FunctionCall {
                    name: "read".into(),
                    arguments: "{}".into(),
                },
            )]),
        )
    }

    fn conversation() -> Vec<Message> {
        vec![
            user("fix the bug"),
            calling("c1"),
            Message::tool("c1".into(), "file", false),
            assistant("fixed"),
            user("now test it"),
        ]
    }

    /// Answers with `replies` in order, recording each request.
    struct Script {
        replies: Vec<Result<Message, ModelError>>,
        requests: Vec<Vec<Message>>,
    }

    impl Script {
        fn new(replies: Vec<Result<Message, ModelError>>) -> Self {
            Self {
                replies,
                requests: Vec::new(),
            }
        }

        async fn compact(&mut self, messages: &[Message]) -> Result<Option<String>, ModelError> {
            summarize_messages(messages, &Compaction::default(), |request| {
                self.requests.push(request);
                Box::pin(std::future::ready(self.replies.remove(0)))
            })
            .await
        }
    }

    #[test]
    fn the_boundary_keeps_a_tool_exchange_whole() {
        let messages = conversation();
        assert_eq!(message_boundary(&messages, 1), Some(4));
        assert_eq!(message_boundary(&messages, 2), Some(3));
        assert_eq!(message_boundary(&messages, 3), Some(1));
        assert_eq!(message_boundary(&messages, 4), None);
        assert_eq!(message_boundary(&messages, 0), Some(messages.len()));
    }

    #[test]
    fn a_lone_earlier_summary_is_not_summarized_again() {
        let messages = vec![
            Message::user(protocol::compaction_summary_content("before")),
            user("next"),
        ];
        assert_eq!(message_boundary(&messages, 1), None);
        assert_eq!(message_boundary(&[user("a"), user("b")], 1), Some(1));
    }

    #[tokio::test]
    async fn compaction_summarizes_the_older_messages_and_keeps_the_rest() {
        let messages = conversation();
        let mut script = Script::new(vec![Ok(assistant(" the summary "))]);

        let compacted = script.compact(&messages).await.unwrap().unwrap();

        assert_eq!(compacted, "the summary");
        let request = &script.requests[0];
        assert_eq!(request[..4], messages[..4]);
        let task = text(&request[4]);
        assert!(task.starts_with("The conversation above is becoming long."));
        assert!(task.contains("<user_message index=\"1\">\nfix the bug\n</user_message>"));
        assert!(task.contains("<user_message index=\"2\">\nnow test it\n</user_message>"));
    }

    #[tokio::test]
    async fn compaction_denies_tool_calls_then_starts_over() {
        let messages = conversation();
        let mut script = Script::new(vec![
            Ok(calling("x")),
            Ok(calling("y")),
            Ok(assistant("summary")),
        ]);

        let compacted = script.compact(&messages).await.unwrap().unwrap();

        assert_eq!(compacted, "summary");
        let [first, denied, restarted] = &script.requests[..] else {
            panic!("expected three requests");
        };
        assert_eq!(denied[..first.len()], first[..]);
        assert_eq!(denied[first.len()], calling("x"));
        assert_eq!(
            denied[first.len() + 1],
            Message::tool("x".into(), TOOL_DENIED, true)
        );
        assert_eq!(restarted, first);
    }

    #[tokio::test]
    async fn compaction_retries_empty_answers_then_gives_up() {
        let empty = || Err(ModelError::empty_answer(None));
        let mut script = Script::new(vec![empty(), Ok(assistant("  ")), empty()]);

        let error = script.compact(&conversation()).await.unwrap_err();

        assert_eq!(error.kind, ModelErrorKind::EmptyAnswer);
        assert_eq!(script.requests.len(), 3);
    }

    #[tokio::test]
    async fn compaction_stops_at_a_failed_request() {
        let failure = ModelError {
            kind: ModelErrorKind::ContextWindow,
            message: "too long".into(),
        };
        let mut script = Script::new(vec![Err(failure.clone())]);

        assert_eq!(script.compact(&conversation()).await, Err(failure));
    }

    #[tokio::test]
    async fn compaction_with_nothing_old_enough_sends_nothing() {
        let mut script = Script::new(Vec::new());

        assert_eq!(script.compact(&[user("hi")]).await, Ok(None));
        assert!(script.requests.is_empty());
    }

    #[test]
    fn long_intent_is_clipped_on_a_char_boundary() {
        let clipped = clip(&"é".repeat(100), 21);
        assert!(clipped.len() <= 21);
        assert!(clipped.ends_with("\n[truncated]"));
    }
}
