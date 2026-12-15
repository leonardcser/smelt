//! Plan once from semantic history. A retained exchange is one history item,
//! even when a model request expands it to several tool messages.
use crate::{compact, usage::Accounting, Ask, Events, Hooks, Services, TurnSettings};
use protocol::{Compaction, HistoryItem, Message, ModelError};
use smelt_llm::{CancellationToken, ProviderClient, ToolDefinition};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactionReason {
    Manual,
    Threshold,
    ContextLimit,
}

#[derive(Clone, Copy)]
pub struct CompactionContext<'a> {
    pub reason: CompactionReason,
    pub session_id: &'a str,
    /// Manual compaction is not part of a turn.
    pub turn_id: Option<u64>,
    pub history: &'a [HistoryItem],
    pub summarized_history: &'a [HistoryItem],
    pub estimated_tokens: u32,
    pub cancel: &'a CancellationToken,
}

/// Summarize a history on demand using the same hooks and provider as a turn.
/// On failure or cancellation no history is changed.
pub async fn compact_history(
    history: &mut Vec<HistoryItem>,
    policy: &Compaction,
    settings: &TurnSettings,
    services: Services<'_>,
    cancel: &CancellationToken,
) -> Result<bool, ModelError> {
    let messages = protocol::history_to_messages(history);
    let tools = services.tools.definitions();
    let estimate =
        crate::estimate::estimate_prompt_tokens(&settings.system_prompt, &messages, &tools);
    let summarizer = Summarizer {
        settings,
        turn_id: None,
        client: &services.client,
        tools: &tools,
        hooks: services.hooks,
        events: services.events,
        cancel,
        accounting: &Accounting::default(),
    };
    let result = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(ModelError { kind: protocol::ModelErrorKind::Cancelled, message: "compaction cancelled".into() }),
        result = summarizer.compact(policy, history, &messages, estimate, CompactionReason::Manual) => result?,
    };
    if let Some(replacement) = result {
        *history = replacement;
        Ok(true)
    } else {
        Ok(false)
    }
}

pub(crate) struct Summarizer<'a> {
    pub settings: &'a TurnSettings,
    pub turn_id: Option<u64>,
    pub client: &'a ProviderClient,
    pub tools: &'a [ToolDefinition],
    pub hooks: &'a dyn Hooks,
    pub events: Events<'a>,
    pub cancel: &'a CancellationToken,
    pub accounting: &'a Accounting,
}

impl Summarizer<'_> {
    pub async fn compact(
        &self,
        policy: &Compaction,
        history: &[HistoryItem],
        messages: &[Message],
        estimated_tokens: u32,
        reason: CompactionReason,
    ) -> Result<Option<Vec<HistoryItem>>, ModelError> {
        let checkpoint = matches!(history.first(), Some(HistoryItem::Summary { .. }))
            || messages.first().is_some_and(compact::is_summary);
        let Some(end) = compact::plan(history.len(), policy.keep_recent, checkpoint) else {
            return Ok(None);
        };
        let summarized_history = &history[..end];
        self.hooks
            .before_compact(CompactionContext {
                reason,
                session_id: &self.settings.session_id,
                turn_id: self.turn_id,
                history,
                summarized_history,
                estimated_tokens,
                cancel: self.cancel,
            })
            .await?;
        let prompt = compact::task(&policy.prompt, &messages[usize::from(checkpoint)..]);
        let first_kept = summarized_history
            .iter()
            .map(protocol::history_item_message_count)
            .sum::<usize>();
        let summary = compact::summarize(&messages[..first_kept], prompt, |messages| {
            let ask = Ask {
                tools: self.tools.to_vec(),
                ..Ask::new(self.settings.clone(), messages)
            };
            Box::pin(ask.execute(
                self.client,
                self.cancel,
                self.events,
                self.hooks,
                self.accounting,
            ))
        })
        .await?;
        let mut compacted = vec![HistoryItem::Summary {
            prefix: policy.prefix.clone(),
            summary,
        }];
        compacted.extend_from_slice(&history[end..]);
        Ok(Some(compacted))
    }
}
