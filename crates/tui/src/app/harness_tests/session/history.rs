use super::*;
use smelt_session::ContextCheckpoint;
use smelt_transcript::content::transcript::Transcript;

pub(super) fn session_reader(app: &TestApp, session_id: &str) -> smelt_store::SessionReader {
    app.session
        .core
        .sessions
        .reader(session_id)
        .expect("open stored session")
}

pub(super) fn stored_history(reader: &smelt_store::SessionReader) -> Vec<protocol::HistoryItem> {
    let state = reader.state().expect("read session state");
    reader
        .history_range(0, state.head.history_len.get())
        .expect("read canonical history")
}

pub(super) fn stored_transcript(
    reader: &smelt_store::SessionReader,
) -> Vec<smelt_store::StoredTranscriptBlock> {
    let state = reader.state().expect("read session state");
    reader
        .transcript_range(0, state.head.transcript_record_count.get())
        .expect("read canonical transcript")
}

#[test]
fn missing_session_model_key_is_retained_as_pending_selection() {
    let mut app = TestApp::builder().build();
    app.session
        .core
        .config
        .providers
        .push(smelt_core::config::ProviderConfig {
            name: Some("managed".into()),
            provider_type: Some("codex".into()),
            api_base: Some("https://chatgpt.com/backend-api/codex".into()),
            ..Default::default()
        });
    let revision = app.session.core.config.revision;
    app.session.core.config.context_window = Some(128_000);

    app.session.restore_model("managed/future-model");

    assert_eq!(
        app.session
            .core
            .config
            .model_selection
            .requested_key
            .as_deref(),
        Some("managed/future-model")
    );
    assert_eq!(
        app.session.core.config.model_selection.requested_by,
        smelt_core::ModelSelectionSource::Session
    );
    assert!(app.session.core.config.active_model().is_none());
    assert_eq!(app.session.core.config.context_window, None);
    assert_eq!(app.session.core.config.revision, revision.wrapping_add(1));
    assert!(app
        .run_session_lua(
            r#"
            assert(smelt.signal.get("model") == nil)
            local status = smelt.model.status()
            assert(status.requested == "managed/future-model")
            assert(status.availability == "pending")
            local levels = smelt.reasoning.cycle_list()
            assert(#levels == 1)
            assert(levels[1] == "off")
        "#,
        )
        .is_ok());
}

#[test]
fn missing_static_session_model_keeps_the_current_fallback() {
    let mut app = TestApp::builder().build();
    let previous = app.session.core.config.model_selection.clone();
    let revision = app.session.core.config.revision;

    app.session.restore_model("removed/model");

    assert_eq!(app.session.core.config.model_selection, previous);
    assert_eq!(app.session.core.config.revision, revision);
    assert!(app.toast().is_some_and(|notification| {
        notification.scope == "session" && notification.session_id == Some(app.session_id())
    }));
}

pub(super) fn large_saved_session_app(history_len: usize) -> TestApp {
    saved_session_app(history_len, false)
}

/// A saved session whose whole history precedes a compaction checkpoint, so
/// a resume keeps none of it in memory.
pub(super) fn compacted_saved_session_app(history_len: usize) -> TestApp {
    saved_session_app(history_len, true)
}

fn numbered_history(len: usize) -> Vec<HistoryItem> {
    (0..len)
        .map(|idx| {
            if idx.is_multiple_of(2) {
                user(&format!("old user {idx}"))
            } else {
                assistant(&format!("old assistant {idx}"))
            }
        })
        .collect()
}

/// A saved session that this process wrote itself, so its whole history
/// is still in memory.
fn in_memory_session_app(history: Vec<HistoryItem>) -> TestApp {
    let mut app = TestApp::builder().build();
    for item in history {
        app.session_append_history(item);
    }
    app.show_history();
    app.session.save_session_and_flush();
    app
}

fn saved_session_app(history_len: usize, compacted: bool) -> TestApp {
    let mut app = TestApp::builder().build();
    let mut session = app.new_session();
    session.first_user_message = Some("old user 0".into());
    session.history = numbered_history(history_len);
    if compacted {
        session.checkpoint = Some(ContextCheckpoint {
            kind: "compaction".to_string(),
            summary: "summary of old history".into(),
            first_live_index: history_len,
            ..Default::default()
        });
    }

    let target_id = session.id.clone();
    app.load_session(session);
    let close_deadline_notice = app.toast().is_some_and(|notice| {
        notice.summary.contains("deadline") || notice.summary.contains("before session close")
    });
    assert_eq!(
        app.session.conversation.id(),
        target_id,
        "large fixture was not adopted, close_deadline_notice={close_deadline_notice}"
    );
    app
}

pub(super) fn user(text: &str) -> HistoryItem {
    HistoryItem::user(Content::text(text))
}

pub(super) fn assistant(text: &str) -> HistoryItem {
    HistoryItem::Assistant(protocol::AssistantStep::terminal(
        Some(Content::text(text)),
        None,
        Vec::new(),
    ))
}

#[test]
fn session_load_replaces_the_transcript() {
    let mut app = TestApp::builder().build();
    app.session.show_user_message("stale visible block");
    // Keep fixture persistence outside the interactive close deadline.
    app.save_session_and_flush();

    let mut session = app.new_session();
    session.history = vec![user("loaded user"), assistant("loaded assistant")];
    let target_id = session.id.clone();

    app.load_session(session);
    let close_deadline_notice = app.toast().is_some_and(|notice| {
        notice.summary.contains("deadline") || notice.summary.contains("before session close")
    });
    assert_eq!(
        app.session.conversation.id(),
        target_id,
        "session was not adopted, close_deadline_notice={close_deadline_notice}"
    );

    let history = app.tui.transcript.history();
    let visible_text = history
        .blocks()
        .iter()
        .filter_map(|id| match history.block(*id) {
            Some(Block::User { text, .. }) => Some(text.clone()),
            Some(Block::Text { content }) => Some(content.snapshot()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(visible_text, vec!["loaded user", "loaded assistant"]);
}

#[test]
fn saving_replaces_stored_history_of_the_same_length() {
    let mut app = TestApp::builder().build();
    let mut initial = app.new_session();
    initial.history = vec![user("initial user"), assistant("initial assistant")];
    let id = initial.id.clone();
    app.load_session(initial);

    app.session
        .session_truncate_from(0)
        .expect("drop the stored history");
    app.session_append_history(user("replacement user"));
    app.session_append_history(assistant("replacement assistant"));
    app.session.save_session_and_flush();

    let reader = session_reader(&app, &id);
    let history = stored_history(&reader);
    assert_eq!(
        history,
        vec![user("replacement user"), assistant("replacement assistant")]
    );
}

async fn add_background_process(app: &mut TestApp) -> String {
    app.session
        .core
        .jobs
        .spawn_background(
            "sleep 30",
            &smelt_tools::process::ShellSpec::default(),
            &app.tui.core.env.cwd(),
            std::time::Instant::now(),
        )
        .await
        .expect("spawn background job")
}

#[test]
fn display_only_request_append_preserves_persisted_history_prefix() {
    let mut app = TestApp::builder().build();
    let mut session = app.new_session();
    session.first_user_message = Some("old user".into());
    session.history = vec![user("old user"), assistant("old assistant")];

    app.load_session(session);
    let id = app.session_id();

    let source = app.commit_request_history_item(
        user("new user"),
        Some(Block::User {
            text: "new user".into(),
            image_labels: vec![],
            command: false,
            sent_at_ms: None,
        }),
    );

    assert_eq!(source.items.len(), 2, "the context precedes the new item");
    assert_eq!(app.session.conversation.document().history_len(), 3);
    assert!(
        app.toast().is_none(),
        "display-only append should persist without error: {:?}",
        app.toast()
    );

    let reader = session_reader(&app, &id);
    let rows = stored_history(&reader);
    assert_eq!(
        rows,
        vec![
            user("old user"),
            assistant("old assistant"),
            user("new user")
        ]
    );
    let records = stored_transcript(&reader);
    assert!(records.iter().any(|record| record.history_idx == Some(2)));
}

#[test]
fn normal_request_append_preserves_persisted_history_prefix() {
    let mut app = in_memory_session_app(vec![user("old user"), assistant("old assistant")]);
    app.session
        .shutdown_persist()
        .expect("persist and close loaded fixture actor");

    let id = app.session_id();
    let source = app.commit_request_history_item(
        user("new user"),
        Some(Block::User {
            text: "new user".into(),
            image_labels: vec![],
            command: false,
            sent_at_ms: None,
        }),
    );

    assert_eq!(source.items.len(), 2, "the context precedes the new item");
    assert_eq!(app.session.session_history_len(), 3);

    let reader = session_reader(&app, &id);
    let rows = stored_history(&reader);
    assert_eq!(
        rows,
        vec![
            user("old user"),
            assistant("old assistant"),
            user("new user")
        ]
    );
    let records = stored_transcript(&reader);
    assert!(records.iter().any(|record| record.history_idx == Some(2)));
}

#[test]
fn normal_request_append_persists_one_canonical_item() {
    const OLD_HISTORY_LEN: usize = 256;
    let mut app = in_memory_session_app(numbered_history(OLD_HISTORY_LEN));
    let id = app.session_id();

    smelt_perf::perf::clear();
    smelt_perf::perf::set_enabled(true);
    let source = app.commit_request_history_item(
        user("new user"),
        Some(Block::User {
            text: "new user".into(),
            image_labels: vec![],
            command: false,
            sent_at_ms: None,
        }),
    );
    smelt_perf::perf::set_enabled(false);

    assert_eq!(
        source.items.len(),
        OLD_HISTORY_LEN,
        "the context precedes the new item"
    );
    assert_eq!(app.session.session_history_len(), OLD_HISTORY_LEN + 1);
    assert_no_full_session_reads(&smelt_perf::perf::snapshot());

    let reader = session_reader(&app, &id);
    let after = reader.state().expect("read appended canonical session");
    assert_eq!(after.head.history_len.get(), OLD_HISTORY_LEN as u64 + 1);
    assert_eq!(
        reader
            .history_range(OLD_HISTORY_LEN as u64, OLD_HISTORY_LEN as u64 + 1)
            .expect("read persisted history tail"),
        vec![user("new user")]
    );
    let records = stored_transcript(&reader);
    assert_eq!(records.len(), OLD_HISTORY_LEN + 1);
    assert_eq!(
        records.last().and_then(|row| row.history_idx),
        Some(OLD_HISTORY_LEN as u64)
    );
}

#[test]
fn session_info_counts_materialized_history_without_scanning_or_building_messages() {
    let mut app = TestApp::builder().with_ephemeral(true).build();
    for _ in 0..64 {
        app.session_append_history(user("user"));
        app.session_append_history(assistant("assistant"));
    }
    assert!(!app.session.conversation.document().is_stored());
    smelt_perf::perf::clear();
    smelt_perf::perf::set_enabled(true);
    let counts: (usize, usize) = app
        .session
        .eval_lua("local info = smelt.session.info(); return info.turn_count, info.message_count")
        .unwrap();
    smelt_perf::perf::set_enabled(false);
    assert_eq!(counts, (64, 128));
    let snapshot = smelt_perf::perf::snapshot();
    assert_eq!(snapshot.value("session:history:scanned_items").count, 0);
    app.session_append_history(user("new user"));
    assert_eq!(
        app.session
            .eval_lua::<usize>("return smelt.session.info().turn_count")
            .unwrap(),
        65
    );
    app.session.session_truncate_from(100).unwrap();
    let counts: (usize, usize) = app
        .session
        .eval_lua("local info = smelt.session.info(); return info.turn_count, info.message_count")
        .unwrap();
    assert_eq!(counts, (50, 100));
}

#[test]
fn checkpoint_uses_store_history_coordinates() {
    let mut app = large_saved_session_app(32);
    let id = app.session_id();
    app.resume_session(&id);
    assert!(app.session.conversation.document().is_stored());
    assert!(app
        .session
        .conversation
        .document()
        .history()
        .items()
        .is_empty());

    let installed = app.session.install_context_checkpoint(
        "compaction".into(),
        "store summary".into(),
        4,
        Some(100),
    );

    assert!(installed);
    assert_eq!(
        app.session.conversation.document().history().items().len(),
        0
    );
    let checkpoint = app
        .session
        .conversation
        .session()
        .checkpoint
        .as_ref()
        .unwrap();
    assert_eq!(checkpoint.first_live_index, 4);
    let source = app.session.model_history_source().unwrap();
    assert_eq!(
        source.coordinates,
        protocol::ModelHistoryCoordinates::projected(1, 4)
    );
    assert_eq!(source.items.len(), 1 + 32 - 4);
    assert!(app.session.conversation.open().has_unflushed_work());
}

#[test]
fn clear_command_detaches_resumed_canonical_history_before_next_message() {
    const OLD_HISTORY_LEN: usize = 504;
    let mut app = large_saved_session_app(OLD_HISTORY_LEN);
    let old_id = app.session_id();
    assert!(app.resume_session(&old_id));
    assert!(app.session.conversation.document().is_stored());
    assert_eq!(app.session_message_count(), OLD_HISTORY_LEN);

    app.type_text("/clear");
    app.press(crossterm::event::KeyCode::Enter);

    assert_ne!(app.session.conversation.id(), old_id);
    assert!(!app.session.conversation.document().is_stored());
    assert_eq!(app.session_message_count(), 0);

    app.type_text("fresh user");
    let submitted = user("fresh user")
        .with_sent_at_ms(protocol::clock::unix_time_ms(app.tui.core.clock.as_ref()));
    app.press(crossterm::event::KeyCode::Enter);
    app.wait_for_turn_dispatch();

    let turn_id = app.current_turn_id().expect("fresh turn is active");
    let submitted_history_idx = app.session_message_count() - 1;
    let flush = app.flush_persist();
    assert!(matches!(
        flush,
        smelt_session::writer::PersistenceFlushOutcome::Durable
    ));

    let history = app
        .session
        .session_history_range(0..app.session_message_count())
        .unwrap();
    assert_eq!(
        history
            .iter()
            .filter(|item| matches!(item, HistoryItem::User { .. }))
            .cloned()
            .collect::<Vec<_>>(),
        vec![submitted.clone()]
    );
    assert!(!history
        .iter()
        .any(|item| matches!(item, HistoryItem::Assistant(_))));

    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        protocol::TurnEvent::TurnComplete {
            turn_id,
            history: Some(protocol::HistoryDelta::new(
                submitted_history_idx,
                vec![submitted.clone()],
            )),
            meta: None,
        },
    )));

    assert!(app.toast().is_none());
    assert_eq!(
        app.session
            .session_history_range(submitted_history_idx..submitted_history_idx + 1)
            .unwrap(),
        vec![submitted.clone()]
    );
}

#[test]
fn save_after_resume_persists_one_canonical_item() {
    const OLD_HISTORY_LEN: usize = 256;
    let mut app = large_saved_session_app(OLD_HISTORY_LEN);
    let id = app.session_id();
    app.resume_session(&id);
    assert!(app.session.conversation.document().is_stored());
    assert!(app
        .session
        .conversation
        .document()
        .history()
        .items()
        .is_empty());

    smelt_perf::perf::clear();
    smelt_perf::perf::set_enabled(true);
    app.session
        .append_engine_history_items(OLD_HISTORY_LEN, vec![assistant("new assistant")]);
    app.save_session();
    app.flush_persist();
    smelt_perf::perf::set_enabled(false);

    assert_eq!(app.session_message_count(), OLD_HISTORY_LEN + 1);
    assert!(app
        .session
        .conversation
        .document()
        .history()
        .items()
        .is_empty());
    assert_no_full_session_reads(&smelt_perf::perf::snapshot());

    let reader = session_reader(&app, &id);
    let after = reader.state().expect("read appended canonical session");
    assert_eq!(after.head.history_len.get(), OLD_HISTORY_LEN as u64 + 1);
    let tail = reader
        .history_range(OLD_HISTORY_LEN as u64, OLD_HISTORY_LEN as u64 + 1)
        .expect("read persisted tail");
    assert_eq!(tail, vec![assistant("new assistant")]);
}

#[test]
fn normal_preview_and_open_use_only_bounded_store_reads() {
    let mut app = large_saved_session_app(256);
    let id = app.session_id();

    smelt_perf::perf::clear();
    smelt_perf::perf::set_enabled(true);
    app.tui
        .lua
        .lua
        .globals()
        .set("session_id", id.clone())
        .expect("set session id");
    app.run_lua_result(
        r#"
                preview_win = smelt.win.new(smelt.buf.new({}))
                smelt.sessions.render_preview(
                    session_id,
                    { win = preview_win, width = 80, height = 12 }
                )
                "#,
    )
    .expect("request session preview");
    app.render_silent();
    app.run_lua_result(
        r#"
                local out = smelt.sessions.render_preview(
                    session_id,
                    { win = preview_win, width = 80, height = 12 }
                )
                assert(out ~= nil and out.total_rows > 0)
                "#,
    )
    .expect("render session preview");
    app.resume_session(&id);
    smelt_perf::perf::set_enabled(false);

    assert_no_full_session_reads(&smelt_perf::perf::snapshot());
}

#[test]
fn history_updated_save_persists_one_canonical_item() {
    const OLD_HISTORY_LEN: usize = 256;
    let mut app = large_saved_session_app(OLD_HISTORY_LEN);
    let id = app.session_id();
    smelt_perf::perf::clear();
    smelt_perf::perf::set_enabled(true);
    app.session
        .set_history_from(OLD_HISTORY_LEN, vec![assistant("new assistant")]);
    app.save_session();
    app.flush_persist();
    smelt_perf::perf::set_enabled(false);

    assert_eq!(app.session.session_history_len(), OLD_HISTORY_LEN + 1);
    assert_no_full_session_reads(&smelt_perf::perf::snapshot());

    let reader = session_reader(&app, &id);
    let after = reader.state().expect("read appended canonical session");
    assert_eq!(after.head.history_len.get(), OLD_HISTORY_LEN as u64 + 1);
    assert_eq!(
        reader
            .history_range(OLD_HISTORY_LEN as u64, OLD_HISTORY_LEN as u64 + 1)
            .expect("read persisted history tail"),
        vec![assistant("new assistant")]
    );
}

#[test]
fn no_op_save_leaves_the_store_unchanged() {
    let mut app = large_saved_session_app(256);
    let id = app.session_id();
    let before = session_reader(&app, &id)
        .state()
        .expect("read canonical session before no-op save");

    smelt_perf::perf::clear();
    smelt_perf::perf::set_enabled(true);
    app.save_session();
    app.flush_persist();
    smelt_perf::perf::set_enabled(false);

    let skipped = smelt_perf::perf::snapshot()
        .value("session:save:skipped_unchanged")
        .max;
    assert_eq!(
        skipped, 1,
        "no-op save did not take the unchanged fast path"
    );
    assert_no_full_session_reads(&smelt_perf::perf::snapshot());
    let after = session_reader(&app, &id)
        .state()
        .expect("read canonical session after no-op save");
    assert_eq!(after.head, before.head);
    assert_eq!(after.metadata, before.metadata);
}

#[test]
fn normal_request_append_persists_touched_metadata_suffix() {
    let mut app = TestApp::builder().build();
    let id = app.session_id();
    app.session.commit_request_history_item(
        user("new user"),
        Some(Block::User {
            text: "new user".into(),
            image_labels: vec![],
            command: false,
            sent_at_ms: None,
        }),
    );

    let reader = session_reader(&app, &id);
    let snapshot = reader.state().expect("read canonical session");
    assert_eq!(stored_history(&reader), vec![user("new user")]);
    assert_eq!(snapshot.metadata_snapshots.len(), 1);
    assert_eq!(snapshot.metadata_snapshots[0].0, 1);
    assert_eq!(
        snapshot.metadata_snapshots[0].1.get("first_user_message"),
        Some(&serde_json::Value::String("new user".into()))
    );
}

#[test]
fn compaction_preview_rewrites_and_clears_one_block() {
    let mut app = TestApp::builder().build();

    app.session
        .conversation
        .update_compaction_preview("one".into());
    app.clock.advance(crate::app::stream_reveal::MAX_SPREAD);
    app.render_to_frame();
    let id = app.compaction_preview_id().expect("preview id");
    assert!(matches!(
        app.session.conversation.records().history().block(id),
        Some(Block::CompactionPreview { summary }) if summary == "one"
    ));

    app.session
        .conversation
        .update_compaction_preview("one\ntwo".into());
    app.clock.advance(crate::app::stream_reveal::MAX_SPREAD);
    app.render_to_frame();
    assert_eq!(app.compaction_preview_id(), Some(id));
    assert!(matches!(
        app.session.conversation.records().history().block(id),
        Some(Block::CompactionPreview { summary }) if summary == "one\ntwo"
    ));

    app.session.conversation.clear_compaction_preview();
    assert!(app.compaction_preview_id().is_none());
    assert!(app
        .session
        .conversation
        .records()
        .history()
        .block(id)
        .is_none());
}

#[test]
fn resumed_mode_removal_executes_the_shared_append_plan() {
    let mut app = TestApp::builder().build();
    app.session.conversation.replace_history(vec![
        HistoryItem::note(protocol::HistoryNote::mode_change_for_transition(
            "read",
            "plan",
            "plan mode",
        )),
        user("planned request"),
        HistoryItem::note(protocol::HistoryNote::mode_change_for_transition(
            "read",
            "yolo",
            "yolo mode",
        )),
    ]);
    app.show_history();
    app.session.save_session_and_flush();
    let session_id = app.session_id();
    app.resume_session(&session_id);
    assert!(app.session.conversation.document().is_stored());

    let result =
        app.session
            .apply_history_append_to_history(&protocol::HistoryAppend::mode_change(
                HistoryItem::note(protocol::HistoryNote::mode_change_for_transition(
                    "read",
                    "plan",
                    "plan mode",
                )),
                protocol::AgentMode::read(),
            ));

    assert_eq!(result, protocol::HistoryAppendResult::RemovedLast);
    assert_eq!(app.session_message_count(), 2);
    assert!(matches!(
        app.session.session_history_range(1..2).unwrap().as_slice(),
        [HistoryItem::User { .. }]
    ));
}

#[test]
fn checkpoint_commit_inserts_marker_without_rebuilding_transcript() {
    let mut app = TestApp::builder().build();
    app.session.conversation.replace_history(vec![
        user("old"),
        assistant("old reply"),
        user("recent"),
        assistant("recent reply"),
    ]);
    app.show_history();
    let before = app
        .session
        .conversation
        .records()
        .history()
        .blocks()
        .to_vec();

    let installed =
        app.session
            .install_context_checkpoint("compaction".into(), "summary".into(), 2, Some(100));

    assert!(installed);
    assert_eq!(
        app.session.conversation.session().display_context_tokens(),
        Some(0)
    );
    let usage = app
        .session
        .core
        .signals
        .get::<protocol::TokenUsage>("tokens_used")
        .expect("tokens_used reset");
    assert_eq!(usage.context_tokens, Some(0));
    assert_eq!(usage.prompt_tokens, Some(0));
    let history = app.session.conversation.records().history();
    assert_eq!(history.blocks().len(), before.len() + 1);
    assert_eq!(history.blocks()[0], before[0]);
    assert_eq!(history.blocks()[1], before[1]);
    assert_eq!(history.blocks()[2], before[2]);
    assert_eq!(history.blocks()[3], before[3]);
    assert!(matches!(
        history.block(history.blocks()[4]),
        Some(Block::Compacted { summary, .. }) if summary == "summary"
    ));
}

#[test]
fn checkpoint_commit_preserves_existing_marker_at_historical_boundary() {
    let mut app = TestApp::builder().build();
    app.session.conversation.replace_history(vec![
        user("old"),
        assistant("old reply"),
        user("kept user"),
        assistant("kept reply"),
        user("newest"),
    ]);
    app.session
        .conversation
        .set_checkpoint(Some(ContextCheckpoint {
            kind: "compaction".to_string(),
            summary: "old summary".into(),
            first_live_index: 2,
            created_at_ms: 0,
            tokens_before: None,
            tokens_after_estimate: None,
            ..Default::default()
        }));
    app.show_history();

    let installed = app.session.install_context_checkpoint(
        "compaction".into(),
        "new summary".into(),
        2,
        Some(100),
    );

    assert!(installed);
    let history = app.session.conversation.records().history();
    let markers: Vec<_> = history
        .blocks()
        .iter()
        .enumerate()
        .filter_map(|(idx, id)| match history.block(*id) {
            Some(Block::Compacted { summary, .. }) => Some((idx, summary.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(markers, vec![(2, "old summary"), (6, "new summary")]);
    assert!(app.session.conversation.open().has_unflushed_work());
}

#[test]
fn checkpoint_commit_places_marker_without_existing_provenance() {
    let mut app = TestApp::builder().build();
    app.session.conversation.replace_history(vec![
        user("old"),
        assistant("old reply"),
        user("recent"),
        assistant("recent reply"),
    ]);
    for block in [
        Block::User {
            text: "old".into(),
            image_labels: vec![],
            command: false,
            sent_at_ms: None,
        },
        Block::Text {
            content: "old reply".into(),
        },
        Block::User {
            text: "recent".into(),
            image_labels: vec![],
            command: false,
            sent_at_ms: None,
        },
        Block::Text {
            content: "recent reply".into(),
        },
    ] {
        app.session.push_block(block);
    }

    let installed =
        app.session
            .install_context_checkpoint("compaction".into(), "summary".into(), 2, Some(100));

    assert!(installed);
    let history = app.session.conversation.records().history();
    assert!(matches!(
        history.block(history.blocks()[4]),
        Some(Block::Compacted { summary, .. }) if summary == "summary"
    ));
}

#[test]
fn checkpoint_projection_suppresses_duplicate_carried_tail_block() {
    let mut app = TestApp::builder().build();
    let mut transcript = Transcript::new();
    transcript.push(Block::Text {
        content: "old".into(),
    });
    transcript.push(Block::Text {
        content: "recent".into(),
    });
    transcript.push_with_origin(
        Block::Text {
            content: "recent".into(),
        },
        smelt_core::BlockOrigin::History(1),
    );
    app.session
        .conversation
        .records_mut()
        .open(transcript.history);

    let index = app.session.drop_carried_duplicate_before(2);

    let history = app.session.conversation.records().history();
    assert_eq!(index, 1);
    assert_eq!(history.blocks().len(), 2);
    assert!(
        matches!(history.block(history.blocks()[0]), Some(Block::Text { content }) if content == "old")
    );
    assert!(
        matches!(history.block(history.blocks()[1]), Some(Block::Text { content }) if content == "recent")
    );
}

#[test]
fn checkpoint_commit_places_completion_after_unoriginated_tail() {
    let mut app = TestApp::builder().build();
    app.session
        .conversation
        .replace_history(vec![user("restored"), assistant("restored reply")]);
    app.show_history();
    for item in [
        user("live old"),
        assistant("live old reply"),
        user("live recent"),
        assistant("live recent reply"),
    ] {
        app.session.conversation.append_history_item(item);
    }
    for block in [
        Block::User {
            text: "live old".into(),
            image_labels: vec![],
            command: false,
            sent_at_ms: None,
        },
        Block::Text {
            content: "live old reply".into(),
        },
        Block::User {
            text: "live recent".into(),
            image_labels: vec![],
            command: false,
            sent_at_ms: None,
        },
        Block::Text {
            content: "live recent reply".into(),
        },
    ] {
        app.session.push_block(block);
    }

    let installed =
        app.session
            .install_context_checkpoint("compaction".into(), "summary".into(), 4, Some(100));

    assert!(installed);
    let history = app.session.conversation.records().history();
    assert!(matches!(
        history.block(history.blocks()[5]),
        Some(Block::Text { content }) if content == "live recent reply"
    ));
    assert!(matches!(
        history.block(history.blocks()[6]),
        Some(Block::Compacted { summary, .. }) if summary == "summary"
    ));
}

#[test]
fn checkpoint_commit_keeps_historical_and_user_compacted_blocks() {
    let mut app = TestApp::builder().build();
    app.session.conversation.replace_history(vec![
        HistoryItem::user(protocol::compaction_summary_content(
            "user-written summary-looking block",
        )),
        assistant("reply"),
        user("recent"),
    ]);
    app.session
        .conversation
        .set_checkpoint(Some(ContextCheckpoint {
            kind: "compaction".to_string(),
            summary: "old summary".into(),
            first_live_index: 2,
            created_at_ms: 0,
            tokens_before: None,
            tokens_after_estimate: None,
            ..Default::default()
        }));
    app.show_history();

    let installed = app.session.install_context_checkpoint(
        "compaction".into(),
        "new summary".into(),
        2,
        Some(100),
    );

    assert!(installed);
    let history = app.session.conversation.records().history();
    let summaries: Vec<_> = history
        .blocks()
        .iter()
        .filter_map(|id| match history.block(*id) {
            Some(Block::Compacted { summary, .. }) => Some(summary.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        summaries,
        vec![
            "user-written summary-looking block",
            "old summary",
            "new summary",
        ]
    );
}

#[test]
fn ephemeral_session_save_does_not_create_persistent_session_dir() {
    let mut app = TestApp::builder().with_ephemeral(true).build();
    let persistent_dir = app
        .session
        .core
        .sessions
        .artifact_dir_for(app.session.conversation.session());
    let temp_dir = app.session.conversation.open().artifact_dir();
    app.session_append_history(user("temporary"));

    app.save_session();
    app.flush_persist();

    assert!(app.session.conversation.open().is_ephemeral());
    assert!(temp_dir.exists());
    assert!(!persistent_dir.exists());
    assert_eq!(app.session.resume_argv(), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reset_session_stops_background_processes() {
    let mut app = TestApp::builder().build();
    add_background_process(&mut app).await;
    assert_eq!(app.session.core.jobs.running_count(), 1);

    app.reset_session();

    assert_eq!(app.session.core.jobs.running_count(), 0);
    assert!(app.session.core.jobs.list().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn load_session_stops_background_processes() {
    let mut app = TestApp::builder().build();
    add_background_process(&mut app).await;
    assert_eq!(app.session.core.jobs.running_count(), 1);

    let loaded = smelt_session::Session::new(99, std::path::PathBuf::from("/tmp/loaded"));
    app.load_session(loaded);

    assert_eq!(app.session.core.jobs.running_count(), 0);
    assert!(app.session.core.jobs.list().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fork_session_stops_background_processes() {
    let mut app = TestApp::builder().build();
    app.session
        .conversation
        .replace_history(vec![user("hello")]);
    add_background_process(&mut app).await;
    assert_eq!(app.session.core.jobs.running_count(), 1);

    app.fork_session();

    assert_eq!(app.session.core.jobs.running_count(), 0);
    assert!(app.session.core.jobs.list().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fork_session_cancels_session_bound_lua_tasks() {
    let mut app = TestApp::builder().build();
    app.session
        .conversation
        .replace_history(vec![user("hello")]);
    app.run_session_lua(
        r#"
            _G.__fork_task_completed__ = false
            smelt.spawn(function()
                smelt.sleep(10000)
                _G.__fork_task_completed__ = true
            end)
            "#,
    )
    .expect("start session-bound Lua task");

    app.fork_session();

    let now = app.tui.core.clock.instant_now() + std::time::Duration::from_secs(20);
    let lua = app.tui.lua.execution();
    let outputs = crate::lua::scope_app(&mut app.tui, || lua.drive_tasks(now));
    assert!(outputs.is_empty(), "cancelled task produced output");
    let completed: bool = app
        .session
        .eval_lua("return _G.__fork_task_completed__")
        .expect("read cancelled task state");
    assert!(!completed, "pre-fork Lua task crossed the session boundary");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quit_cleanup_stops_background_processes() {
    let mut app = TestApp::builder().build();
    add_background_process(&mut app).await;
    assert_eq!(app.session.core.jobs.running_count(), 1);

    app.session.stop_shell_jobs();

    assert_eq!(app.session.core.jobs.running_count(), 0);
    assert!(app.session.core.jobs.list().is_empty());
}

#[test]
fn rebuilt_transcript_preserves_command_display_and_semantics() {
    let mut app = TestApp::builder().build();
    app.session
        .conversation
        .replace_history(vec![HistoryItem::User {
            content: Content::text("expanded command body"),
            display: Some("/reflect".into()),
            command: true,
            sent_at_ms: None,
            image_placement: None,
        }]);

    app.show_history();

    let history = app.tui.transcript.history();
    let id = history.blocks()[0];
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
    let mut app = TestApp::builder().build();
    let note = "background process 123 completed successfully";
    app.session
        .conversation
        .replace_history(vec![user(&protocol::delivery_note(
            protocol::DeliveryChannel::Process,
            note,
            "",
        ))]);

    app.show_history();

    let history = app.tui.transcript.history();
    let id = history.blocks()[0];
    assert!(matches!(
        history.block(id),
        Some(Block::Delivery { text, .. }) if text == note
    ));
}

#[test]
fn rebuilt_transcript_shows_mode_notes_as_mode_blocks() {
    let mut app = TestApp::builder().build();
    let note = protocol::mode_change_note("now in write mode");
    app.session.conversation.replace_history(vec![user(&note)]);

    app.show_history();

    let history = app.tui.transcript.history();
    let id = history.blocks()[0];
    assert!(matches!(history.block(id), Some(Block::Mode { .. })));
}
