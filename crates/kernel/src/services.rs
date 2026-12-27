//! What a turn talks to: the tools the model may call, the policy that lets
//! a call run, and the hooks a host may use to shape requests and responses.

use futures_util::future::BoxFuture;
use protocol::{
    HistoryItem, InvocationId, Message, ModelTarget, ToolExecutionMode, ToolInvocation,
    ToolOutcome, TurnEvent,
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

/// Identity and cancellation scoped to a turn. Session IDs come from the
/// application, not from tool arguments or the model.
#[derive(Clone, Debug, Default)]
pub struct TurnContext {
    pub session_id: Arc<str>,
    pub turn_id: u64,
    pub cancel: CancellationToken,
}

impl TurnContext {
    pub fn new(session_id: impl Into<Arc<str>>, turn_id: u64, cancel: CancellationToken) -> Self {
        Self {
            session_id: session_id.into(),
            turn_id,
            cancel,
        }
    }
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
    /// The token is a child of the turn's token, scoped to this call.
    pub context: TurnContext,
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

/// Tool data, not a control signal. [`Tools::is_terminal`] determines the
/// destination of successful results before any handlers run.
#[derive(Debug, PartialEq)]
pub enum ToolResult {
    Output(ToolOutcome),
    Json(Value),
}

impl From<ToolOutcome> for ToolResult {
    fn from(outcome: ToolOutcome) -> Self {
        Self::Output(outcome)
    }
}

impl ToolResult {
    /// Render an ordinary tool's result for the model.
    pub fn into_outcome(self) -> ToolOutcome {
        match self {
            Self::Output(outcome) => outcome,
            Self::Json(value) => ToolOutcome::ok(value.to_string()),
        }
    }
}

/// The tools a turn offers the model.
pub trait Tools: Send + Sync {
    /// The tools the model may call. Read before every request, so the set
    /// may change during a turn.
    fn definitions(&self) -> Vec<ToolDefinition>;

    /// How tool `name` runs, or `None` when there is no such tool.
    fn execution(&self, name: &str) -> Option<ToolExecutionMode>;

    /// A terminal call must be alone. Success returns the JSON value (or
    /// plain output text) to the application, not the model. Errors allow
    /// repair. Mixed batches are rejected before policy checks or side effects.
    fn is_terminal(&self, _name: &str) -> bool {
        false
    }

    /// Runs an allowed call.
    fn call<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, ToolResult>;

    /// Restrict both visibility and dispatch. Works on individual sources
    /// and on an entire collection, even when definitions change at runtime.
    fn only(self, names: &[&str]) -> impl Tools
    where
        Self: Sized,
    {
        SelectedTools {
            source: self,
            names: names.iter().map(|name| name.to_string()).collect(),
        }
    }
}

struct SelectedTools<T> {
    source: T,
    names: std::collections::HashSet<String>,
}

impl<T: Tools> Tools for SelectedTools<T> {
    fn definitions(&self) -> Vec<ToolDefinition> {
        let mut defs = self.source.definitions();
        defs.retain(|def| self.names.contains(&def.function.name));
        defs
    }
    fn execution(&self, name: &str) -> Option<ToolExecutionMode> {
        if self.names.contains(name) {
            self.source.execution(name)
        } else {
            None
        }
    }
    fn is_terminal(&self, name: &str) -> bool {
        self.names.contains(name) && self.source.is_terminal(name)
    }
    fn call<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, ToolResult> {
        if self.names.contains(&call.name) {
            self.source.call(call)
        } else {
            NoTools.call(call)
        }
    }
}

/// Tools from several sources, offered as one. A tool name belongs to the
/// first source that has it. Clones share the sources.
#[derive(Clone, Default)]
pub struct CombinedTools {
    sources: Vec<Arc<dyn Tools>>,
}

impl CombinedTools {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds `tools` after the sources already here.
    pub fn with(mut self, tools: impl Tools + 'static) -> Self {
        self.sources.push(Arc::new(tools));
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

    fn is_terminal(&self, name: &str) -> bool {
        self.source(name)
            .is_some_and(|source| source.is_terminal(name))
    }

    fn call<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, ToolResult> {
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

    fn call<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, ToolResult> {
        Box::pin(std::future::ready(
            ToolOutcome::error(format!("tool not found: {}", call.name)).into(),
        ))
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
        _context: TurnContext,
        _messages: PreparedRequestMessages,
        _estimated_tokens: u32,
    ) -> BoxFuture<'a, RequestDecision> {
        Box::pin(std::future::ready(RequestDecision::Continue))
    }

    /// The model answered `message`. `Some` replaces it before it is kept.
    fn on_response<'a>(
        &'a self,
        _context: TurnContext,
        _message: Message,
    ) -> BoxFuture<'a, Option<Message>> {
        Box::pin(std::future::ready(None))
    }

    /// The conversation outgrew the model's context window. A replacement
    /// retries the request once. `Continue` falls through to the turn's
    /// compaction policy or fails the turn if recovery is disabled.
    fn recover_context_limit<'a>(
        &'a self,
        _context: TurnContext,
        _messages: Vec<Message>,
    ) -> BoxFuture<'a, RequestDecision> {
        Box::pin(std::future::ready(RequestDecision::Continue))
    }

    /// Older history is being summarized. Runs beside the summary, once per
    /// compaction, and the history changes only after both succeed. An error
    /// leaves it unchanged; handle errors locally for best effort. When the
    /// summary fails or the turn stops, the returned future is dropped.
    fn on_compact<'a>(
        &'a self,
        _context: crate::CompactionContext<'a>,
    ) -> BoxFuture<'a, Result<(), protocol::ModelError>> {
        Box::pin(std::future::ready(Ok(())))
    }

    /// A round of calls finished with `invocations`, which join `history`
    /// next. Editing their results changes what the model sees.
    fn on_tool_results(
        &self,
        _context: TurnContext,
        _invocations: &mut [ToolInvocation],
        _history: &[HistoryItem],
    ) {
    }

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
    /// Price of this attempt, shared with the session usage event.
    pub cost_usd: Option<f64>,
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

/// What a hook decides about the next request. An empty replacement
/// changes nothing.
#[derive(Debug)]
pub enum RequestDecision {
    Continue,
    /// Interrupt the turn without sending another request.
    Stop,
    /// Complete normally at the request boundary. Commit pending notes but
    /// leave unacknowledged steering inputs with the host for its next turn.
    Finish,
    /// Send the request with these messages as the conversation instead, as
    /// after compacting it.
    Replace(Vec<Message>),
    /// Like `Replace`, keeping what history items know beyond their messages.
    ReplaceHistory(Vec<HistoryItem>),
    Abort(String),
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

        fn call<'a>(&'a self, _call: &'a ToolCall) -> BoxFuture<'a, ToolResult> {
            Box::pin(std::future::ready(ToolOutcome::ok(self.0).into()))
        }
    }

    fn call(name: &str) -> ToolCall {
        ToolCall {
            invocation_id: InvocationId::new(1),
            call_id: "c".into(),
            name: name.into(),
            args: HashMap::new(),
            called_at_ms: 0,
            context: TurnContext::default(),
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
        assert_eq!(
            tools.call(&call("shared")).await,
            ToolOutcome::ok("first").into()
        );
        assert_eq!(
            tools.call(&call("b")).await,
            ToolOutcome::ok("second").into()
        );
        assert!(
            matches!(tools.call(&call("missing")).await, ToolResult::Output(out) if out.is_error)
        );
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
