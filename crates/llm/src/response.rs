use crate::{ProviderStreamEvent, ToolCallStreamEvent};
use protocol::{FunctionCall, ReasoningBlock, ReasoningKind, TokenUsage, ToolCall};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompletedReasoningPart {
    pub kind: ReasoningKind,
    pub content: String,
}

/// Provider chat response normalized across wire APIs.
#[derive(Clone)]
pub struct ChatResponse {
    pub content: Option<String>,
    pub reasoning_content: Option<String>,
    pub reasoning_parts: Vec<CompletedReasoningPart>,
    pub reasoning_details: Option<Vec<ReasoningBlock>>,
    pub tool_calls: Vec<ToolCall>,
    pub usage: TokenUsage,
    pub tokens_per_sec: Option<f64>,
    pub metadata: ChatResponseMetadata,
}

/// Output speed of a model request: its output tokens over its full time, the
/// wait for the first one included. `None` when either is too small to rate.
pub fn tokens_per_sec(output_tokens: u32, elapsed: std::time::Duration) -> Option<f64> {
    (output_tokens > 0 && elapsed.as_millis() > 0)
        .then(|| f64::from(output_tokens) / elapsed.as_secs_f64())
}

/// How a reply ended, in the same terms for every wire API. Each adapter
/// reads it from its own finish reason.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Ending {
    /// The model finished its answer.
    #[default]
    Complete,
    /// The model finished on tool calls.
    ToolCalls,
    /// The reply stopped at the output token limit.
    OutputLimit,
    /// The reply stopped at the end of the context window.
    ContextWindow,
    /// The provider ended the reply on an error.
    Error,
}

#[derive(Clone, Default)]
pub struct ChatResponseMetadata {
    pub codex_turn_state: Option<String>,
    pub ending: Ending,
    /// The finish reason as the provider sent it.
    pub finish_reason: Option<String>,
    pub stop_reason: Option<protocol::request_log::StopReason>,
    pub system_fingerprint: Option<String>,
}

impl ChatResponse {
    pub fn from_parsed(
        parsed: ParsedResponse,
        tokens_per_sec: Option<f64>,
        mut metadata: ChatResponseMetadata,
    ) -> Self {
        metadata.ending = parsed.ending;
        metadata.finish_reason = parsed.finish_reason;
        metadata.stop_reason = parsed.stop_reason;
        metadata.system_fingerprint = parsed.system_fingerprint;
        Self {
            content: parsed.content,
            reasoning_content: parsed.reasoning,
            reasoning_parts: parsed.reasoning_parts,
            reasoning_details: parsed.reasoning_blocks,
            tool_calls: parsed.tool_calls,
            usage: parsed.usage,
            tokens_per_sec,
            metadata,
        }
    }
}

/// Internal parsed fields from an API response.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedResponse {
    pub ending: Ending,
    /// The finish reason as the provider sent it.
    pub finish_reason: Option<String>,
    pub stop_reason: Option<protocol::request_log::StopReason>,
    pub system_fingerprint: Option<String>,
    pub content: Option<String>,
    pub reasoning: Option<String>,
    pub reasoning_parts: Vec<CompletedReasoningPart>,
    /// Provider-shaped reasoning blocks to round-trip on the next request.
    pub reasoning_blocks: Option<Vec<ReasoningBlock>>,
    pub tool_calls: Vec<ToolCall>,
    pub usage: TokenUsage,
}

impl ParsedResponse {
    pub fn malformed(&self, issue: impl Into<String>) -> crate::ProviderError {
        crate::ProviderError::MalformedResponse {
            issue: issue.into(),
            finish_reason: self.finish_reason.clone(),
            stop_reason: self.stop_reason.clone(),
            system_fingerprint: self.system_fingerprint.clone(),
            usage: Box::new(self.usage.clone()),
        }
    }

    /// Validate the entire batch before any call can reach a tool executor.
    /// A reply the provider ended on an error, or at the end of the context
    /// window, is cut short: it fails as that error, not as an answer.
    pub fn validate(&self) -> Result<(), crate::ProviderError> {
        match self.ending {
            Ending::Error => {
                return Err(crate::ProviderError::Stream(
                    "the provider ended the reply with an error".into(),
                ))
            }
            Ending::ContextWindow => {
                return Err(crate::ProviderError::ContextWindow(
                    "the reply reached the end of the model's context window".into(),
                ))
            }
            Ending::Complete | Ending::ToolCalls | Ending::OutputLimit => {}
        }
        let mut ids = std::collections::HashSet::new();
        for (index, call) in self.tool_calls.iter().enumerate() {
            let issue = if call.id.is_empty() || call.function.name.is_empty() {
                Some("incomplete tool-call metadata")
            } else if !ids.insert(&call.id) {
                Some("duplicate tool-call id")
            } else {
                match serde_json::from_str::<serde_json::Value>(&call.function.arguments) {
                    Ok(serde_json::Value::Object(_)) => None,
                    _ => Some("invalid or incomplete tool-call arguments"),
                }
            };
            if let Some(issue) = issue {
                return Err(self.malformed(format!("{issue} (index={index})")));
            }
        }
        if self.ending == Ending::ToolCalls && self.tool_calls.is_empty() {
            return Err(self.malformed("tool-call finish reason without tool calls"));
        }
        Ok(())
    }
}

pub fn non_empty(s: String) -> Option<String> {
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

pub fn non_empty_blocks(v: Vec<ReasoningBlock>) -> Option<Vec<ReasoningBlock>> {
    if v.is_empty() {
        None
    } else {
        Some(v)
    }
}

/// Add up the token counts a provider reported, if any.
pub fn sum_tokens(parts: impl IntoIterator<Item = Option<u32>>) -> Option<u32> {
    parts.into_iter().flatten().reduce(u32::saturating_add)
}

/// Stream frames report cumulative fields, sometimes split across events.
/// Merge before deriving uncached input, reasoning and context totals.
pub(crate) fn merge_usage(current: &mut serde_json::Value, update: &serde_json::Value) {
    if let Some(fields) = update.as_object() {
        for (key, value) in fields {
            if value.is_object() && current[key].is_object() {
                merge_usage(&mut current[key], value);
            } else if !value.is_null() {
                current[key] = value.clone();
            }
        }
    }
}

/// Usage in the shape both OpenAI APIs share, which differ only in the names
/// of the input and output counts. The reported input includes cached tokens.
/// Keep non-cached input for pricing, but preserve total/context tokens for
/// context-window accounting.
pub fn parse_openai_usage(u: &serde_json::Value, input_key: &str, output_key: &str) -> TokenUsage {
    let count = |value: &serde_json::Value| value.as_u64().and_then(|n| u32::try_from(n).ok());
    let input = count(&u[input_key]);
    let mut output = count(&u[output_key]);
    let total = count(&u["total_tokens"]);
    let details = &u[format!("{input_key}_details")];
    let read = count(&details["cached_tokens"])
        .or_else(|| count(&u["prompt_cache_hit_tokens"]))
        .or_else(|| count(&u["cached_tokens"]))
        .or_else(|| count(&u["cache_read_input_tokens"]));
    let write =
        count(&details["cache_write_tokens"]).or_else(|| count(&u["cache_created_input_tokens"]));
    let reasoning = count(&u[format!("{output_key}_details")]["reasoning_tokens"])
        .or_else(|| count(&u["reasoning_tokens"]));
    // Some compatible endpoints report reasoning outside the completion count.
    if let (Some(input), Some(visible), Some(thinking), Some(total)) =
        (input, output, reasoning, total)
    {
        if total
            .checked_sub(input)
            .and_then(|n| n.checked_sub(visible))
            == Some(thinking)
        {
            output = Some(visible + thinking);
        }
    }
    TokenUsage {
        context_tokens: total.or_else(|| sum_tokens([input, output])),
        prompt_tokens: input.map(|n| {
            n.saturating_sub(read.unwrap_or(0))
                .saturating_sub(write.unwrap_or(0))
        }),
        completion_tokens: output,
        cache_read_tokens: read,
        cache_write_tokens: write,
        reasoning_tokens: reasoning,
        // OpenRouter's BYOK charge excludes the upstream provider's invoice.
        reported_cost_usd: u["cost"]
            .as_f64()
            .filter(|cost| *cost >= 0.0 && u["is_byok"] == false),
        ..Default::default()
    }
}

/// A tool call while its parts stream in. Any part may still be empty.
#[derive(Clone, Default)]
pub struct ToolCallDraft {
    pub call_id: String,
    pub name: String,
    pub arguments: String,
}

impl ToolCallDraft {
    /// Set the id and name that are still missing.
    pub fn fill(&mut self, call_id: &str, name: &str) {
        if self.call_id.is_empty() {
            self.call_id = call_id.to_string();
        }
        if self.name.is_empty() {
            self.name = name.to_string();
        }
    }

    pub fn started<'a>(&'a self, stream_id: &'a str) -> ProviderStreamEvent<'a> {
        ProviderStreamEvent::ToolCall(ToolCallStreamEvent::Started {
            stream_id,
            call_id: self.known_call_id(),
            tool_name: self.known_name(),
        })
    }

    pub fn push_arguments(
        &mut self,
        stream_id: &str,
        delta: &str,
        on_delta: &mut dyn FnMut(ProviderStreamEvent),
    ) {
        if delta.is_empty() {
            return;
        }
        self.arguments.push_str(delta);
        on_delta(ProviderStreamEvent::ToolCall(
            ToolCallStreamEvent::ArgsDelta {
                stream_id,
                call_id: self.known_call_id(),
                tool_name: self.known_name(),
                delta,
            },
        ));
    }

    /// Report the call as finished, unless its id or name never arrived.
    pub fn finish(&self, stream_id: &str, on_delta: &mut dyn FnMut(ProviderStreamEvent)) {
        if self.call_id.is_empty() || self.name.is_empty() {
            return;
        }
        on_delta(ProviderStreamEvent::ToolCall(
            ToolCallStreamEvent::Finished {
                stream_id,
                call_id: &self.call_id,
                tool_name: &self.name,
                arguments: &self.arguments,
            },
        ));
    }

    fn known_call_id(&self) -> Option<&str> {
        (!self.call_id.is_empty()).then_some(self.call_id.as_str())
    }

    fn known_name(&self) -> Option<&str> {
        (!self.name.is_empty()).then_some(self.name.as_str())
    }
}

impl From<ToolCallDraft> for ToolCall {
    fn from(draft: ToolCallDraft) -> Self {
        Self::new(
            draft.call_id,
            FunctionCall {
                name: draft.name,
                arguments: draft.arguments,
            },
        )
    }
}

/// Ensure `tool_calls[].function.arguments` is valid JSON; some models emit malformed strings.
pub fn sanitize_tool_call_arguments(obj: &mut serde_json::Map<String, serde_json::Value>) {
    if let Some(tcs) = obj.get_mut("tool_calls").and_then(|v| v.as_array_mut()) {
        for tc in tcs {
            if let Some(args) = tc.get_mut("function").and_then(|f| f.get_mut("arguments")) {
                if let Some(s) = args.as_str() {
                    if serde_json::from_str::<serde::de::IgnoredAny>(s).is_err() {
                        *args = serde_json::json!("{}");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(tool_calls: Vec<ToolCall>) -> ParsedResponse {
        ParsedResponse {
            ending: Ending::ToolCalls,
            finish_reason: Some("tool_calls".into()),
            stop_reason: None,
            system_fingerprint: None,
            content: None,
            reasoning: None,
            reasoning_parts: Vec::new(),
            reasoning_blocks: None,
            tool_calls,
            usage: TokenUsage {
                prompt_tokens: Some(17),
                completion_tokens: Some(5),
                ..Default::default()
            },
        }
    }

    fn call(id: &str, arguments: &str) -> ToolCall {
        ToolCall::new(
            id.into(),
            FunctionCall {
                name: "test".into(),
                arguments: arguments.into(),
            },
        )
    }

    #[test]
    fn malformed_batch_preserves_usage_and_finish_reason_without_arguments() {
        for arguments in [
            "{\"sensitive-fixture\":",
            "[]",
            "null",
            "1",
            "\"sensitive-fixture\"",
        ] {
            let parsed = response(vec![call("valid", "{}"), call("invalid", arguments)]);
            let error = parsed.validate().unwrap_err();
            assert!(!format!("{error:?}").contains("sensitive-fixture"));
            let crate::ProviderError::MalformedResponse {
                issue,
                finish_reason,
                usage,
                ..
            } = error
            else {
                panic!("expected malformed response")
            };
            assert!(issue.contains("index=1"));
            assert_eq!(finish_reason.as_deref(), Some("tool_calls"));
            assert_eq!(*usage, parsed.usage);
        }
    }

    #[test]
    fn validates_metadata_duplicate_ids_and_empty_batch() {
        for calls in [
            vec![call("", "{}")],
            vec![call("duplicate", "{}"), call("duplicate", "{}")],
            vec![],
        ] {
            assert!(matches!(
                response(calls).validate(),
                Err(crate::ProviderError::MalformedResponse { .. })
            ));
        }
        let mut missing_name = call("id", "{}");
        missing_name.function.name.clear();
        assert!(response(vec![missing_name]).validate().is_err());
        assert!(response(vec![call("id", "{}")]).validate().is_ok());
    }

    #[test]
    fn reply_cut_short_by_the_provider_fails_as_that_error() {
        let ended = |ending| ParsedResponse {
            ending,
            content: Some("partial".into()),
            ..response(Vec::new())
        };
        let error = ended(Ending::Error).validate().unwrap_err();
        assert!(crate::retry_delay_for(&error, 0, None, 0).is_some());
        assert!(matches!(
            ended(Ending::ContextWindow).validate(),
            Err(crate::ProviderError::ContextWindow(_))
        ));
        assert!(ended(Ending::OutputLimit).validate().is_ok());
        assert!(ended(Ending::Complete).validate().is_ok());
    }
}
