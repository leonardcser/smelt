//! Reusable turn configuration. History belongs to the caller or a conversation.
use protocol::clock::{Clock, RealClock};
use protocol::{HistoryItem, ModelError, ModelTarget, StartTurnInput, TurnEvent};
use smelt_kernel::{
    Budget, CombinedHooks, CombinedPolicies, CombinedTools, Compaction, Hooks, Outcome, Policy,
    Services, Tools, Turn, TurnSettings,
};
use smelt_llm::{CancellationToken, ProviderClient};

use crate::client::{EventContext, Observers};
use crate::{Session, TurnHandle};
use std::future::Future;
use std::sync::Arc;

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
    require_terminal_tool: bool,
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
            require_terminal_tool: false,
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
            require_terminal_tool: self.require_terminal_tool,
            compaction: self.compaction.clone(),
            ..Turn::new(self.settings.clone(), input)
        };
        TurnRequest {
            agent: self,
            turn,
            observers: Vec::new(),
        }
    }
    pub fn conversation(&self) -> Conversation<'_> {
        self.conversation_from(ConversationState::default())
    }

    /// Resume from application-owned history and the last issued turn number.
    pub fn conversation_from(&self, state: ConversationState) -> Conversation<'_> {
        Conversation::new(self, &self.settings.session_id, state.into())
    }

    /// A queued conversation using this agent's session ID. Run the driver
    /// alongside clients or spawn it. Dropping all clients drains accepted work.
    pub fn session(self) -> (Session, impl Future<Output = Option<Arc<Outcome>>>) {
        self.session_from(ConversationState::default())
    }

    /// Start a queued conversation from the same state as [`Self::conversation_from`].
    pub fn session_from(
        self,
        state: ConversationState,
    ) -> (Session, impl Future<Output = Option<Arc<Outcome>>>) {
        let id = self.settings.session_id.clone();
        Session::from_state(Arc::new(self), id, state)
    }

    /// Ask against a snapshot without executing tools or advancing history.
    /// Uses the agent's model, system prompt, request hooks and observers.
    pub fn ask(
        &self,
        history: &[HistoryItem],
        question: impl Into<String>,
    ) -> impl Future<Output = Result<String, ModelError>> + '_ {
        self.ask_in(&self.settings.session_id, history, question)
    }

    pub(crate) fn ask_in(
        &self,
        session_id: &str,
        history: &[HistoryItem],
        question: impl Into<String>,
    ) -> impl Future<Output = Result<String, ModelError>> + '_ {
        let mut messages = protocol::history_to_messages(history);
        messages.push(protocol::Message::user(protocol::Content::text(
            question.into(),
        )));
        let mut request = smelt_kernel::Ask::new(self.settings.clone(), messages);
        session_id.clone_into(&mut request.settings.session_id);
        async move {
            let events = self.observers.scoped(&request.settings.session_id, None);
            let message = smelt_kernel::ask(
                request,
                &self.client,
                &CancellationToken::new(),
                &events,
                &self.hooks,
            )
            .await?;
            crate::client::answer_text(message)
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
    observers: Vec<ScopedObserver<'a>>,
}

type ScopedObserver<'a> = Box<dyn FnMut(&TurnEvent) + Send + 'a>;

impl<'a> TurnRequest<'a> {
    /// Observe only this turn. The callback may borrow local state until `run` returns.
    pub fn on_event(mut self, observer: impl FnMut(&TurnEvent) + Send + 'a) -> Self {
        self.observers.push(Box::new(observer));
        self
    }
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
    /// Split execution from control. The caller drives the future; no task is spawned.
    pub fn controlled(self) -> (impl Future<Output = Outcome> + 'a, TurnHandle) {
        let (handle, controls) = TurnHandle::new(self.turn.turn_id);
        (self.run_with(controls), handle)
    }

    pub async fn run(self) -> Outcome {
        self.controlled().0.await
    }

    async fn run_with(self, mut controls: smelt_kernel::Controls) -> Outcome {
        let agent = self.agent;
        let events = agent
            .observers
            .scoped(&self.turn.settings.session_id, Some(self.turn.turn_id));
        if self.observers.is_empty() {
            return smelt_kernel::run(self.turn, agent.services(&events), &mut controls).await;
        }
        let observers = std::sync::Mutex::new(self.observers);
        let dispatch = |event: TurnEvent| {
            for observer in observers.lock().unwrap().iter_mut() {
                observer(&event);
            }
            events(event);
        };
        smelt_kernel::run(self.turn, agent.services(&dispatch), &mut controls).await
    }
}

/// Application-owned history and the last issued turn number. Keep the ID,
/// settings and tools on the agent, not in the saved conversation.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct ConversationState {
    pub history: Vec<HistoryItem>,
    pub turns: u64,
}

/// Share history with queued readers without copying it or inventing an outcome.
#[derive(Clone)]
pub(crate) struct Progress {
    pub(crate) turns: u64,
    initial: Option<Arc<Vec<HistoryItem>>>,
    pub(crate) last: Option<Arc<Outcome>>,
}

impl From<ConversationState> for Progress {
    fn from(state: ConversationState) -> Self {
        Self {
            turns: state.turns,
            initial: (!state.history.is_empty()).then(|| Arc::new(state.history)),
            last: None,
        }
    }
}

impl Progress {
    pub(crate) fn history(&self) -> &[HistoryItem] {
        self.last
            .as_ref()
            .map(|out| &out.history)
            .or(self.initial.as_deref())
            .map_or(&[], Vec::as_slice)
    }

    pub(crate) fn snapshot(&self) -> ConversationState {
        ConversationState {
            history: self.history().to_vec(),
            turns: self.turns,
        }
    }
}

/// A serial conversation. The last completed turn owns its history. Dropping
/// a send future leaves that history intact. Use `Agent::turn` for owned results.
pub struct Conversation<'a> {
    agent: &'a Agent,
    session_id: &'a str,
    pub(crate) progress: Progress,
}

impl<'a> Conversation<'a> {
    pub(crate) fn new(agent: &'a Agent, session_id: &'a str, progress: Progress) -> Self {
        Self {
            agent,
            session_id,
            progress,
        }
    }

    pub fn history(&self) -> &[HistoryItem] {
        self.progress.history()
    }

    pub fn snapshot(&self) -> ConversationState {
        self.progress.snapshot()
    }
    /// Snapshot the conversation now. A later send cannot change this question.
    pub fn ask(
        &self,
        question: impl Into<String>,
    ) -> impl Future<Output = Result<String, ModelError>> + 'a {
        self.agent.ask_in(self.session_id, self.history(), question)
    }

    pub(crate) async fn send_with(
        &mut self,
        input: StartTurnInput,
        controls: smelt_kernel::Controls,
    ) -> &Arc<Outcome> {
        self.progress.turns += 1;
        let outcome = self
            .agent
            .turn(input)
            .session_id(self.session_id)
            .turn_id(self.progress.turns)
            .history(self.history().to_vec())
            .run_with(controls)
            .await;
        self.progress.initial = None;
        self.progress.last.insert(Arc::new(outcome))
    }

    pub async fn send(&mut self, input: impl Into<StartTurnInput>) -> &Outcome {
        let (_, controls) = TurnHandle::new(self.progress.turns + 1);
        self.send_with(input.into(), controls).await
    }
}
