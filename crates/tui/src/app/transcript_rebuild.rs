//! The transcript that shows a session's history, for a session whose store
//! holds no transcript records.

use smelt_core::{Block, KeptHistoryItem, ToolOutput, ToolState, ToolStatus};
use smelt_transcript::content::transcript::Transcript;
use smelt_transcript::transcript_model::BlockHistory;

use protocol::{AssistantStep, Content, HistoryItem};
use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

/// A compaction marker positioned where the checkpoint completed. `kept` is
/// the canonical history range the model still receives verbatim after it.
pub(super) struct CheckpointMarker {
    pub(super) history_index: usize,
    pub(super) kept: std::ops::Range<usize>,
    pub(super) summary: String,
}

pub(super) fn checkpoint_transcript_markers(
    session: &smelt_session::Session,
) -> impl DoubleEndedIterator<Item = CheckpointMarker> + '_ {
    session
        .checkpoint_events
        .iter()
        .map(|event| CheckpointMarker {
            history_index: event.completed_at_history_len,
            kept: event.first_live_index..event.completed_at_history_len,
            summary: event.summary.to_string(),
        })
        .chain(
            session
                .checkpoint
                .iter()
                .filter(|_| session.checkpoint_events.is_empty())
                .map(|checkpoint| CheckpointMarker {
                    history_index: checkpoint.first_live_index,
                    kept: checkpoint.first_live_index..checkpoint.first_live_index,
                    summary: checkpoint.summary.to_string(),
                }),
        )
}

fn checkpoint_markers_by_completion_index(
    session: &smelt_session::Session,
) -> BTreeMap<usize, Vec<CheckpointMarker>> {
    let mut markers = BTreeMap::<usize, Vec<CheckpointMarker>>::new();
    for marker in checkpoint_transcript_markers(session) {
        markers
            .entry(marker.history_index)
            .or_default()
            .push(marker);
    }
    markers
}

fn insert_checkpoint_markers(
    transcript: &mut Transcript,
    markers: &mut BTreeMap<usize, Vec<CheckpointMarker>>,
    history_index: usize,
    mut kept_items: impl FnMut(std::ops::Range<usize>) -> Vec<KeptHistoryItem>,
) {
    let Some(markers) = markers.remove(&history_index) else {
        return;
    };
    for marker in markers {
        let block = Block::Compacted {
            summary: marker.summary,
            kept: kept_items(marker.kept),
        };
        transcript.insert_checkpoint_marker(history_index, block);
    }
}

fn kept_history_slice(history: &[HistoryItem], range: std::ops::Range<usize>) -> &[HistoryItem] {
    let end = range.end.min(history.len());
    &history[range.start.min(end)..end]
}

/// Kept entries in transcript order: user prompts, assistant text, and one
/// row per tool invocation.
pub(super) fn kept_history_items(
    items: &[HistoryItem],
    lua: &smelt_core::lua::LuaRuntime,
) -> Vec<KeptHistoryItem> {
    let mut kept = Vec::new();
    for item in items {
        match item {
            HistoryItem::User {
                content, display, ..
            } => {
                if matches!(
                    protocol::classify_user_history_content(content),
                    protocol::UserHistoryContent::Plain
                ) {
                    kept.push(KeptHistoryItem::User {
                        text: display
                            .clone()
                            .unwrap_or_else(|| content.text_content().into_owned()),
                    });
                }
            }
            HistoryItem::Assistant(turn) => {
                if let Some(content) = &turn.content {
                    kept.push(KeptHistoryItem::Assistant {
                        content: content.text_content().into_owned(),
                    });
                }
                for inv in &turn.invocations {
                    let args: HashMap<String, serde_json::Value> =
                        serde_json::from_str(&inv.arguments).unwrap_or_default();
                    kept.push(KeptHistoryItem::Tool {
                        name: inv.name.clone(),
                        summary: lua.tool_summary(&inv.name, &args),
                        status: invocation_status(inv),
                        presentation: Some(Box::new(
                            smelt_transcript::tool_presentation::ToolPresentation::from_result(
                                args,
                                &inv.result,
                            ),
                        )),
                    });
                }
            }
            HistoryItem::Note(_) | HistoryItem::System { .. } | HistoryItem::Summary { .. } => {}
        }
    }
    kept
}

pub(crate) fn build_transcript_from_session(
    lua: &smelt_core::lua::LuaRuntime,
    session: &smelt_session::Session,
) -> Transcript {
    let mut transcript = Transcript::new();
    append_session_history(&mut transcript, lua, session);
    transcript
}

/// The transcript of an agent's session, opening with the task it was given.
pub(crate) fn build_agent_transcript(
    lua: &smelt_core::lua::LuaRuntime,
    task: &str,
    session: &smelt_session::Session,
) -> Transcript {
    let mut transcript = Transcript::new();
    if !task.is_empty() {
        transcript.push(Block::user_message(
            &Content::text(task),
            None,
            None,
            false,
            None,
        ));
    }
    append_session_history(&mut transcript, lua, session);
    transcript
}

fn append_session_history(
    transcript: &mut Transcript,
    lua: &smelt_core::lua::LuaRuntime,
    session: &smelt_session::Session,
) {
    let _perf = smelt_perf::perf::begin("transcript:build_from_session");
    smelt_perf::perf::record_value(
        "transcript:build_from_session:history_items",
        session.history.len() as u64,
    );
    if session.history.is_empty() {
        return;
    }

    let mut checkpoint_markers = checkpoint_markers_by_completion_index(session);
    for (idx, item) in session.history.iter().enumerate() {
        insert_checkpoint_markers(transcript, &mut checkpoint_markers, idx, |range| {
            kept_history_items(kept_history_slice(&session.history, range), lua)
        });
        push_history_item(transcript, lua, idx, item);
    }
    insert_checkpoint_markers(
        transcript,
        &mut checkpoint_markers,
        session.history.len(),
        |range| kept_history_items(kept_history_slice(&session.history, range), lua),
    );

    smelt_perf::perf::record_value(
        "transcript:build_from_session:blocks",
        transcript.history.window().len() as u64,
    );
}

#[cfg(feature = "transcript-fixture")]
pub(crate) fn project_session_transcript_records(
    session: &smelt_session::Session,
) -> Result<Vec<smelt_store::StoredTranscriptBlock>, smelt_store::StoreError> {
    let lua = crate::lua::LuaRuntime::new();
    build_transcript_from_session(&lua, session)
        .history
        .stored_rows()
}

pub(super) fn record_links_match_history_suffix(
    history: &BlockHistory,
    first_index: usize,
    items: &[HistoryItem],
) -> bool {
    let Some(block_index) = history.first_block_index_for_history_origin_at_or_after(first_index)
    else {
        return true;
    };
    history
        .block_records_from(block_index)
        .into_iter()
        .all(|record| {
            let Some(smelt_core::BlockOrigin::History(history_index)) = record.origin else {
                return true;
            };
            if history_index < first_index {
                return true;
            }
            items.get(history_index - first_index).is_some_and(|item| {
                protocol::transcript_block_kind_matches_history_item(record.block.kind(), item)
            })
        })
}

/// The record index where the checkpoint marker for history item
/// `first_live_index` goes.
pub(super) fn transcript_record_for_checkpoint(
    transcript: &BlockHistory,
    history: &smelt_session::history::SessionHistory,
    first_live_index: usize,
) -> Result<usize, String> {
    let records = transcript.record_count();
    if let Some(index) =
        transcript.first_block_index_for_history_origin_at_or_after(first_live_index)
    {
        return Ok(transcript.record_index_for_order_index(index));
    }
    if first_live_index >= history.len() {
        return Ok(records);
    }
    if history.start() == 0 {
        return Ok(fallback_transcript_block_count(
            &history.items()[..first_live_index],
        ));
    }
    // Advance from the nearest loaded origin across any unoriginated history
    // blocks, reading canonical history on demand.
    if let Some((record, history_index)) =
        transcript
            .window()
            .iter()
            .rev()
            .find_map(|id| match transcript.block_origin(*id) {
                Some(smelt_core::BlockOrigin::History(history_index))
                    if history_index < first_live_index =>
                {
                    Some((transcript.record_index(*id)?, history_index))
                }
                _ => None,
            })
    {
        let history_start = history_index.saturating_add(1);
        let between = history.range(history_start..first_live_index)?;
        if between.len() == first_live_index.saturating_sub(history_start) {
            let intervening_blocks = fallback_transcript_block_count(&between);
            return Ok(record
                .saturating_add(1)
                .saturating_add(intervening_blocks)
                .min(records));
        }
    }
    // A fully unoriginated tail has no forward or backward anchor. Its
    // canonical retained suffix still gives an exact offset from the end.
    let retained = history.range(first_live_index..history.len())?;
    Ok(records.saturating_sub(fallback_transcript_block_count(&retained)))
}

fn fallback_transcript_block_count(history: &[HistoryItem]) -> usize {
    history.iter().map(fallback_history_item_block_count).sum()
}

fn fallback_history_item_block_count(item: &HistoryItem) -> usize {
    match item {
        HistoryItem::User { .. } | HistoryItem::Summary { .. } => 1,
        HistoryItem::Note(note) => usize::from(note.kind() != protocol::HistoryNoteKind::Context),
        HistoryItem::System { .. } => 0,
        HistoryItem::Assistant(turn) => {
            let reasoning_blocks = turn
                .reasoning
                .as_ref()
                .is_some_and(|s| !s.trim().is_empty());
            let content_blocks = turn
                .content
                .as_ref()
                .is_some_and(|c| !c.text_content().trim().is_empty());
            usize::from(reasoning_blocks) + usize::from(content_blocks) + turn.invocations.len()
        }
    }
}

pub(super) fn checkpoint_suffix_blocks_match(prev: &Block, next: &Block) -> bool {
    !matches!(prev, Block::ToolCall { .. }) && prev == next
}

pub(crate) fn history_note_to_block(
    lua: &smelt_core::lua::LuaRuntime,
    note: &protocol::HistoryNote,
) -> Option<Block> {
    match note.kind() {
        protocol::HistoryNoteKind::ModeChange => {
            Some(crate::lua::mode_block(lua, note.mode(), note.text()))
        }
        protocol::HistoryNoteKind::Context => None,
        protocol::HistoryNoteKind::Delivery => delivery_block(note),
        protocol::HistoryNoteKind::Compaction => Some(Block::Compacted {
            summary: note.text().to_string(),
            kept: Vec::new(),
        }),
    }
}

/// The block of `note` when it is a delivery.
pub(crate) fn delivery_block(note: &protocol::HistoryNote) -> Option<Block> {
    (note.kind() == protocol::HistoryNoteKind::Delivery).then(|| Block::Delivery {
        text: note.text().to_string(),
        event: note.delivery_event().cloned().unwrap_or_default(),
        body: note.delivery_body().map(Into::into),
    })
}

/// Appends the blocks that show `item`, the history item at `index`.
pub(super) fn push_history_item(
    transcript: &mut Transcript,
    lua: &smelt_core::lua::LuaRuntime,
    index: usize,
    item: &HistoryItem,
) {
    match item {
        HistoryItem::User { .. } => push_user_block(transcript, lua, index, item),
        HistoryItem::Summary { summary, .. } => push_summary_block(transcript, index, summary),
        HistoryItem::Assistant(turn) => push_assistant_blocks(transcript, lua, index, turn),
        HistoryItem::Note(note) => push_note_block(transcript, lua, index, note),
        HistoryItem::System { .. } => {}
    }
}

fn push_summary_block(transcript: &mut Transcript, index: usize, summary: &str) {
    transcript.push_with_origin(
        Block::Compacted {
            summary: summary.to_owned(),
            kept: Vec::new(),
        },
        smelt_core::BlockOrigin::History(index),
    );
}

fn push_note_block(
    transcript: &mut Transcript,
    lua: &smelt_core::lua::LuaRuntime,
    history_index: usize,
    note: &protocol::HistoryNote,
) {
    let Some(block) = history_note_to_block(lua, note) else {
        return;
    };
    transcript.push_with_origin(block, smelt_core::BlockOrigin::History(history_index));
}

fn push_user_block(
    transcript: &mut Transcript,
    lua: &smelt_core::lua::LuaRuntime,
    history_index: usize,
    item: &HistoryItem,
) {
    if let Some(block) = user_history_block(lua, item) {
        transcript.push_with_origin(block, smelt_core::BlockOrigin::History(history_index));
    }
}

/// The block of a user history item, `None` for other items.
pub(super) fn user_history_block(
    lua: &smelt_core::lua::LuaRuntime,
    item: &HistoryItem,
) -> Option<Block> {
    let HistoryItem::User {
        content,
        display,
        command,
        sent_at_ms,
        image_placement,
    } = item
    else {
        return None;
    };
    Some(match protocol::classify_user_history_content(content) {
        protocol::UserHistoryContent::CompactionSummary { summary } => Block::Compacted {
            summary,
            kept: Vec::new(),
        },
        protocol::UserHistoryContent::ModeChange { text } => {
            crate::lua::mode_block(lua, None, &text)
        }
        protocol::UserHistoryContent::Delivery { text } => Block::Delivery {
            text,
            event: protocol::DeliveryEvent::Notice,
            body: None,
        },
        protocol::UserHistoryContent::Plain => Block::user_message(
            content,
            display.as_deref(),
            image_placement.as_ref(),
            *command,
            *sent_at_ms,
        ),
    })
}

fn invocation_status(inv: &protocol::ToolInvocation) -> ToolStatus {
    if inv.result.is_denied() {
        ToolStatus::Denied
    } else if inv.result.is_error {
        ToolStatus::Err
    } else {
        ToolStatus::Ok
    }
}

fn push_assistant_blocks(
    transcript: &mut Transcript,
    lua: &smelt_core::lua::LuaRuntime,
    history_index: usize,
    turn: &AssistantStep,
) {
    if let Some(ref reasoning) = turn.reasoning {
        if !reasoning.is_empty() {
            transcript.push_with_origin(
                Block::Thinking {
                    title: None,
                    summary_titles: Vec::new(),
                    content: reasoning.clone().into(),
                    kind: protocol::ReasoningKind::Raw,
                },
                smelt_core::BlockOrigin::History(history_index),
            );
        }
    }
    if let Some(ref content) = turn.content {
        transcript.push_with_origin(
            Block::Text {
                content: content.text_content().into_owned().into(),
            },
            smelt_core::BlockOrigin::History(history_index),
        );
    }
    for inv in &turn.invocations {
        let args: HashMap<String, serde_json::Value> =
            serde_json::from_str(&inv.arguments).unwrap_or_default();
        let status = invocation_status(inv);
        let output = ToolOutput::from_display_content(
            inv.result.content.clone(),
            inv.result.is_error,
            inv.result.metadata.clone(),
            inv.result.display_content.clone(),
        );
        let elapsed_ms = inv.elapsed_ms;
        let name = inv.displayed_name();
        let summary = lua.tool_summary(&name, &args);
        transcript.push_tool_call_with_origin(
            Block::ToolCall {
                call_id: inv.call_id.clone(),
                name,
                summary,
                args: args.into(),
            },
            ToolState {
                status,
                elapsed: elapsed_ms.map(Duration::from_millis),
                called_at_ms: inv.called_at_ms,
                elapsed_active: false,
                output: Some(Box::new(output)),
                user_message: inv.result.denial_reason().map(str::to_owned),
                preview_output: None,
                in_background: false,
                background_outcome: None,
            },
            smelt_core::BlockOrigin::History(history_index),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::history::tests::*;
    use crate::app::transcript::LoadedTranscript;

    const SESSION_ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn seed_transcript(
        root: &std::path::Path,
        records: Vec<smelt_store::StoredTranscriptBlock>,
    ) -> crate::app::transcript::TranscriptStoreAddress {
        crate::app::transcript::seed_test_transcript_rows_for(root, SESSION_ID, records)
    }

    #[test]
    fn resumed_mcp_tool_calls_summarize_their_arguments() {
        let lua = crate::lua::LuaRuntime::new();
        let mut session = smelt_session::Session::new(1, std::path::PathBuf::from("/tmp"));
        session.history.push(HistoryItem::Assistant(
            protocol::AssistantStep::with_invocations(
                None,
                None,
                Vec::new(),
                vec![protocol::ToolInvocation {
                    call_id: "call-1".into(),
                    name: "mcp_server_echo".into(),
                    arguments: r#"{"label":"ok"}"#.into(),
                    result: protocol::ToolOutcome::new("done".into(), false, None),
                    elapsed_ms: None,
                    called_at_ms: Some(1_742_573_823_000),
                    provider: None,
                }],
            ),
        ));

        let transcript = build_transcript_from_session(&lua, &session);
        let id = transcript.history.window()[0];
        match transcript.history.block(id) {
            Some(Block::ToolCall { summary, args, .. }) => {
                assert_eq!(args.get("label"), Some(&serde_json::json!("ok")));
                assert_eq!(summary.as_plain_text(), "label ok");
            }
            other => panic!("expected tool call, got {other:?}"),
        }
    }

    #[test]
    fn rebuilt_transcript_shows_native_compaction_where_it_happened() {
        let lua = crate::lua::LuaRuntime::new();
        let mut session = smelt_session::Session::new(1, std::path::PathBuf::from("/tmp"));
        session.history = vec![
            HistoryItem::user(Content::text("before")),
            HistoryItem::note(protocol::HistoryNote::compaction(Some(27_445), Some(1_192))),
            HistoryItem::user(Content::text("after")),
        ];

        let transcript = build_transcript_from_session(&lua, &session);

        let kinds: Vec<_> = transcript
            .history
            .window()
            .iter()
            .filter_map(|id| transcript.history.block_kind(*id))
            .collect();
        assert_eq!(kinds, ["user", "compacted", "user"]);
    }

    #[test]
    fn rebuilt_compaction_marker_labels_the_kept_suffix() {
        let lua = crate::lua::LuaRuntime::new();
        let mut session = smelt_session::Session::new(1, std::path::PathBuf::from("/tmp"));
        session.history = vec![
            HistoryItem::user(Content::text("old request")),
            HistoryItem::Assistant(AssistantStep::terminal(
                Some(Content::text("old reply")),
                None,
                Vec::new(),
            )),
            HistoryItem::user(Content::text("please fix it")),
            HistoryItem::note(protocol::HistoryNote::context("hidden context")),
            HistoryItem::Assistant(AssistantStep::with_invocations(
                None,
                None,
                Vec::new(),
                vec![protocol::ToolInvocation {
                    call_id: "call-1".into(),
                    name: "mcp_server_echo".into(),
                    arguments: r#"{"label":"ok"}"#.into(),
                    result: protocol::ToolOutcome::new("done".into(), false, None),
                    elapsed_ms: None,
                    called_at_ms: None,
                    provider: None,
                }],
            )),
            HistoryItem::Assistant(AssistantStep::terminal(
                Some(Content::text("done")),
                None,
                Vec::new(),
            )),
        ];
        assert!(session.install_context_checkpoint(
            "compaction".into(),
            "summary".into(),
            2,
            None,
            6,
        ));

        let transcript = build_transcript_from_session(&lua, &session);
        let marker = transcript.history.window().last().expect("marker at tail");
        assert_eq!(
            transcript.history.block(*marker),
            Some(&Block::Compacted {
                summary: "summary".into(),
                kept: vec![
                    KeptHistoryItem::User {
                        text: "please fix it".into(),
                    },
                    KeptHistoryItem::Tool {
                        name: "mcp_server_echo".into(),
                        summary: smelt_core::lua::args_summary(&HashMap::from([(
                            "label".to_string(),
                            serde_json::json!("ok"),
                        )])),
                        status: ToolStatus::Ok,
                        presentation: Some(Box::new(
                            smelt_transcript::tool_presentation::ToolPresentation::from_result(
                                HashMap::from([("label".into(), serde_json::json!("ok"))]),
                                &protocol::ToolOutcome::new("done".into(), false, None),
                            )
                        )),
                    },
                    KeptHistoryItem::Assistant {
                        content: "done".into(),
                    },
                ],
            })
        );
    }

    #[test]
    fn rebuilt_blocks_stay_live_until_persisted() {
        let lua = crate::lua::LuaRuntime::new();
        let mut session = smelt_session::Session::new(1, std::path::PathBuf::from("/tmp"));
        session.history = vec![
            HistoryItem::user(Content::text("question")),
            HistoryItem::Assistant(AssistantStep::with_invocations(
                Some(Content::text("answer")),
                Some("reasoning".into()),
                Vec::new(),
                vec![protocol::ToolInvocation {
                    call_id: "call-1".into(),
                    name: "bash".into(),
                    arguments: r#"{"command":"ls"}"#.into(),
                    result: protocol::ToolOutcome::new("done".into(), false, None),
                    elapsed_ms: None,
                    called_at_ms: None,
                    provider: None,
                }],
            )),
        ];

        let transcript = build_transcript_from_session(&lua, &session);

        // These records reach disk only with the next save.
        let history = &transcript.history;
        assert_eq!(history.window().len(), 4);
        assert!(history.window().iter().all(|id| history.is_unsaved(*id)));
    }

    #[test]
    fn context_notes_do_not_render_in_transcript() {
        let lua = crate::lua::LuaRuntime::new();
        let mut session = smelt_session::Session::new(1, std::path::PathBuf::from("/tmp"));
        session
            .history
            .push(HistoryItem::note(protocol::HistoryNote::context(
                "Current working directory: /tmp.",
            )));

        let transcript = build_transcript_from_session(&lua, &session);
        assert!(transcript.history.window().is_empty());
    }

    #[cfg(feature = "transcript-fixture")]
    #[test]
    fn projected_fixture_rows_use_production_rendering_and_origins() {
        let mut session = smelt_session::Session::new(1, std::path::PathBuf::from("/tmp"));
        session.history = vec![
            HistoryItem::system("hidden system"),
            HistoryItem::user(Content::text("visible user")),
            HistoryItem::note(protocol::HistoryNote::context("hidden context")),
            HistoryItem::Assistant(protocol::AssistantStep::with_invocations(
                Some(Content::text("visible assistant")),
                Some("visible reasoning".into()),
                Vec::new(),
                vec![protocol::ToolInvocation {
                    call_id: "call-1".into(),
                    name: "demo_tool".into(),
                    arguments: r#"{"path":"src/main.rs"}"#.into(),
                    result: protocol::ToolOutcome::new(
                        "searchable tool output".into(),
                        false,
                        Some(serde_json::json!({"note": "metadata"})),
                    ),
                    elapsed_ms: Some(42),
                    called_at_ms: Some(1234),
                    provider: None,
                }],
            )),
            HistoryItem::note(protocol::HistoryNote::notice("visible process")),
        ];

        let records = project_session_transcript_records(&session).unwrap();
        assert_eq!(records.len(), 5);
        assert_eq!(
            records
                .iter()
                .map(|record| record.history_idx)
                .collect::<Vec<_>>(),
            vec![Some(1), Some(3), Some(3), Some(3), Some(4)]
        );
        for text in [
            "visible user",
            "visible reasoning",
            "visible assistant",
            "searchable tool output",
            "visible process",
        ] {
            assert!(
                records
                    .iter()
                    .any(|record| record.indexed_text.contains(text)),
                "projected transcript omitted {text:?}"
            );
        }
        let tool = records.iter().find(|record| record.kind == "tool").unwrap();
        assert!(tool.tool_state_json.as_deref().unwrap().contains("1234"));
    }

    #[test]
    fn transcript_links_require_matching_history_projection() {
        let mut transcript = Transcript::new();
        transcript.push_with_origin(
            Block::User {
                text: "submitted command".into(),
                image_labels: vec![],
                command: true,
                sent_at_ms: None,
            },
            smelt_core::BlockOrigin::History(0),
        );
        let user = vec![HistoryItem::user(Content::text("submitted command"))];
        assert!(record_links_match_history_suffix(
            &transcript.history,
            0,
            &user
        ));

        let assistant = vec![HistoryItem::Assistant(protocol::AssistantStep::terminal(
            Some(Content::text("replacement")),
            None,
            Vec::new(),
        ))];
        assert!(!record_links_match_history_suffix(
            &transcript.history,
            0,
            &assistant
        ));
    }

    #[test]
    fn sparse_checkpoint_boundary_counts_back_from_unoriginated_tail() {
        let mut transcript = Transcript::new();
        transcript.push(Block::Text {
            content: "compacted prefix".into(),
        });
        transcript.push(Block::Text {
            content: "retained assistant".into(),
        });
        let dir = tempfile::tempdir().unwrap();
        let sessions = smelt_session::SessionStorage::new(dir.path().into());
        let mut session = smelt_session::Session::new(1, "/tmp".into());
        session.history = vec![
            HistoryItem::Assistant(protocol::AssistantStep::terminal(
                Some(Content::text("compacted prefix")),
                None,
                Vec::new(),
            )),
            HistoryItem::Assistant(protocol::AssistantStep::terminal(
                Some(Content::text("retained assistant")),
                None,
                Vec::new(),
            )),
        ];
        sessions.save(&session).unwrap();
        let history = sessions.load_resume(&session.id, 80, 24).unwrap().history();

        let index = transcript_record_for_checkpoint(&transcript.history, &history, 1).unwrap();

        assert_eq!(index, 1);
    }

    #[test]
    fn display_only_load_reads_bounded_tail_records() {
        let dir = tempfile::tempdir().unwrap();
        let records = (0..200)
            .map(|idx| test_record_record(idx, &format!("block {idx}")))
            .collect::<Vec<_>>();
        let store = seed_transcript(dir.path(), records);

        let loaded = LoadedTranscript::stored_tail(store, 10, 1).expect("tail transcript");
        let record_window = loaded.record_window.expect("record window");
        assert_eq!(record_window.start.get(), 160);
        assert_eq!(record_window.end().get(), 200);
        assert_eq!(record_window.total_count, 200);
        assert!(loaded.transcript.history.window().is_empty());
        assert_eq!(record_window.records.len(), 40);
        assert_eq!(record_window.records[0].block_id.get(), 160);
        assert_eq!(
            record_window.records[0].record.origin,
            Some(smelt_core::BlockOrigin::History(160))
        );
        assert_eq!(record_window.records[39].block_id.get(), 199);
        assert_eq!(
            record_window.records[39].record.origin,
            Some(smelt_core::BlockOrigin::History(199))
        );
    }

    #[test]
    fn display_only_load_counts_non_dense_record_rows() {
        let dir = tempfile::tempdir().unwrap();
        let records = vec![
            test_record_record(70, "visible old tail"),
            test_record_record(235, "visible newest tail"),
        ];
        let store = seed_transcript(dir.path(), records);

        let loaded = LoadedTranscript::stored_tail(store, 80, 12).expect("tail transcript");
        let record_window = loaded.record_window.expect("record window");
        assert_eq!(record_window.start.get(), 0);
        assert_eq!(record_window.end().get(), 2);
        assert_eq!(record_window.total_count, 2);
        assert_eq!(record_window.records[0].block_id.get(), 70);
        assert_eq!(record_window.records[1].block_id.get(), 235);
    }

    fn test_record_record(block_idx: u64, content: &str) -> smelt_store::StoredTranscriptBlock {
        let block = Block::Text {
            content: content.to_string().into(),
        };
        let record = smelt_core::TranscriptBlockRecord {
            content_hash: block.content_hash(),
            block,
            origin: Some(smelt_core::BlockOrigin::History(block_idx as usize)),
            tool_state: None,
            tool_render_revision: 0,
        };
        smelt_transcript::transcript_model::transcript_block_row_with_block_idx(
            block_idx as usize,
            block_idx,
            &record,
        )
        .unwrap()
    }

    #[test]
    fn registered_lua_tool_can_intentionally_use_empty_summary() {
        let lua = crate::lua::LuaRuntime::new();
        lua.lua
            .load(
                r#"
                smelt.tools.register({
                  name = "quiet_tool",
                  description = "",
                  parameters = { type = "object", properties = {} },
                  summary = function(args) return "" end,
                  execute = function(args) return "" end,
                })
                "#,
            )
            .exec()
            .unwrap();
        let mut args = HashMap::new();
        args.insert("label".into(), serde_json::json!("ok"));

        let summary = lua.tool_summary("quiet_tool", &args);
        assert!(summary.is_empty());
    }

    #[test]
    fn rebuilt_transcript_preserves_command_display_and_semantics() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        app.tui
            .conversation
            .replace_history_for_harness(vec![HistoryItem::User {
                content: Content::text("expanded command body"),
                display: Some("/reflect".into()),
                command: true,
                sent_at_ms: None,
                image_placement: None,
            }]);

        app.show_history();

        let history = app.tui.conversation.transcript().history();
        let id = history.window()[0];
        assert!(matches!(
            history.block(id),
            Some(Block::User {
                text,
                command: true,
                ..
            }) if text == "/reflect"
        ));
    }

    #[test]
    fn rebuilt_transcript_shows_delivery_notes_as_delivery_blocks() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        let note = "background process 123 completed successfully";
        app.tui
            .conversation
            .replace_history_for_harness(vec![user(&protocol::delivery_note(
                protocol::DeliveryChannel::Process,
                note,
                "",
            ))]);

        app.show_history();

        let history = app.tui.conversation.transcript().history();
        let id = history.window()[0];
        assert!(matches!(
            history.block(id),
            Some(Block::Delivery { text, .. }) if text == note
        ));
    }

    #[test]
    fn rebuilt_transcript_shows_mode_notes_as_mode_blocks() {
        let mut app = crate::app::test_harness::TestApp::builder().build();
        let note = protocol::mode_change_note("now in write mode");
        app.tui
            .conversation
            .replace_history_for_harness(vec![user(&note)]);

        app.show_history();

        let history = app.tui.conversation.transcript().history();
        let id = history.window()[0];
        assert!(matches!(history.block(id), Some(Block::Mode { .. })));
    }
}
