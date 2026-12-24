//! Reusable agent configuration. History belongs to the caller.
use protocol::clock::{Clock, RealClock};
use protocol::{HistoryItem, ModelError, ModelTarget, StartTurnInput, TurnEvent};
use smelt_kernel::{
    Budget, CombinedHooks, CombinedPolicies, CombinedTools, Compaction, Events, Hooks, Policy,
    Services, Summary, Tools, TurnSettings,
};
use smelt_llm::ProviderClient;

use crate::client::{EventContext, Observers};
use crate::{Inference, TurnRequest};
use std::sync::Arc;

/// Every setting of a conversation, with no history. Turns and summaries of one
/// agent send the same system prompt and tools, so they share its prompt cache.
/// Clones are cheap and share tools, policies, hooks and observers:
/// change a setting for one turn on a clone.
///
/// Tools, policies, hooks and observers are additive; other options replace
/// earlier values. No tools or limits by default.
#[derive(Clone)]
pub struct Agent {
    pub(crate) settings: TurnSettings,
    pub(crate) client: ProviderClient,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) tools: CombinedTools,
    pub(crate) policies: CombinedPolicies,
    pub(crate) hooks: CombinedHooks,
    pub(crate) observers: Observers,
    pub(crate) budget: Budget,
    pub(crate) require_terminal_tool: bool,
    pub(crate) compaction: Option<Compaction>,
}

impl Agent {
    pub(crate) fn new(client: ProviderClient, model: ModelTarget) -> Self {
        Self {
            settings: TurnSettings::new(model),
            client,
            clock: Arc::new(RealClock),
            tools: CombinedTools::new(),
            policies: CombinedPolicies::default(),
            hooks: CombinedHooks::default(),
            observers: Observers::default(),
            budget: Budget::default(),
            require_terminal_tool: false,
            compaction: None,
        }
    }
    /// Names the conversation to observers, tools and the provider's prompt
    /// cache. It stores no history.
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
    pub fn temperature(mut self, value: f64) -> Self {
        self.settings.model.config.temperature = Some(value);
        self
    }
    /// Most tokens the model may write in one response.
    pub fn max_tokens(mut self, value: u32) -> Self {
        self.settings.model.config.max_tokens = Some(value);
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
    /// Only a successful standalone terminal tool can complete a turn.
    /// Text answers consume rounds and trigger bounded retries.
    pub fn require_terminal_tool(mut self) -> Self {
        self.require_terminal_tool = true;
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
        self.observers.push(observer);
        self
    }
    pub fn clock(mut self, clock: impl Clock + 'static) -> Self {
        self.clock = Arc::new(clock);
        self
    }
    pub fn budget(mut self, budget: Budget) -> Self {
        self.budget = budget;
        self
    }
    /// Let turns summarize older history when it grows too long.
    pub fn compaction(mut self, policy: Compaction) -> Self {
        self.compaction = Some(policy);
        self
    }

    /// Start a turn. Pass earlier history with [`TurnRequest::history`].
    pub fn turn<'a>(&self, input: impl Into<StartTurnInput>) -> TurnRequest<'a> {
        TurnRequest::new(self.clone(), input.into())
    }

    /// Start a turn that goes on with `history` without new input, such as after
    /// a failed or cancelled turn.
    pub fn resume<'a>(&self, history: Vec<HistoryItem>) -> TurnRequest<'a> {
        self.turn("").history(history)
    }

    /// Ask about `history` without offering tools or changing it.
    pub fn ask(&self, history: &[HistoryItem], question: impl Into<String>) -> Inference {
        let mut messages = protocol::history_to_messages(history);
        messages.push(protocol::Message::user(protocol::Content::text(
            question.into(),
        )));
        Inference::new(self.clone(), messages)
    }

    /// Summarize the older part of `history`, whatever the compaction
    /// threshold, leaving `history` as it is. `None` means nothing is old
    /// enough. [`Summary::apply`] puts it in place, also after more turns.
    /// Dropping the future cancels it.
    pub async fn summarize(&self, history: &[HistoryItem]) -> Result<Option<Summary>, ModelError> {
        let policy = self.compaction.clone().unwrap_or_default();
        let events = self.observers.scoped(&self.settings.session_id, None);
        let services = self.services(&events);
        smelt_kernel::summarize_history(history, &policy, &self.settings, services).await
    }

    /// Whether `history` has reached the compaction threshold and a summary
    /// would shorten it. Turns decide the same way before each request.
    pub fn needs_summary(&self, history: &[HistoryItem]) -> bool {
        self.compaction
            .as_ref()
            .is_some_and(|policy| policy.is_due(history, &self.settings, &self.tools.definitions()))
    }

    pub(crate) fn services<'a>(&'a self, events: Events<'a>) -> Services<'a> {
        Services {
            client: self.client.clone(),
            clock: self.clock.as_ref(),
            tools: &self.tools,
            policy: &self.policies,
            hooks: &self.hooks,
            events,
        }
    }
}
