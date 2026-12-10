//! What a turn talks to: the tools the model may call, the policy that lets
//! a call run, and the hooks a host may use to shape requests and responses.

use futures_util::future::BoxFuture;
use protocol::request_log::{RequestAuditPayloadMode, RequestLogEntry};
use protocol::{
    EngineEvent, HistoryItem, InvocationId, Message, ModelHistoryCoordinates, StyledLines,
    ToolOutcome,
};
use serde_json::Value;
use smelt_llm::{ProviderClient, ToolDefinition};
use std::collections::HashMap;
use std::sync::Arc;

/// Where a turn reports what happens, in order.
pub type Events<'a> = &'a (dyn Fn(EngineEvent) + Send + Sync);

/// Everything a turn talks to.
pub struct Services<'a> {
    /// How the turn reaches model providers.
    pub client: ProviderClient,
    pub clock: &'a dyn protocol::clock::Clock,
    pub tools: &'a dyn Tools,
    pub policy: &'a dyn Policy,
    pub hooks: &'a dyn Hooks,
    pub events: Events<'a>,
}

/// How an allowed call runs alongside the turn's other calls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Execution {
    /// Starts as soon as it is allowed, alongside the other calls.
    Concurrent,
    /// Runs alone, after the concurrent calls, in the order it was allowed.
    /// For tools that wait on a person.
    Sequential,
}

/// One call the model made.
#[derive(Clone, Debug)]
pub struct ToolCall {
    pub invocation_id: InvocationId,
    /// The provider's ID for the call.
    pub call_id: String,
    pub name: String,
    pub args: HashMap<String, Value>,
    pub called_at_ms: u64,
}

/// The tools a turn offers the model.
pub trait Tools: Send + Sync {
    /// The tools the model may call. Read before every request, so the set
    /// may change during a turn.
    fn definitions(&self) -> Vec<ToolDefinition>;

    /// How tool `name` runs, or `None` when there is no such tool.
    fn execution(&self, name: &str) -> Option<Execution>;

    /// Runs an allowed call.
    fn call<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, ToolOutcome>;

    /// The turn `turn_id` starts; its calls follow.
    fn begin_turn(&self, _turn_id: u64) {}

    /// The turn `turn_id` ended, however it ended.
    fn end_turn(&self, _turn_id: u64) {}
}

/// Offers the model no tools.
pub struct NoTools;

impl Tools for NoTools {
    fn definitions(&self) -> Vec<ToolDefinition> {
        Vec::new()
    }

    fn execution(&self, _name: &str) -> Option<Execution> {
        None
    }

    fn call<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(std::future::ready(ToolOutcome::error(format!(
            "tool not found: {}",
            call.name
        ))))
    }
}

/// Decides whether a call may run.
pub trait Policy: Send + Sync {
    /// Decides `call`. Asking a person, if anyone, happens inside.
    fn check<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, Verdict>;
}

/// A policy's decision about one call.
#[derive(Debug)]
pub enum Verdict {
    /// The call runs. `message` reaches the model with its result.
    Allow { message: Option<String> },
    /// The policy refused the call, which answers with `outcome`.
    Block {
        outcome: ToolOutcome,
        summary: StyledLines,
    },
    /// A person refused the call, which answers with `outcome`.
    Decline { outcome: ToolOutcome },
}

/// Lets every call run.
pub struct AllowAll;

impl Policy for AllowAll {
    fn check<'a>(&'a self, _call: &'a ToolCall) -> BoxFuture<'a, Verdict> {
        Box::pin(std::future::ready(Verdict::Allow { message: None }))
    }
}

/// Where a host shapes a turn. Every hook defaults to changing nothing.
pub trait Hooks: Send + Sync {
    /// A request is about to go out with `messages`.
    fn prepare_request<'a>(
        &'a self,
        _turn_id: u64,
        _messages: PreparedRequestMessages,
        _estimated_tokens: u32,
    ) -> BoxFuture<'a, RequestDecision> {
        Box::pin(std::future::ready(RequestDecision::Continue))
    }

    /// The model answered `message`. `Some` replaces it before it is kept.
    fn on_response<'a>(
        &'a self,
        _turn_id: u64,
        _message: Message,
    ) -> BoxFuture<'a, Option<Message>> {
        Box::pin(std::future::ready(None))
    }

    /// The conversation outgrew the model's context window. A replacement
    /// retries the request once; `Continue` fails the turn.
    fn recover_context_limit<'a>(
        &'a self,
        _turn_id: u64,
        _messages: Vec<Message>,
    ) -> BoxFuture<'a, RequestDecision> {
        Box::pin(std::future::ready(RequestDecision::Continue))
    }

    /// A provider request attempt of session `session_id` finished.
    fn audit(&self, _session_id: &str, _entry: RequestLogEntry, _payload: RequestAuditPayloadMode) {
    }
}

/// Hooks that change nothing.
pub struct NoHooks;

impl Hooks for NoHooks {}

/// What a hook decides about the next request.
#[derive(Debug)]
pub enum RequestDecision {
    Continue,
    /// End the turn without sending another request or acknowledging pending
    /// steering inputs. The host retains those inputs for a subsequent turn.
    Stop,
    Replace {
        messages: Vec<Message>,
        coordinates: ModelHistoryCoordinates,
    },
    /// Replace the model view without discarding canonical message metadata.
    ReplaceModelHistory {
        history: Vec<HistoryItem>,
        coordinates: ModelHistoryCoordinates,
    },
    Abort(String),
}

impl RequestDecision {
    pub fn replace_canonical_history(messages: Vec<Message>) -> Self {
        Self::Replace {
            messages,
            coordinates: ModelHistoryCoordinates::canonical(),
        }
    }

    pub fn replace_model_history(
        history: Vec<HistoryItem>,
        coordinates: ModelHistoryCoordinates,
    ) -> Self {
        Self::ReplaceModelHistory {
            history,
            coordinates,
        }
    }
}

/// The messages of a request: the wire view, with the system prompt, and the
/// model view without it.
#[derive(Clone, Debug)]
pub struct PreparedRequestMessages {
    messages: Arc<Vec<Message>>,
    model_start: usize,
}

impl PreparedRequestMessages {
    pub fn new(messages: Vec<Message>, model_start: usize) -> Self {
        let model_start = model_start.min(messages.len());
        Self {
            messages: Arc::new(messages),
            model_start,
        }
    }

    pub fn model_only(messages: Vec<Message>) -> Self {
        Self::new(messages, 0)
    }

    pub fn wire(&self) -> &[Message] {
        self.messages.as_slice()
    }

    pub fn model(&self) -> &[Message] {
        &self.messages[self.model_start..]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepared_request_exposes_wire_and_model_views() {
        let wire = vec![
            Message::system("system"),
            Message::user(protocol::Content::text("hello")),
        ];
        let messages = PreparedRequestMessages::new(wire.clone(), 1);

        assert_eq!(messages.wire(), wire.as_slice());
        assert_eq!(messages.model(), &wire[1..]);
    }

    #[test]
    fn prepared_request_clamps_model_start() {
        let wire = vec![Message::system("system")];
        let messages = PreparedRequestMessages::new(wire.clone(), usize::MAX);

        assert_eq!(messages.wire(), wire.as_slice());
        assert!(messages.model().is_empty());
    }
}
