//! Reusable turn configuration. History belongs to the caller or a conversation.
use protocol::clock::{Clock, RealClock};
use protocol::{HistoryItem, ModelError, ModelTarget, StartTurnInput, TurnEvent};
use smelt_kernel::{
    Budget, CombinedHooks, CombinedPolicies, CombinedTools, Compaction, Hooks, Outcome, Policy,
    Services, Tools, Turn, TurnSettings,
};
use smelt_llm::{CancellationToken, ProviderClient};

use crate::client::{EventContext, Observers};

/// Share across sessions. Tools, policies, hooks and observers are additive;
/// scalar options replace earlier values. No tools or limits by default.
pub struct Agent {
    settings: TurnSettings,
    client: ProviderClient,
    clock: Box<dyn Clock>,
    tools: CombinedTools,
    policies: CombinedPolicies,
    hooks: CombinedHooks,
    observers: Observers,
    budget: Budget,
    compaction: Option<Compaction>,
}

impl Agent {
    pub(crate) fn new(client: ProviderClient, model: ModelTarget) -> Self {
        Self {
            settings: TurnSettings::new(model),
            client,
            clock: Box::new(RealClock),
            tools: CombinedTools::new(),
            policies: CombinedPolicies::default(),
            hooks: CombinedHooks::default(),
            observers: Observers::default(),
            budget: Budget::default(),
            compaction: None,
        }
    }
    /// Default for conversations, manual compaction and independent turns.
    pub fn session_id(mut self, id: impl Into<String>) -> Self {
        self.settings.session_id = id.into();
        self
    }
    pub fn tool_output(mut self, budget: smelt_kernel::ToolOutputBudget) -> Self {
        self.settings.tool_output = budget;
        self
    }
    pub fn reasoning_effort(mut self, effort: protocol::ReasoningEffort) -> Self {
        self.settings.reasoning_effort = effort;
        self
    }
    pub fn system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.settings.system_prompt = prompt.into();
        self
    }
    pub fn tools(mut self, tools: impl Tools + 'static) -> Self {
        self.tools = self.tools.with(tools);
        self
    }
    pub fn policy(mut self, policy: impl Policy + 'static) -> Self {
        self.policies = self.policies.with(policy);
        self
    }
    pub fn hooks(mut self, hooks: impl Hooks + 'static) -> Self {
        self.hooks = self.hooks.with(hooks);
        self
    }
    /// Observe each event with its request's session and optional turn ID.
    pub fn on_event(
        mut self,
        observer: impl Fn(EventContext<'_>, &TurnEvent) + Send + Sync + 'static,
    ) -> Self {
        self.observers.push(Box::new(observer));
        self
    }
    fn services<'a>(&'a self, events: smelt_kernel::Events<'a>) -> Services<'a> {
        Services {
            client: self.client.clone(),
            clock: self.clock.as_ref(),
            tools: &self.tools,
            policy: &self.policies,
            hooks: &self.hooks,
            events,
        }
    }
    pub fn clock(mut self, clock: impl Clock + 'static) -> Self {
        self.clock = Box::new(clock);
        self
    }
    pub fn budget(mut self, budget: Budget) -> Self {
        self.budget = budget;
        self
    }
    pub fn compaction(mut self, policy: Compaction) -> Self {
        self.compaction = Some(policy);
        self
    }
    /// Start an independent turn. No history is implicitly shared.
    pub fn turn(&self, input: impl Into<StartTurnInput>) -> TurnRequest<'_> {
        let turn = Turn {
            budget: self.budget,
            compaction: self.compaction.clone(),
            ..Turn::new(self.settings.clone(), input)
        };
        TurnRequest { agent: self, turn }
    }
    pub fn conversation(&self) -> Conversation<'_> {
        Conversation {
            agent: self,
            last: None,
            turns: 0,
        }
    }
    /// Apply the configured policy on demand, regardless of threshold.
    /// Returns false when disabled or nothing is old enough to summarize.
    pub async fn compact(&self, history: &mut Vec<HistoryItem>) -> Result<bool, ModelError> {
        let Some(policy) = &self.compaction else {
            return Ok(false);
        };
        smelt_kernel::compact_history(
            history,
            policy,
            &self.settings,
            self.services(&self.observers.scoped(&self.settings.session_id, None)),
            &CancellationToken::new(),
        )
        .await
    }
}

/// A single use of an agent. Per-request changes never mutate the agent.
pub struct TurnRequest<'a> {
    agent: &'a Agent,
    turn: Turn,
}

impl TurnRequest<'_> {
    /// Application-assigned ID for an independent turn (defaults to 1).
    pub fn turn_id(mut self, id: u64) -> Self {
        self.turn.turn_id = id;
        self
    }
    pub fn history(mut self, history: Vec<HistoryItem>) -> Self {
        self.turn.history = history;
        self
    }
    pub fn session_id(mut self, id: impl Into<String>) -> Self {
        self.turn.settings.session_id = id.into();
        self
    }
    pub fn system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.turn.settings.system_prompt = prompt.into();
        self
    }
    pub fn budget(mut self, budget: Budget) -> Self {
        self.turn.budget = budget;
        self
    }
    pub fn cancel(mut self, cancel: CancellationToken) -> Self {
        self.turn.cancel = cancel;
        self
    }
    pub async fn run(self) -> Outcome {
        let agent = self.agent;
        let (_sender, mut controls) = tokio::sync::mpsc::unbounded_channel();
        let events = agent
            .observers
            .scoped(&self.turn.settings.session_id, Some(self.turn.turn_id));
        smelt_kernel::run(self.turn, agent.services(&events), &mut controls).await
    }
}

/// A serial conversation. The last completed turn owns its history. Dropping
/// a send future leaves that history intact. Use `Agent::turn` for owned results.
pub struct Conversation<'a> {
    agent: &'a Agent,
    last: Option<Outcome>,
    turns: u64,
}

impl Conversation<'_> {
    pub fn history(&self) -> &[HistoryItem] {
        self.last.as_ref().map_or(&[], |out| out.history.as_slice())
    }
    pub async fn send(&mut self, input: impl Into<StartTurnInput>) -> &Outcome {
        self.turns += 1;
        let request = self
            .agent
            .turn(input)
            .turn_id(self.turns)
            .history(self.history().to_vec());
        self.last.insert(request.run().await)
    }
}
