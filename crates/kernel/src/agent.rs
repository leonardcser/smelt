//! A conversation that keeps its history from one turn to the next.

use crate::services::{AllowAll, Events, Hooks, NoHooks, NoTools, Policy, Services, Tools};
use crate::turn::{Outcome, Turn};
use protocol::clock::{Clock, RealClock};
use protocol::{
    HistoryItem, ModelHistoryCoordinates, ModelTarget, ReasoningEffort, RequestRuntimeConfig,
    StartTurnInput,
};
use smelt_llm::ProviderClient;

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
    pub model: ModelTarget,
    pub system_prompt: String,
    pub reasoning_effort: ReasoningEffort,
    /// The conversation so far.
    pub history: Vec<HistoryItem>,
    client: ProviderClient,
    clock: Box<dyn Clock>,
    tools: Box<dyn Tools>,
    policy: Box<dyn Policy>,
    hooks: Box<dyn Hooks>,
    turns: u64,
}

impl Agent {
    /// An agent on `model` with no tools, no system prompt, and no hooks,
    /// that lets every tool call run.
    pub fn new(model: ModelTarget) -> Self {
        Self {
            model,
            system_prompt: String::new(),
            reasoning_effort: ReasoningEffort::default(),
            history: Vec::new(),
            client: ProviderClient::new(smelt_llm::http_client()),
            clock: Box::new(RealClock),
            tools: Box::new(NoTools),
            policy: Box::new(AllowAll),
            hooks: Box::new(NoHooks),
            turns: 0,
        }
    }

    pub fn system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.system_prompt = prompt.into();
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
        let outcome = crate::run(
            Turn {
                turn_id: self.turns,
                session_id: String::new(),
                history: self.history.clone(),
                coordinates: ModelHistoryCoordinates::canonical(),
                input: input.into(),
                system_prompt: self.system_prompt.clone(),
                reasoning_effort: self.reasoning_effort.clone(),
                fast_mode: false,
                request_config: RequestRuntimeConfig::default(),
                model: self.model.clone(),
            },
            Services {
                client: self.client.clone(),
                clock: self.clock.as_ref(),
                tools: self.tools.as_ref(),
                policy: self.policy.as_ref(),
                hooks: self.hooks.as_ref(),
                events,
            },
            &mut controls,
        )
        .await;
        self.history.clone_from(&outcome.history);
        outcome
    }
}
