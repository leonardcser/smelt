//! What a turn talks to: the tools the model may call, the policy that lets
//! a call run, and the hooks a host may use to shape requests and responses.

use futures_util::future::BoxFuture;
use protocol::{
    HistoryItem, InvocationId, Message, ModelHistoryCoordinates, ModelTarget, ToolExecutionMode,
    ToolInvocation, ToolOutcome, TurnEvent,
};
use serde_json::Value;
use smelt_llm::{CancellationToken, ProviderClient, RequestAttemptInfo, ToolDefinition};
use std::collections::HashMap;
use std::sync::Arc;

/// Where a turn reports what happens, in order.
pub type Events<'a> = &'a (dyn Fn(TurnEvent) + Send + Sync);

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

/// One call the model made.
#[derive(Clone, Debug)]
pub struct ToolCall {
    pub invocation_id: InvocationId,
    /// The provider's ID for the call.
    pub call_id: String,
    pub name: String,
    pub args: HashMap<String, Value>,
    pub called_at_ms: u64,
    /// Fires when the call should stop, before the turn stops awaiting it.
    pub cancel: CancellationToken,
    /// Where the call streams its output while it runs.
    pub output: OutputSink,
}

/// Where a running call streams its output, one line at a time.
#[derive(Clone)]
pub struct OutputSink(Arc<dyn Fn(String) + Send + Sync>);

impl OutputSink {
    pub fn new(sink: impl Fn(String) + Send + Sync + 'static) -> Self {
        Self(Arc::new(sink))
    }

    /// A sink that drops every line.
    pub fn discard() -> Self {
        Self::new(|_| {})
    }

    pub fn line(&self, line: String) {
        (self.0)(line);
    }
}

impl std::fmt::Debug for OutputSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OutputSink")
    }
}

/// The tools a turn offers the model.
pub trait Tools: Send + Sync {
    /// The tools the model may call. Read before every request, so the set
    /// may change during a turn.
    fn definitions(&self) -> Vec<ToolDefinition>;

    /// How tool `name` runs, or `None` when there is no such tool.
    fn execution(&self, name: &str) -> Option<ToolExecutionMode>;

    /// Runs an allowed call.
    fn call<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, ToolOutcome>;
}

/// Tools from several sources, offered as one. A tool name belongs to the
/// first source that has it.
#[derive(Default)]
pub struct CombinedTools {
    sources: Vec<Box<dyn Tools>>,
}

impl CombinedTools {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds `tools` after the sources already here.
    pub fn with(mut self, tools: impl Tools + 'static) -> Self {
        self.sources.push(Box::new(tools));
        self
    }

    fn source(&self, name: &str) -> Option<&dyn Tools> {
        self.sources
            .iter()
            .map(AsRef::as_ref)
            .find(|source| source.execution(name).is_some())
    }
}

impl Tools for CombinedTools {
    fn definitions(&self) -> Vec<ToolDefinition> {
        let mut seen = std::collections::HashSet::new();
        self.sources
            .iter()
            .flat_map(|source| source.definitions())
            .filter(|definition| seen.insert(definition.function.name.clone()))
            .collect()
    }

    fn execution(&self, name: &str) -> Option<ToolExecutionMode> {
        self.source(name)?.execution(name)
    }

    fn call<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, ToolOutcome> {
        match self.source(&call.name) {
            Some(source) => source.call(call),
            None => NoTools.call(call),
        }
    }
}

/// Offers the model no tools.
pub struct NoTools;

impl Tools for NoTools {
    fn definitions(&self) -> Vec<ToolDefinition> {
        Vec::new()
    }

    fn execution(&self, _name: &str) -> Option<ToolExecutionMode> {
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
    Allow,
    /// The call does not run; `outcome` answers it.
    Deny(ToolOutcome),
}

/// Lets every call run.
pub struct AllowAll;

impl Policy for AllowAll {
    fn check<'a>(&'a self, _call: &'a ToolCall) -> BoxFuture<'a, Verdict> {
        Box::pin(std::future::ready(Verdict::Allow))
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

    /// A round of calls finished with `invocations`, which join `history`
    /// next. Editing their results changes what the model sees.
    fn on_tool_results(&self, _invocations: &mut [ToolInvocation], _history: &[HistoryItem]) {}

    /// An attempt at a provider request finished, failed ones included, as
    /// for logging every request.
    fn on_request_attempt(&self, _attempt: &RequestAttempt<'_>) {}
}

/// One finished attempt at a provider request.
pub struct RequestAttempt<'a> {
    /// The session whose prompt cache the request keyed.
    pub session_id: &'a str,
    pub model: &'a ModelTarget,
    pub purpose: RequestPurpose,
    /// What was sent and how it went.
    pub info: &'a RequestAttemptInfo<'a>,
}

/// What a provider request was for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestPurpose {
    /// A step of turn `turn_id`, sent with `history_len` history items.
    Turn { turn_id: u64, history_len: usize },
    /// Ask `id`, outside the conversation.
    Ask { id: u64 },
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

    /// Offers `names`, each answering with `label`.
    struct Labeled(&'static str, &'static [&'static str]);

    impl Tools for Labeled {
        fn definitions(&self) -> Vec<ToolDefinition> {
            self.1
                .iter()
                .map(|name| {
                    ToolDefinition::new(smelt_llm::FunctionSchema {
                        name: (*name).into(),
                        description: self.0.into(),
                        parameters: serde_json::json!({}),
                    })
                })
                .collect()
        }

        fn execution(&self, name: &str) -> Option<ToolExecutionMode> {
            self.1
                .contains(&name)
                .then_some(ToolExecutionMode::Concurrent)
        }

        fn call<'a>(&'a self, _call: &'a ToolCall) -> BoxFuture<'a, ToolOutcome> {
            Box::pin(std::future::ready(ToolOutcome::ok(self.0)))
        }
    }

    fn call(name: &str) -> ToolCall {
        ToolCall {
            invocation_id: InvocationId::new(1),
            call_id: "c".into(),
            name: name.into(),
            args: HashMap::new(),
            called_at_ms: 0,
            cancel: CancellationToken::new(),
            output: OutputSink::discard(),
        }
    }

    #[tokio::test]
    async fn combined_tools_give_each_name_to_its_first_source() {
        let tools = CombinedTools::new()
            .with(Labeled("first", &["shared", "a"]))
            .with(Labeled("second", &["shared", "b"]));

        let definitions: Vec<_> = tools
            .definitions()
            .into_iter()
            .map(|d| (d.function.name, d.function.description))
            .collect();
        assert_eq!(
            definitions,
            [
                ("shared".into(), "first".into()),
                ("a".into(), "first".into()),
                ("b".into(), "second".into()),
            ]
        );
        assert_eq!(tools.call(&call("shared")).await.content, "first");
        assert_eq!(tools.call(&call("b")).await.content, "second");
        assert!(tools.call(&call("missing")).await.is_error);
    }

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
