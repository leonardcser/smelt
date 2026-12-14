//! What a provider streams during one request: deltas forwarded as events,
//! and the partial answer kept in case the request is cancelled.

use crate::Events;
use protocol::{ReasoningKind, TurnEvent};
use smelt_llm::{
    CompletedReasoningPart, ProviderStreamEvent, ReasoningStreamEvent, ToolCallStreamEvent,
};
use std::collections::HashMap;

#[derive(Default)]
pub(crate) struct ProviderStreamState {
    text: std::sync::Mutex<String>,
    reasoning: std::sync::Mutex<String>,
    reasoning_parts: std::sync::Mutex<ReasoningStreamState>,
}

impl ProviderStreamState {
    pub(crate) fn apply(&self, event: ProviderStreamEvent<'_>, events: Events<'_>) {
        match event {
            ProviderStreamEvent::DraftRejected => {
                self.text.lock().unwrap().clear();
                self.reasoning.lock().unwrap().clear();
                *self.reasoning_parts.lock().unwrap() = ReasoningStreamState::default();
                events(TurnEvent::ResponseDraftRejected);
            }
            ProviderStreamEvent::TextDelta(text) => {
                self.text.lock().unwrap().push_str(text);
                events(TurnEvent::TextDelta {
                    delta: text.to_string(),
                });
            }
            ProviderStreamEvent::Reasoning(event) => {
                self.reasoning_parts
                    .lock()
                    .unwrap()
                    .apply(event, events, &self.reasoning);
            }
            ProviderStreamEvent::ToolCall(tool_event) => match tool_event {
                ToolCallStreamEvent::Started {
                    stream_id,
                    call_id,
                    tool_name,
                } => {
                    events(TurnEvent::ToolCallDraftStarted {
                        stream_id: stream_id.to_string(),
                        call_id: call_id.map(str::to_string),
                        tool_name: tool_name.map(str::to_string),
                        native: false,
                    });
                }
                ToolCallStreamEvent::ArgsDelta {
                    stream_id,
                    call_id,
                    tool_name,
                    delta,
                } => {
                    events(TurnEvent::ToolCallDraftDelta {
                        stream_id: stream_id.to_string(),
                        call_id: call_id.map(str::to_string),
                        tool_name: tool_name.map(str::to_string),
                        delta: delta.to_string(),
                    });
                }
                ToolCallStreamEvent::Finished {
                    stream_id,
                    call_id,
                    tool_name,
                    arguments,
                } => {
                    events(TurnEvent::ToolCallDraftFinished {
                        stream_id: stream_id.to_string(),
                        call_id: call_id.to_string(),
                        tool_name: tool_name.to_string(),
                        arguments: arguments.to_string(),
                    });
                }
            },
        }
    }

    pub(crate) fn finish(
        self,
        events: Events<'_>,
    ) -> (String, String, Vec<CompletedReasoningPart>) {
        let parts = self
            .reasoning_parts
            .into_inner()
            .unwrap_or_default()
            .finish_all(events);
        (
            self.text.into_inner().unwrap_or_default(),
            self.reasoning.into_inner().unwrap_or_default(),
            parts,
        )
    }
}

#[derive(Default)]
struct ReasoningStreamState {
    parts: HashMap<String, ActiveReasoningPart>,
    completed: Vec<CompletedReasoningPart>,
}

struct ActiveReasoningPart {
    item_id: String,
    kind: ReasoningKind,
    source: String,
}

impl ReasoningStreamState {
    fn apply(
        &mut self,
        event: ReasoningStreamEvent<'_>,
        events: Events<'_>,
        partial_reasoning: &std::sync::Mutex<String>,
    ) {
        match event {
            ReasoningStreamEvent::PartStarted {
                item_id,
                part_index,
                kind,
            } => {
                let id = reasoning_part_id(item_id, part_index, kind);
                self.parts
                    .entry(id.clone())
                    .or_insert_with(|| start_reasoning_part(events, id, item_id, kind));
            }
            ReasoningStreamEvent::Delta {
                item_id,
                part_index,
                kind,
                delta,
            } => {
                let id = reasoning_part_id(item_id, part_index, kind);
                let part = self
                    .parts
                    .entry(id.clone())
                    .or_insert_with(|| start_reasoning_part(events, id.clone(), item_id, kind));
                part.source.push_str(delta);
                partial_reasoning.lock().unwrap().push_str(delta);
                let title = (kind == ReasoningKind::Summary)
                    .then(|| streaming_summary_title(&part.source))
                    .flatten();
                events(TurnEvent::ReasoningPartDelta {
                    id,
                    kind,
                    delta: delta.to_string(),
                    title,
                });
            }
            ReasoningStreamEvent::PartFinished {
                item_id,
                part_index,
                kind,
                content,
            } => {
                let id = reasoning_part_id(item_id, part_index, kind);
                let mut part = self
                    .parts
                    .remove(&id)
                    .unwrap_or_else(|| start_reasoning_part(events, id.clone(), item_id, kind));
                if let Some(content) = content {
                    if part.source.is_empty() && !content.is_empty() {
                        partial_reasoning.lock().unwrap().push_str(content);
                        let title = (kind == ReasoningKind::Summary)
                            .then(|| streaming_summary_title(content))
                            .flatten();
                        events(TurnEvent::ReasoningPartDelta {
                            id: id.clone(),
                            kind,
                            delta: content.to_string(),
                            title,
                        });
                    }
                    part.source.clear();
                    part.source.push_str(content);
                }
                self.completed
                    .push(send_reasoning_part_finished(events, id, part));
            }
            ReasoningStreamEvent::ItemFinished { item_id } => {
                self.finish_item(item_id, events);
            }
        }
    }

    fn finish_item(&mut self, item_id: &str, events: Events<'_>) {
        let mut ids: Vec<_> = self
            .parts
            .iter()
            .filter_map(|(id, part)| (part.item_id == item_id).then_some(id.clone()))
            .collect();
        ids.sort();
        for id in ids {
            if let Some(part) = self.parts.remove(&id) {
                self.completed
                    .push(send_reasoning_part_finished(events, id, part));
            }
        }
    }

    fn finish_all(mut self, events: Events<'_>) -> Vec<CompletedReasoningPart> {
        let mut parts: Vec<_> = self.parts.into_iter().collect();
        parts.sort_by(|a, b| a.0.cmp(&b.0));
        for (id, part) in parts {
            self.completed
                .push(send_reasoning_part_finished(events, id, part));
        }
        self.completed
    }
}

fn start_reasoning_part(
    events: Events<'_>,
    id: String,
    item_id: &str,
    kind: ReasoningKind,
) -> ActiveReasoningPart {
    events(TurnEvent::ReasoningPartStarted { id, kind });
    ActiveReasoningPart {
        item_id: item_id.to_string(),
        kind,
        source: String::new(),
    }
}

fn reasoning_part_id(item_id: &str, part_index: u32, kind: ReasoningKind) -> String {
    let item_id = if item_id.is_empty() {
        "reasoning"
    } else {
        item_id
    };
    let kind = match kind {
        ReasoningKind::Summary => "summary",
        ReasoningKind::Raw => "raw",
    };
    format!("{item_id}:{kind}:{part_index}")
}

fn leading_bold_title(source: &str) -> Option<(&str, &str)> {
    let after_open = smelt_text::trim_start_whitespace(source).strip_prefix("**")?;
    let close = after_open.find("**")?;
    let title = smelt_text::trim_whitespace(&after_open[..close]);
    Some((title, &after_open[close + 2..]))
}

fn streaming_summary_title(source: &str) -> Option<String> {
    leading_bold_title(source)
        .filter(|(title, _)| !title.is_empty())
        .map(|(title, _)| title.to_string())
}

/// Whether an incomplete summary heading may still receive more text.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ReasoningSummaryPhase {
    Streaming,
    Finished,
}

pub(crate) fn normalize_reasoning_part(
    kind: ReasoningKind,
    source: &str,
) -> (Option<String>, String) {
    if kind == ReasoningKind::Raw {
        return (None, smelt_text::trim_whitespace(source).to_string());
    }
    normalize_reasoning_summary(source, ReasoningSummaryPhase::Finished)
}

/// Separate summary headings from their body without flashing unfinished headings.
pub fn normalize_reasoning_summary(
    source: &str,
    phase: ReasoningSummaryPhase,
) -> (Option<String>, String) {
    let source = smelt_text::trim_whitespace(source);
    let heading = leading_bold_title(source);
    if phase == ReasoningSummaryPhase::Streaming
        && (source == "*"
            || (source.starts_with("**")
                && heading.is_none_or(|(_, suffix)| suffix.trim().is_empty())))
    {
        return (None, String::new());
    }
    let Some((title, after_title)) = heading.filter(|(title, _)| !title.is_empty()) else {
        return (None, source.to_string());
    };
    if after_title.trim().is_empty() || !after_title.starts_with(char::is_whitespace) {
        return (None, source.to_string());
    }
    let content = after_title
        .lines()
        .filter(|line| line.trim() != "<!-- -->")
        .collect::<Vec<_>>()
        .join("\n");
    (
        Some(title.to_string()),
        smelt_text::trim_whitespace(&content).to_string(),
    )
}

fn send_reasoning_part_finished(
    events: Events<'_>,
    id: String,
    part: ActiveReasoningPart,
) -> CompletedReasoningPart {
    let (title, content) = normalize_reasoning_part(part.kind, &part.source);
    events(TurnEvent::ReasoningPartFinished {
        id,
        kind: part.kind,
        title,
        content,
    });
    CompletedReasoningPart {
        kind: part.kind,
        content: part.source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::Recorder;

    #[test]
    fn completed_only_reasoning_part_emits_its_content_as_a_delta() {
        let rx = Recorder::default();
        let tx = |event| rx.push(event);
        let partial_reasoning = std::sync::Mutex::new(String::new());
        let mut state = ReasoningStreamState::default();

        state.apply(
            ReasoningStreamEvent::PartFinished {
                item_id: "reasoning",
                part_index: 0,
                kind: ReasoningKind::Raw,
                content: Some("complete thought"),
            },
            &tx,
            &partial_reasoning,
        );

        assert!(matches!(
            rx.try_recv(),
            Ok(TurnEvent::ReasoningPartStarted { .. })
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(TurnEvent::ReasoningPartDelta { delta, .. }) if delta == "complete thought"
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(TurnEvent::ReasoningPartFinished { content, .. }) if content == "complete thought"
        ));
        assert_eq!(partial_reasoning.into_inner().unwrap(), "complete thought");
    }

    #[test]
    fn rejected_provider_attempt_discards_completed_reasoning_for_replay() {
        let tx = |_: TurnEvent| {};
        let stream = ProviderStreamState::default();
        for (item_id, content) in [
            ("old", "discarded summary"),
            ("new", "**Safety**\nCheck first."),
        ] {
            stream.apply(
                ProviderStreamEvent::Reasoning(ReasoningStreamEvent::PartFinished {
                    item_id,
                    part_index: 0,
                    kind: ReasoningKind::Summary,
                    content: Some(content),
                }),
                &tx,
            );
            if item_id == "old" {
                stream.apply(ProviderStreamEvent::DraftRejected, &tx);
            }
        }
        let (_, reasoning, parts) = stream.finish(&tx);
        assert_eq!(reasoning, "**Safety**\nCheck first.");
        assert_eq!(
            parts,
            vec![CompletedReasoningPart {
                kind: ReasoningKind::Summary,
                content: "**Safety**\nCheck first.".into(),
            }]
        );
    }

    #[test]
    fn codex_reasoning_item_finishes_before_answer_engine_event() {
        let stream_events = [
            serde_json::json!({
                "type": "response.output_item.added",
                "item": {"type": "reasoning", "id": "rs_1"},
            }),
            serde_json::json!({
                "type": "response.reasoning_summary_part.added",
                "summary_index": 0,
            }),
            serde_json::json!({
                "type": "response.reasoning_summary_text.delta",
                "summary_index": 0,
                "delta": "**Checking accounting**",
            }),
            serde_json::json!({
                "type": "response.output_item.done",
                "item": {
                    "type": "reasoning",
                    "id": "rs_1",
                    "summary": [{
                        "type": "summary_text",
                        "text": "**Checking accounting**",
                    }],
                    "encrypted_content": "enc",
                },
            }),
            serde_json::json!({
                "type": "response.output_text.delta",
                "delta": "Final answer",
            }),
            serde_json::json!({
                "type": "response.completed",
                "response": {"usage": {}},
            }),
        ];
        let rx = Recorder::default();
        let tx = |event| rx.push(event);
        let provider_stream = ProviderStreamState::default();

        let body: String = stream_events
            .iter()
            .map(|event| format!("data: {event}\n\n"))
            .collect();
        let mut parser = smelt_llm::StreamParser::new(smelt_llm::WireApi::OpenAiResponses, 0);
        parser
            .feed(
                body.as_bytes(),
                &smelt_llm::CancellationToken::new(),
                &mut |event| provider_stream.apply(event, &tx),
            )
            .and_then(|()| parser.finish())
            .expect("valid Codex response stream");
        let _ = provider_stream.finish(&tx);

        let mut emitted = Vec::new();
        while let Ok(event) = rx.try_recv() {
            emitted.push(event);
        }
        let finished_index = emitted
            .iter()
            .position(|event| matches!(event, TurnEvent::ReasoningPartFinished { .. }))
            .expect("reasoning completion event");
        let text_index = emitted
            .iter()
            .position(
                |event| matches!(event, TurnEvent::TextDelta { delta } if delta == "Final answer"),
            )
            .expect("answer text event");
        assert!(finished_index < text_index, "events: {emitted:#?}");
        assert_eq!(
            emitted
                .iter()
                .filter(|event| matches!(event, TurnEvent::ReasoningPartFinished { .. }))
                .count(),
            1,
            "events: {emitted:#?}"
        );
    }

    #[test]
    fn reasoning_item_finished_closes_its_open_parts() {
        let rx = Recorder::default();
        let tx = |event| rx.push(event);
        let partial_reasoning = std::sync::Mutex::new(String::new());
        let mut state = ReasoningStreamState::default();

        state.apply(
            ReasoningStreamEvent::Delta {
                item_id: "rs_1",
                part_index: 0,
                kind: ReasoningKind::Summary,
                delta: "**Checking accounting**",
            },
            &tx,
            &partial_reasoning,
        );
        state.apply(
            ReasoningStreamEvent::ItemFinished { item_id: "rs_1" },
            &tx,
            &partial_reasoning,
        );

        assert!(matches!(
            rx.try_recv(),
            Ok(TurnEvent::ReasoningPartStarted { .. })
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(TurnEvent::ReasoningPartDelta { .. })
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(TurnEvent::ReasoningPartFinished { content, .. })
                if content == "**Checking accounting**"
        ));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn reasoning_item_finished_does_not_repeat_a_finished_part() {
        let rx = Recorder::default();
        let tx = |event| rx.push(event);
        let partial_reasoning = std::sync::Mutex::new(String::new());
        let mut state = ReasoningStreamState::default();

        state.apply(
            ReasoningStreamEvent::PartFinished {
                item_id: "rs_1",
                part_index: 0,
                kind: ReasoningKind::Summary,
                content: Some("complete thought"),
            },
            &tx,
            &partial_reasoning,
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(TurnEvent::ReasoningPartStarted { .. })
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(TurnEvent::ReasoningPartDelta { .. })
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(TurnEvent::ReasoningPartFinished { .. })
        ));

        state.apply(
            ReasoningStreamEvent::ItemFinished { item_id: "rs_1" },
            &tx,
            &partial_reasoning,
        );

        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn summary_placeholder_normalizes_to_thinking_title_only() {
        assert_eq!(
            normalize_reasoning_part(
                ReasoningKind::Summary,
                "**Removing unused BlockIndex**\n\n<!-- -->",
            ),
            (Some("Removing unused BlockIndex".into()), String::new())
        );
    }

    #[test]
    fn summary_body_is_kept_separate_from_its_title() {
        assert_eq!(
            normalize_reasoning_part(
                ReasoningKind::Summary,
                "**Checking tests**\n\n<!-- -->\nAll tests passed.",
            ),
            (Some("Checking tests".into()), "All tests passed.".into(),)
        );
    }

    #[test]
    fn summary_prefix_normalization_distinguishes_streaming_and_finished_text() {
        for source in [
            "*",
            "**Unfinished title",
            "**Standalone bold text**",
            "****",
        ] {
            assert_eq!(
                normalize_reasoning_summary(source, ReasoningSummaryPhase::Streaming),
                (None, String::new()),
            );
            assert_eq!(
                normalize_reasoning_summary(source, ReasoningSummaryPhase::Finished),
                (None, source.into()),
            );
        }
        for source in [
            "**Plan**\nBody",
            "**Plan**<!-- -->",
            "**** body",
            "Plain body",
        ] {
            assert_eq!(
                normalize_reasoning_summary(source, ReasoningSummaryPhase::Streaming),
                normalize_reasoning_part(ReasoningKind::Summary, source),
            );
        }
    }

    #[test]
    fn standalone_bold_summary_content_is_not_discarded() {
        assert_eq!(
            normalize_reasoning_part(ReasoningKind::Summary, "**Important conclusion**"),
            (None, "**Important conclusion**".into())
        );
    }
}
