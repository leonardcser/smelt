//! A conversation that keeps its history from one turn to the next.

use crate::compact::{compact, Compacted};
use crate::services::{
    AllowAll, Events, Hooks, NoHooks, NoTools, Policy, PreparedRequestMessages, RequestAttempt,
    RequestDecision, Services, Tools,
};
use crate::settings::TurnSettings;
use crate::turn::{Outcome, Turn};
use futures_util::future::BoxFuture;
use protocol::clock::{Clock, RealClock};
use protocol::{
    Compaction, HistoryItem, Message, ModelError, ModelTarget, StartTurnInput, ToolInvocation,
};
use smelt_llm::{CancellationToken, ProviderClient};

/// A conversation with one model, the simplest way to use the kernel:
///
/// ```no_run
/// # async fn demo(model: protocol::ModelTarget) {
/// let mut agent = smelt_kernel::Agent::new(model).system_prompt("Be brief.");
/// agent.send("Hello!", &|event| println!("{event:?}")).await;
/// # }
/// ```
///
/// Each [`Agent::send`] runs one turn on the history so far and keeps what
/// the turn added. For steering or cancelling a turn while it runs, use
/// [`crate::run`] directly.
pub struct Agent {
    /// How every turn talks to the model.
    pub settings: TurnSettings,
    /// The conversation so far.
    pub history: Vec<HistoryItem>,
    client: ProviderClient,
    clock: Box<dyn Clock>,
    tools: Box<dyn Tools>,
    policy: Box<dyn Policy>,
    hooks: Box<dyn Hooks>,
    compaction: Option<Compaction>,
    turns: u64,
}

impl Agent {
    /// An agent on `model` with no tools, no system prompt, and no hooks,
    /// that lets every tool call run.
    pub fn new(model: ModelTarget) -> Self {
        Self {
            settings: TurnSettings::new(model),
            history: Vec::new(),
            client: ProviderClient::new(smelt_llm::http_client()),
            clock: Box::new(RealClock),
            tools: Box::new(NoTools),
            policy: Box::new(AllowAll),
            hooks: Box::new(NoHooks),
            compaction: None,
            turns: 0,
        }
    }

    pub fn system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.settings.system_prompt = prompt.into();
        self
    }

    pub fn tools(mut self, tools: impl Tools + 'static) -> Self {
        self.tools = Box::new(tools);
        self
    }

    pub fn policy(mut self, policy: impl Policy + 'static) -> Self {
        self.policy = Box::new(policy);
        self
    }

    pub fn hooks(mut self, hooks: impl Hooks + 'static) -> Self {
        self.hooks = Box::new(hooks);
        self
    }

    /// Compacts the conversation with `compaction` when a turn outgrows the
    /// model's context window, then retries the request.
    pub fn compaction(mut self, compaction: Compaction) -> Self {
        self.compaction = Some(compaction);
        self
    }

    pub fn client(mut self, client: ProviderClient) -> Self {
        self.client = client;
        self
    }

    pub fn clock(mut self, clock: impl Clock + 'static) -> Self {
        self.clock = Box::new(clock);
        self
    }

    /// Runs one turn on `input` and keeps its history. Events arrive at
    /// `events` as they happen. Dropping the future cancels the turn and
    /// keeps the history as it was.
    pub async fn send(&mut self, input: impl Into<StartTurnInput>, events: Events<'_>) -> Outcome {
        self.turns += 1;
        let (_controls_tx, mut controls) = tokio::sync::mpsc::unbounded_channel();
        let hooks = CompactingHooks {
            inner: self.hooks.as_ref(),
            summarizer: self.compaction.as_ref().map(|compaction| Summarizer {
                agent: self,
                compaction,
                events,
            }),
        };
        let outcome = crate::run(
            Turn {
                turn_id: self.turns,
                history: self.history.clone(),
                ..Turn::new(self.settings.clone(), input)
            },
            Services {
                client: self.client.clone(),
                clock: self.clock.as_ref(),
                tools: self.tools.as_ref(),
                policy: self.policy.as_ref(),
                hooks: &hooks,
                events,
            },
            &mut controls,
        )
        .await;
        self.history.clone_from(&outcome.history);
        outcome
    }

    /// Summarizes the older history with `compaction` and keeps the summary
    /// in its place. Returns whether anything was old enough to summarize.
    pub async fn compact(
        &mut self,
        compaction: &Compaction,
        events: Events<'_>,
    ) -> Result<bool, ModelError> {
        let messages = protocol::history_to_messages(&self.history);
        let summarizer = Summarizer {
            agent: self,
            compaction,
            events,
        };
        let Some(compacted) = summarizer.summarize(&messages).await? else {
            return Ok(false);
        };
        self.history = protocol::history_from_messages(compacted.apply(&messages));
        Ok(true)
    }
}

/// Summarizes on an agent's model, sharing its turns' prompt cache.
struct Summarizer<'a> {
    agent: &'a Agent,
    compaction: &'a Compaction,
    events: Events<'a>,
}

impl Summarizer<'_> {
    async fn summarize(&self, messages: &[Message]) -> Result<Option<Compacted>, ModelError> {
        let Agent {
            settings,
            client,
            tools,
            hooks,
            ..
        } = self.agent;
        let cancel = &CancellationToken::new();
        let events = self.events;
        compact(messages, self.compaction, |messages| {
            let ask = crate::Ask {
                tools: tools.definitions(),
                ..crate::Ask::new(settings.clone(), messages)
            };
            Box::pin(crate::ask(ask, client, cancel, events, hooks.as_ref()))
        })
        .await
    }
}

/// An agent's hooks, with compaction when a turn outgrows the context window.
struct CompactingHooks<'a> {
    inner: &'a dyn Hooks,
    summarizer: Option<Summarizer<'a>>,
}

impl Hooks for CompactingHooks<'_> {
    fn prepare_request<'a>(
        &'a self,
        turn_id: u64,
        messages: PreparedRequestMessages,
        estimated_tokens: u32,
    ) -> BoxFuture<'a, RequestDecision> {
        self.inner
            .prepare_request(turn_id, messages, estimated_tokens)
    }

    fn on_response<'a>(&'a self, turn_id: u64, message: Message) -> BoxFuture<'a, Option<Message>> {
        self.inner.on_response(turn_id, message)
    }

    fn recover_context_limit<'a>(
        &'a self,
        turn_id: u64,
        messages: Vec<Message>,
    ) -> BoxFuture<'a, RequestDecision> {
        Box::pin(async move {
            let decision = self
                .inner
                .recover_context_limit(turn_id, messages.clone())
                .await;
            let (RequestDecision::Continue, Some(summarizer)) = (&decision, &self.summarizer)
            else {
                return decision;
            };
            match summarizer.summarize(&messages).await {
                Ok(Some(compacted)) => {
                    RequestDecision::replace_canonical_history(compacted.apply(&messages))
                }
                Ok(None) | Err(_) => RequestDecision::Continue,
            }
        })
    }

    fn on_tool_results(&self, invocations: &mut [ToolInvocation], history: &[HistoryItem]) {
        self.inner.on_tool_results(invocations, history);
    }

    fn on_request_attempt(&self, attempt: &RequestAttempt<'_>) {
        self.inner.on_request_attempt(attempt);
    }
}
