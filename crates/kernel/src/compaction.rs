//! Shortening a history: when, how much of it, and the summary that stands in
//! for the rest.
use crate::estimate::{estimate_message_tokens, estimate_prompt_tokens};
use crate::{compact, usage::Accounting, Ask, Events, Hooks, Services, TurnSettings};
use protocol::{
    CompactionPrompt, CompactionState, HistoryItem, Message, ModelError, ModelErrorKind, TurnEvent,
};
use smelt_llm::{CancellationToken, ProviderClient, ToolDefinition};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Threshold {
    Tokens(u32),
    /// Inactive with an unknown context window.
    ContextPercent(u8),
}

/// How to summarize older history. A turn with a policy also summarizes when
/// the model rejects a request as too long. Token counts are estimates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Compaction {
    /// Summarize before a request that reaches this size. An earlier summary
    /// is only replaced along with more text than it holds, so a system prompt
    /// and tools that fill most of the limit cannot cause one per request.
    pub threshold: Option<Threshold>,
    /// Recent history to keep word for word, in whole exchanges. The latest
    /// exchange always stays. A summary has to make room, so older exchanges
    /// that would fill more than half of what the threshold leaves are
    /// summarized too.
    pub keep_tokens: u32,
    pub prompt: CompactionPrompt,
    /// Model-facing introduction to a summary. May be empty.
    pub prefix: String,
}

impl Default for Compaction {
    fn default() -> Self {
        Self {
            threshold: None,
            keep_tokens: 0,
            prompt: CompactionPrompt::Default,
            prefix: protocol::COMPACTION_SUMMARY_PREFIX.trim_end().into(),
        }
    }
}

impl Compaction {
    fn limit(&self, context_window: Option<u32>) -> Option<u32> {
        match self.threshold? {
            Threshold::Tokens(limit) => Some(limit),
            Threshold::ContextPercent(percent) => {
                let window = context_window.filter(|&window| window > 0)?;
                let limit = (u64::from(window) * u64::from(percent)).div_ceil(100);
                Some(limit.min(u64::from(u32::MAX)) as u32)
            }
        }
    }

    /// Whether `history` has reached the threshold and a summary would shorten
    /// it. Turns decide the same way before each request.
    pub fn is_due(
        &self,
        history: &[HistoryItem],
        settings: &TurnSettings,
        tools: &[ToolDefinition],
    ) -> bool {
        let messages = protocol::history_to_messages(history);
        let request_tokens = estimate_prompt_tokens(&settings.system_prompt, &messages, tools);
        let window = settings.model.config.context_window;
        self.plan(CompactionReason::Threshold, history, request_tokens, window)
            .is_some()
    }

    /// How many items at the start of `history` to summarize, if any.
    /// `request_tokens` is the size of a request that carries all of it.
    fn plan(
        &self,
        reason: CompactionReason,
        history: &[HistoryItem],
        request_tokens: u32,
        context_window: Option<u32>,
    ) -> Option<usize> {
        let limit = self.limit(context_window);
        let on_threshold = reason == CompactionReason::Threshold;
        if on_threshold && limit.is_none_or(|limit| request_tokens < limit) {
            return None;
        }
        let sizes: Vec<u32> = history.iter().map(item_tokens).collect();
        let fixed = request_tokens.saturating_sub(total(&sizes));
        let mut target = limit.or(context_window).unwrap_or(u32::MAX);
        if reason == CompactionReason::ContextLimit {
            target = target.min(request_tokens);
        }
        let keep = self.keep_tokens.min(target.saturating_sub(fixed) / 2);
        let mut kept = *sizes.last()?;
        let mut start = history.len() - 1;
        while start > 0 && kept.saturating_add(sizes[start - 1]) <= keep {
            start -= 1;
            kept += sizes[start];
        }
        let first_new = usize::from(starts_with_summary(history));
        let new = sizes.get(first_new..start).filter(|new| !new.is_empty())?;
        let worth_it = !on_threshold || total(new) > total(&sizes[..first_new]);
        worth_it.then_some(start)
    }
}

fn item_tokens(item: &HistoryItem) -> u32 {
    estimate_message_tokens(&protocol::history_to_messages(std::slice::from_ref(item)))
}

fn total(sizes: &[u32]) -> u32 {
    sizes.iter().fold(0, |sum, size| sum.saturating_add(*size))
}

fn starts_with_summary(history: &[HistoryItem]) -> bool {
    history.first().is_some_and(|item| {
        matches!(item, HistoryItem::Summary { .. })
            || protocol::history_to_messages(std::slice::from_ref(item))
                .first()
                .is_some_and(compact::is_summary)
    })
}

/// A summary of the start of a history. Make it from a snapshot, even while
/// the conversation goes on, and [`apply`](Self::apply) it when it suits.
#[derive(Clone, Debug, PartialEq)]
pub struct Summary {
    prefix: String,
    text: String,
    covered: Vec<HistoryItem>,
}

impl Summary {
    pub fn text(&self) -> &str {
        &self.text
    }

    fn item(&self) -> HistoryItem {
        HistoryItem::Summary {
            prefix: self.prefix.clone(),
            summary: self.text.clone(),
        }
    }

    /// The items the summary stands in for.
    pub fn covered(&self) -> &[HistoryItem] {
        &self.covered
    }

    /// Replaces the items the summary covers and keeps everything after them.
    /// Returns false, changing nothing, when `history` no longer starts with
    /// those items.
    pub fn apply(&self, history: &mut Vec<HistoryItem>) -> bool {
        let current = history.starts_with(&self.covered);
        if current {
            history.splice(..self.covered.len(), [self.item()]);
        }
        current
    }
}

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

/// Summarizes the older part of `history` with a turn's hooks and provider,
/// whatever the policy's threshold. `None` means nothing is old enough.
/// Dropping the future cancels it.
pub async fn summarize_history(
    history: &[HistoryItem],
    policy: &Compaction,
    settings: &TurnSettings,
    services: Services<'_>,
) -> Result<Option<Summary>, ModelError> {
    let messages = protocol::history_to_messages(history);
    let tools = services.tools.definitions();
    let cancel = CancellationToken::new();
    let _cancel_on_drop = cancel.clone().drop_guard();
    Summarizer {
        settings,
        turn_id: None,
        client: &services.client,
        tools: &tools,
        hooks: services.hooks,
        events: services.events,
        cancel: &cancel,
        accounting: &Accounting::default(),
    }
    .summarize(
        policy,
        history,
        &messages,
        estimate_prompt_tokens(&settings.system_prompt, &messages, &tools),
        CompactionReason::Manual,
    )
    .await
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
    /// `messages` is `history` as the model sees it.
    pub async fn summarize(
        &self,
        policy: &Compaction,
        history: &[HistoryItem],
        messages: &[Message],
        estimated_tokens: u32,
        reason: CompactionReason,
    ) -> Result<Option<Summary>, ModelError> {
        let window = self.settings.model.config.context_window;
        let Some(end) = policy.plan(reason, history, estimated_tokens, window) else {
            return Ok(None);
        };
        let covered = &history[..end];
        let progress = Progress::start(self.events);
        let hook = self.hooks.on_compact(CompactionContext {
            reason,
            session_id: &self.settings.session_id,
            turn_id: self.turn_id,
            history,
            summarized_history: covered,
            estimated_tokens,
            cancel: self.cancel,
        });
        let first_new = usize::from(starts_with_summary(history));
        let prompt = compact::task(&policy.prompt, &messages[first_new..]);
        let first_kept = covered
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
        });
        let text = match tokio::try_join!(hook, summary) {
            Ok(((), text)) => text,
            Err(error) => {
                progress.fail(&error);
                return Err(error);
            }
        };
        let summary = Summary {
            prefix: policy.prefix.clone(),
            text,
            covered: covered.to_vec(),
        };
        let removed = estimate_message_tokens(&messages[..first_kept]);
        progress.finish(
            estimated_tokens,
            estimated_tokens
                .saturating_sub(removed)
                .saturating_add(item_tokens(&summary.item())),
        );
        Ok(Some(summary))
    }
}

/// Reports how a summary goes. One that is dropped before it ends stopped.
struct Progress<'a> {
    events: Events<'a>,
    end: CompactionState,
}

impl<'a> Progress<'a> {
    fn start(events: Events<'a>) -> Self {
        events(TurnEvent::Compaction {
            state: CompactionState::Started,
        });
        Self {
            events,
            end: CompactionState::Stopped,
        }
    }

    fn finish(mut self, before: u32, after: u32) {
        self.end = CompactionState::Finished {
            before_tokens: Some(before),
            after_tokens: Some(after),
        };
    }

    fn fail(mut self, error: &ModelError) {
        if error.kind != ModelErrorKind::Cancelled {
            self.end = CompactionState::Failed {
                message: Some(error.message.clone()),
            };
        }
    }
}

impl Drop for Progress<'_> {
    fn drop(&mut self) {
        (self.events)(TurnEvent::Compaction {
            state: std::mem::replace(&mut self.end, CompactionState::Stopped),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::Content;

    fn items(sizes: &[u32]) -> Vec<HistoryItem> {
        sizes
            .iter()
            .map(|&tokens| HistoryItem::user(Content::text("a".repeat(tokens as usize * 4))))
            .collect()
    }

    fn policy(limit: u32, keep_tokens: u32) -> Compaction {
        Compaction {
            threshold: Some(Threshold::Tokens(limit)),
            keep_tokens,
            ..Default::default()
        }
    }

    fn plan(policy: &Compaction, history: &[HistoryItem], fixed: u32) -> Option<usize> {
        let tokens = total(&history.iter().map(item_tokens).collect::<Vec<_>>()) + fixed;
        policy.plan(CompactionReason::Threshold, history, tokens, None)
    }

    #[test]
    fn a_summary_keeps_the_recent_items_that_fit() {
        let history = items(&[1000; 10]);
        assert_eq!(plan(&policy(20_000, 3_500), &history, 0), None);
        assert_eq!(plan(&policy(10_000, 3_500), &history, 0), Some(7));
        assert_eq!(plan(&policy(10_000, 0), &history, 0), Some(9));
    }

    #[test]
    fn a_summary_makes_room_even_when_asked_to_keep_too_much() {
        let history = items(&[1000; 10]);
        assert_eq!(plan(&policy(10_000, 50_000), &history, 0), Some(6));
        assert_eq!(plan(&policy(10_000, 50_000), &history, 5_000), Some(8));
        assert_eq!(plan(&policy(10_000, 50_000), &history, 10_000), Some(9));
    }

    #[test]
    fn an_earlier_summary_is_replaced_only_along_with_more_text_than_it_holds() {
        let mut history = items(&[300; 4]);
        history[0] = HistoryItem::Summary {
            prefix: String::new(),
            summary: "a".repeat(700 * 4),
        };
        let policy = policy(16_000, 0);
        assert_eq!(plan(&policy, &history, 15_000), None);
        history.extend(items(&[300]));
        assert_eq!(plan(&policy, &history, 15_000), Some(4));
    }

    #[test]
    fn a_rejected_request_shrinks_without_a_known_limit() {
        let history = items(&[1000; 10]);
        let policy = Compaction {
            keep_tokens: 50_000,
            ..Default::default()
        };
        let plan = |reason| policy.plan(reason, &history, 10_100, None);
        assert_eq!(plan(CompactionReason::Threshold), None);
        assert_eq!(plan(CompactionReason::ContextLimit), Some(5));
        assert_eq!(plan(CompactionReason::Manual), None);
    }

    #[test]
    fn a_summary_applies_to_a_history_that_grew_but_not_to_one_that_changed() {
        let history = items(&[1, 2, 3]);
        let summary = Summary {
            prefix: String::new(),
            text: "short".into(),
            covered: history[..2].to_vec(),
        };
        let mut grown = history.clone();
        grown.extend(items(&[4]));
        assert!(summary.apply(&mut grown));
        assert_eq!(grown[0], summary.item());
        assert_eq!(grown[1..], items(&[3, 4]));

        let once = grown.clone();
        assert!(!summary.apply(&mut grown));
        assert_eq!(grown, once);
    }
}
