//! Active-context estimates anchored to provider usage or a compaction checkpoint.

use protocol::HistoryItem;

pub const HISTORY_DELTA_MAX_ITEMS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrepareContextEstimateSource {
    FullRequestEstimate,
    ProviderSnapshot,
    ProviderSnapshotPlusHistoryDelta,
    CheckpointEstimate,
    CheckpointEstimatePlusHistoryDelta,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrepareContextEstimate {
    pub total_context_tokens: u32,
    pub provider_context_tokens: Option<u32>,
    pub estimated_delta_tokens: u32,
    pub latest_snapshot_history_len: Option<usize>,
    pub current_history_len: usize,
    pub source: PrepareContextEstimateSource,
}

impl PrepareContextEstimate {
    pub fn from_history_delta(
        current_context_tokens: Option<u32>,
        context_tokens_history_len: Option<usize>,
        checkpoint_context_tokens: Option<(u32, Option<usize>)>,
        current_history_len: usize,
        history_delta: &[HistoryItem],
        full_request_estimate: u32,
    ) -> Self {
        let (base, base_history_len, exact_source, delta_source) =
            if let Some(base) = current_context_tokens {
                (
                    base,
                    context_tokens_history_len,
                    PrepareContextEstimateSource::ProviderSnapshot,
                    PrepareContextEstimateSource::ProviderSnapshotPlusHistoryDelta,
                )
            } else if let Some((base, history_len)) = checkpoint_context_tokens {
                (
                    base,
                    history_len,
                    PrepareContextEstimateSource::CheckpointEstimate,
                    PrepareContextEstimateSource::CheckpointEstimatePlusHistoryDelta,
                )
            } else {
                return Self::full_request(full_request_estimate, current_history_len);
            };
        let latest_snapshot_history_len = base_history_len;
        let base_history_len = base_history_len.unwrap_or(current_history_len);
        if base_history_len > current_history_len || history_delta.len() > HISTORY_DELTA_MAX_ITEMS {
            return Self::full_request(full_request_estimate, current_history_len);
        }
        if base_history_len == current_history_len {
            return Self {
                total_context_tokens: base,
                provider_context_tokens: current_context_tokens,
                estimated_delta_tokens: 0,
                latest_snapshot_history_len,
                current_history_len,
                source: exact_source,
            };
        }
        let estimated_delta_tokens =
            crate::session::estimate_message_tokens(&protocol::history_to_messages(history_delta));
        Self {
            total_context_tokens: base.saturating_add(estimated_delta_tokens),
            provider_context_tokens: current_context_tokens,
            estimated_delta_tokens,
            latest_snapshot_history_len,
            current_history_len,
            source: delta_source,
        }
    }

    pub fn full_request(full_request_estimate: u32, current_history_len: usize) -> Self {
        Self {
            total_context_tokens: full_request_estimate,
            provider_context_tokens: None,
            estimated_delta_tokens: full_request_estimate,
            latest_snapshot_history_len: None,
            current_history_len,
            source: PrepareContextEstimateSource::FullRequestEstimate,
        }
    }

    pub fn into_lua_table(self, lua: &mlua::Lua) -> mlua::Result<mlua::Table> {
        let table = lua.create_table()?;
        table.set("source", self.source.as_str())?;
        table.set("total_context_tokens", self.total_context_tokens)?;
        table.set("provider_context_tokens", self.provider_context_tokens)?;
        table.set("estimated_delta_tokens", self.estimated_delta_tokens)?;
        table.set(
            "latest_snapshot_history_len",
            self.latest_snapshot_history_len,
        )?;
        table.set("current_history_len", self.current_history_len)?;
        Ok(table)
    }
}

impl PrepareContextEstimateSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FullRequestEstimate => "full_request_estimate",
            Self::ProviderSnapshot => "provider_snapshot",
            Self::ProviderSnapshotPlusHistoryDelta => "provider_snapshot_plus_history_delta",
            Self::CheckpointEstimate => "checkpoint_estimate",
            Self::CheckpointEstimatePlusHistoryDelta => "checkpoint_estimate_plus_history_delta",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{AssistantStep, Content, ToolInvocation, ToolOutcome};

    impl PrepareContextEstimate {
        fn from_request(
            current_context_tokens: Option<u32>,
            context_tokens_history_len: Option<usize>,
            current_history: &[HistoryItem],
            full_request_estimate: u32,
        ) -> Self {
            let base = context_tokens_history_len.unwrap_or(current_history.len());
            let delta = current_history.get(base..).unwrap_or_default();
            Self::from_history_delta(
                current_context_tokens,
                context_tokens_history_len,
                None,
                current_history.len(),
                delta,
                full_request_estimate,
            )
        }
    }

    #[test]
    fn prepare_context_estimate_uses_full_estimate_without_provider_baseline() {
        let estimate = PrepareContextEstimate::from_request(None, None, &[], 123);

        assert_eq!(estimate.total_context_tokens, 123);
        assert_eq!(
            estimate.source,
            PrepareContextEstimateSource::FullRequestEstimate
        );
    }

    #[test]
    fn prepare_context_estimate_adds_only_history_after_latest_token_snapshot() {
        let history = vec![
            HistoryItem::user(Content::text("old")),
            HistoryItem::assistant(AssistantStep::terminal(
                Some(Content::text("reply")),
                None,
                Vec::new(),
            )),
            HistoryItem::user(Content::text("new prompt")),
        ];
        let estimate = PrepareContextEstimate::from_request(Some(100), Some(2), &history, 10_000);

        assert!(estimate.total_context_tokens > 100);
        assert!(estimate.total_context_tokens < 10_000);
        assert_eq!(estimate.provider_context_tokens, Some(100));
        assert!(estimate.estimated_delta_tokens > 0);
        assert_eq!(
            estimate.source,
            PrepareContextEstimateSource::ProviderSnapshotPlusHistoryDelta
        );
    }

    #[test]
    fn prepare_context_estimate_uses_checkpoint_estimate_until_provider_baseline() {
        let history = [
            HistoryItem::user(Content::text("checkpoint summary")),
            HistoryItem::user(Content::text("live suffix")),
            HistoryItem::assistant(AssistantStep::terminal(
                Some(Content::text("new reply")),
                None,
                Vec::new(),
            )),
        ];
        let history_delta = &history[2..];
        let estimate = PrepareContextEstimate::from_history_delta(
            None,
            None,
            Some((80, Some(2))),
            history.len(),
            history_delta,
            10_000,
        );

        assert!(estimate.total_context_tokens > 80);
        assert!(estimate.total_context_tokens < 10_000);
        assert_eq!(estimate.provider_context_tokens, None);
        assert_eq!(estimate.latest_snapshot_history_len, Some(2));
        assert_eq!(
            estimate.source,
            PrepareContextEstimateSource::CheckpointEstimatePlusHistoryDelta
        );
    }

    #[test]
    fn prepare_context_estimate_marks_an_unchanged_checkpoint() {
        let history = [
            HistoryItem::user(Content::text("checkpoint summary")),
            HistoryItem::user(Content::text("live suffix")),
        ];
        let estimate = PrepareContextEstimate::from_history_delta(
            None,
            None,
            Some((120, Some(history.len()))),
            history.len(),
            &[],
            10_000,
        );

        assert_eq!(estimate.total_context_tokens, 120);
        assert_eq!(estimate.estimated_delta_tokens, 0);
        assert_eq!(estimate.latest_snapshot_history_len, Some(2));
        assert_eq!(
            estimate.source,
            PrepareContextEstimateSource::CheckpointEstimate
        );
    }

    #[test]
    fn prepare_context_estimate_stays_at_baseline_when_snapshot_covers_history() {
        let history = vec![
            HistoryItem::user(Content::text("old")),
            HistoryItem::assistant(AssistantStep::terminal(
                Some(Content::text("reply")),
                None,
                Vec::new(),
            )),
        ];
        let estimate = PrepareContextEstimate::from_request(Some(100), Some(2), &history, 10_000);

        assert_eq!(estimate.total_context_tokens, 100);
        assert_eq!(estimate.estimated_delta_tokens, 0);
        assert_eq!(
            estimate.source,
            PrepareContextEstimateSource::ProviderSnapshot
        );
    }

    #[test]
    fn prepare_context_estimate_does_not_double_count_snapshotted_tool_output() {
        let history = vec![
            HistoryItem::user(Content::text("run tests")),
            HistoryItem::assistant(AssistantStep::with_invocations(
                None,
                None,
                Vec::new(),
                vec![ToolInvocation {
                    call_id: "call-1".into(),
                    name: "bash".into(),
                    arguments: r#"{"cmd":"cargo nextest run"}"#.into(),
                    result: ToolOutcome::new("test output\n".repeat(30_000), false, None),
                    elapsed_ms: None,
                    called_at_ms: None,
                    provider: None,
                }],
            )),
            HistoryItem::assistant(AssistantStep::terminal(
                Some(Content::text("done")),
                None,
                Vec::new(),
            )),
        ];
        let messages = protocol::history_to_messages(&history);
        assert!(matches!(
            messages
                .get(messages.len().saturating_sub(2))
                .map(|m| m.role),
            Some(protocol::Role::Tool)
        ));
        let estimate = PrepareContextEstimate::from_request(
            Some(171_359),
            Some(history.len()),
            &history,
            250_000,
        );

        assert_eq!(estimate.total_context_tokens, 171_359);
        assert_eq!(estimate.estimated_delta_tokens, 0);
        assert_eq!(
            estimate.source,
            PrepareContextEstimateSource::ProviderSnapshot
        );
    }

    #[test]
    fn prepare_context_estimate_adds_delta_when_baseline_predates_tool_output() {
        let history = vec![
            HistoryItem::user(Content::text("run tests")),
            HistoryItem::assistant(AssistantStep::with_invocations(
                None,
                None,
                Vec::new(),
                vec![ToolInvocation {
                    call_id: "call-1".into(),
                    name: "bash".into(),
                    arguments: r#"{"cmd":"cargo nextest run"}"#.into(),
                    result: ToolOutcome::new("test output\n".repeat(30_000), false, None),
                    elapsed_ms: None,
                    called_at_ms: None,
                    provider: None,
                }],
            )),
        ];
        let estimate = PrepareContextEstimate::from_request(
            Some(171_359),
            Some(1), // baseline recorded after user message, before assistant + tool
            &history,
            250_000,
        );

        assert!(estimate.total_context_tokens > 171_359);
        assert_eq!(
            estimate.source,
            PrepareContextEstimateSource::ProviderSnapshotPlusHistoryDelta
        );
    }

    #[test]
    fn prepare_context_estimate_falls_back_to_full_history_len_when_baseline_len_missing() {
        let history = vec![
            HistoryItem::user(Content::text("run command")),
            HistoryItem::assistant(AssistantStep::with_invocations(
                None,
                None,
                Vec::new(),
                vec![ToolInvocation {
                    call_id: "call-1".into(),
                    name: "bash".into(),
                    arguments: r#"{"cmd":"printf hello"}"#.into(),
                    result: ToolOutcome::new("hello\n".repeat(100), false, None),
                    elapsed_ms: None,
                    called_at_ms: None,
                    provider: None,
                }],
            )),
        ];
        // No context_tokens_history_len - defaults to current_history.len(),
        // so the baseline is assumed to cover the full history and no delta
        // is added.
        let estimate = PrepareContextEstimate::from_request(Some(1_000), None, &history, 10_000);

        assert_eq!(estimate.total_context_tokens, 1_000);
        assert_eq!(estimate.estimated_delta_tokens, 0);
        assert_eq!(
            estimate.source,
            PrepareContextEstimateSource::ProviderSnapshot
        );
    }

    #[test]
    fn prepare_context_estimate_uses_full_request_when_baseline_cleared() {
        let history = vec![
            HistoryItem::user(Content::text("hello")),
            HistoryItem::assistant(AssistantStep::terminal(
                Some(Content::text("hi")),
                None,
                Vec::new(),
            )),
        ];
        let estimate = PrepareContextEstimate::from_request(None, None, &history, 10_000);

        assert_eq!(estimate.total_context_tokens, 10_000);
        assert_eq!(estimate.provider_context_tokens, None);
        assert_eq!(
            estimate.source,
            PrepareContextEstimateSource::FullRequestEstimate
        );
    }

    #[test]
    fn prepare_context_estimate_uses_full_request_when_baseline_is_ahead() {
        let history = vec![HistoryItem::user(Content::text("rewound"))];
        let estimate = PrepareContextEstimate::from_request(Some(5_000), Some(4), &history, 900);

        assert_eq!(estimate.total_context_tokens, 900);
        assert_eq!(estimate.provider_context_tokens, None);
        assert_eq!(
            estimate.source,
            PrepareContextEstimateSource::FullRequestEstimate
        );
    }
}
