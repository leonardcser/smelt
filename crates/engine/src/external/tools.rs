//! smelt's tools as an external agent calls them: smelt's policy judges each
//! call, the user decides the ones it asks about, and the host or the engine
//! runs it. Each agent answers the call its own way, through the call's `R`.

use crate::EngineEventSender;
use futures_util::{future::BoxFuture, stream::FuturesUnordered, StreamExt};
use protocol::{
    AgentMode, Decision, EngineEvent, InvocationId, ToolEvaluation, ToolMetadata, ToolOutcome,
};
use serde_json::Value;
use smelt_kernel::Tools;
use smelt_llm::CancellationToken;
use std::collections::HashMap;

/// An agent's call of a smelt tool.
pub(crate) struct Call<R> {
    /// The policy revision the call was made under; a later one voids it.
    pub(crate) policy_revision: u64,
    pub(crate) call_id: String,
    pub(crate) invocation_id: InvocationId,
    pub(crate) tool_name: String,
    pub(crate) args: HashMap<String, Value>,
    /// How the agent gets the result.
    pub(crate) reply: R,
}

/// What the agent's runtime does next with a call.
pub(crate) enum Next<R> {
    /// Run it with [`SmeltTools::run`].
    Run(Call<R>),
    /// Ask the user under request ID `id`, then hand the call to [`SmeltTools::ask`].
    Ask(u64, Call<R>, ToolMetadata),
    /// Answer the agent with this result.
    Reply(Call<R>, ToolOutcome),
}

pub(crate) struct SmeltTools<'a, R> {
    /// Calls that wait for the host or the user to answer a request, by its
    /// ID: the policy evaluation, the approval, or the run.
    waiting: HashMap<u64, Call<R>>,
    /// Calls the engine runs.
    running: FuturesUnordered<BoxFuture<'a, (Call<R>, ToolOutcome)>>,
    /// Fires for the calls the engine runs when they are drained.
    cancel: CancellationToken,
}

const STALE: &str = "Workspace or permission mode changed; retry the tool";

impl<'a, R: Send + 'a> SmeltTools<'a, R> {
    pub(crate) fn new() -> Self {
        Self {
            waiting: HashMap::new(),
            running: FuturesUnordered::new(),
            cancel: CancellationToken::new(),
        }
    }

    /// Asks the host to judge `call` with smelt's policy in `mode`.
    pub(crate) fn evaluate(&mut self, tx: &EngineEventSender, mode: AgentMode, call: Call<R>) {
        let request_id = crate::task::next_request_id();
        let _ = tx.send(EngineEvent::ToolEvaluationRequest {
            request_id,
            invocation_id: call.invocation_id,
            call_id: call.call_id.clone(),
            tool_name: call.tool_name.clone(),
            args: call.args.clone(),
            mode,
        });
        self.waiting.insert(request_id, call);
    }

    /// The policy judged request `id`. A call `stale` says no longer applies
    /// is refused.
    pub(crate) fn evaluated(
        &mut self,
        id: u64,
        evaluation: ToolEvaluation,
        stale: impl FnOnce(&Call<R>) -> bool,
    ) -> Option<Next<R>> {
        let call = self.waiting.remove(&id)?;
        if stale(&call) {
            return Some(refusal(call, STALE));
        }
        Some(match evaluation.decision {
            Decision::Allow => Next::Run(call),
            Decision::Ask => Next::Ask(id, call, evaluation.metadata),
            Decision::Deny | Decision::Error(_) => {
                refusal(call, "Tool blocked by smelt permission policy")
            }
        })
    }

    /// Keeps `call` until the user decides request `id`.
    pub(crate) fn ask(&mut self, id: u64, call: Call<R>) {
        self.waiting.insert(id, call);
    }

    /// The user decided request `id`; `None` when it was not about a smelt
    /// tool. A denial answers with `message`.
    pub(crate) fn decided(
        &mut self,
        id: u64,
        approved: bool,
        message: &str,
        stale: impl FnOnce(&Call<R>) -> bool,
    ) -> Option<Next<R>> {
        let call = self.waiting.remove(&id)?;
        Some(if stale(&call) {
            refusal(call, STALE)
        } else if approved {
            Next::Run(call)
        } else {
            refusal(call, message)
        })
    }

    /// Runs `call`: the host runs its own `tools`, the engine the rest.
    pub(crate) fn run(
        &mut self,
        call: Call<R>,
        tx: &EngineEventSender,
        payload: &protocol::StartTurnPayload,
        mcp_tools: &'a dyn Tools,
    ) {
        if payload.tools.iter().any(|tool| tool.name == call.tool_name) {
            let request_id = crate::task::next_request_id();
            let _ = tx.send(EngineEvent::ToolDispatch {
                request_id,
                invocation_id: call.invocation_id,
                call_id: call.call_id.clone(),
                tool_name: call.tool_name.clone(),
                args: call.args.clone(),
            });
            self.waiting.insert(request_id, call);
            return;
        }
        let output = {
            let tx = tx.clone();
            let (invocation_id, call_id) = (call.invocation_id, call.call_id.clone());
            smelt_kernel::OutputSink::new(move |line| {
                let _ = tx.send(
                    protocol::TurnEvent::ToolOutput {
                        invocation_id,
                        call_id: call_id.clone(),
                        line,
                    }
                    .into(),
                );
            })
        };
        let tool_call = smelt_kernel::ToolCall {
            invocation_id: call.invocation_id,
            call_id: call.call_id.clone(),
            name: call.tool_name.clone(),
            args: call.args.clone(),
            called_at_ms: 0,
            context: smelt_kernel::TurnContext::new(
                payload.session_id.as_str(),
                payload.turn_id,
                self.cancel.child_token(),
            ),
            output,
        };
        self.running.push(Box::pin(async move {
            let outcome = mcp_tools.call(&tool_call).await.into_outcome();
            (call, outcome)
        }));
    }

    /// The host ran request `id`.
    pub(crate) fn ran(&mut self, id: u64) -> Option<Call<R>> {
        self.waiting.remove(&id)
    }

    /// The next call the engine finished running, with the result to answer it
    /// with.
    pub(crate) async fn finished(&mut self) -> (Call<R>, ToolOutcome) {
        match self.running.next().await {
            Some(finished) => finished,
            None => std::future::pending().await,
        }
    }

    /// Calls still waiting on smelt.
    pub(crate) fn pending(&self) -> usize {
        self.waiting.len() + self.running.len()
    }

    /// How many calls the engine runs.
    pub(crate) fn running(&self) -> usize {
        self.running.len()
    }

    /// Forgets the calls `keep` rejects, which the agent no longer waits on.
    pub(crate) fn retain(&mut self, keep: impl Fn(&Call<R>) -> bool) {
        self.waiting.retain(|_, call| keep(call));
    }

    /// Takes every call still waiting, so the agent can be answered.
    pub(crate) fn drain(&mut self) -> Vec<Call<R>> {
        std::mem::take(&mut self.cancel).cancel();
        self.running.clear();
        self.waiting.drain().map(|(_, call)| call).collect()
    }
}

fn refusal<R>(call: Call<R>, message: &str) -> Next<R> {
    Next::Reply(call, ToolOutcome::new(message.into(), true, None))
}
