//! Ordered composition for host decisions. Empty chains allow normal execution.
use crate::{
    BoxFuture, CompactionContext, Hooks, Policy, PreparedRequestMessages, RequestAttempt,
    RequestDecision, ToolCall, Verdict,
};
use protocol::{HistoryItem, Message, ModelError, ToolInvocation};
use std::sync::Arc;

#[derive(Clone, Default)]
pub struct CombinedPolicies(Vec<Arc<dyn Policy>>);

impl CombinedPolicies {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with(mut self, policy: impl Policy + 'static) -> Self {
        self.0.push(Arc::new(policy));
        self
    }
}

impl Policy for CombinedPolicies {
    fn check<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, Verdict> {
        Box::pin(async move {
            for policy in &self.0 {
                if let deny @ Verdict::Deny(_) = policy.check(call).await {
                    return deny;
                }
            }
            Verdict::Allow
        })
    }
}

/// Decisions stop at the first non-Continue. Response edits, tool edits and
/// observers run in insertion order, each seeing the edits before it.
#[derive(Clone, Default)]
pub struct CombinedHooks(Vec<Arc<dyn Hooks>>);

impl CombinedHooks {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with(mut self, hooks: impl Hooks + 'static) -> Self {
        self.0.push(Arc::new(hooks));
        self
    }
}

impl Hooks for CombinedHooks {
    fn prepare_request<'a>(
        &'a self,
        context: crate::TurnContext,
        messages: PreparedRequestMessages,
        tokens: u32,
    ) -> BoxFuture<'a, RequestDecision> {
        Box::pin(async move {
            for hook in &self.0 {
                let decision = hook
                    .prepare_request(context.clone(), messages.clone(), tokens)
                    .await;
                if !matches!(decision, RequestDecision::Continue) {
                    return decision;
                }
            }
            RequestDecision::Continue
        })
    }
    fn recover_context_limit<'a>(
        &'a self,
        context: crate::TurnContext,
        messages: Vec<Message>,
    ) -> BoxFuture<'a, RequestDecision> {
        Box::pin(async move {
            for hook in &self.0 {
                let decision = hook
                    .recover_context_limit(context.clone(), messages.clone())
                    .await;
                if !matches!(decision, RequestDecision::Continue) {
                    return decision;
                }
            }
            RequestDecision::Continue
        })
    }
    fn on_response<'a>(
        &'a self,
        context: crate::TurnContext,
        message: Message,
    ) -> BoxFuture<'a, Option<Message>> {
        Box::pin(async move {
            let mut replacement = None;
            for hook in &self.0 {
                let current = replacement.as_ref().unwrap_or(&message);
                if let Some(next) = hook.on_response(context.clone(), current.clone()).await {
                    replacement = Some(next);
                }
            }
            replacement
        })
    }
    fn on_compact<'a>(
        &'a self,
        context: CompactionContext<'a>,
    ) -> BoxFuture<'a, Result<(), ModelError>> {
        Box::pin(async move {
            for hook in &self.0 {
                hook.on_compact(context).await?;
            }
            Ok(())
        })
    }
    fn on_tool_results(
        &self,
        context: crate::TurnContext,
        calls: &mut [ToolInvocation],
        history: &[HistoryItem],
    ) {
        for hook in &self.0 {
            hook.on_tool_results(context.clone(), calls, history);
        }
    }
    fn on_request_attempt(&self, attempt: &RequestAttempt<'_>) {
        for hook in &self.0 {
            hook.on_request_attempt(attempt);
        }
    }
}
