//! What a session does to its history and transcript.

use super::headless;
use protocol::{HistoryItem, HistoryNote};
use smelt_session::ContextCheckpoint;
use smelt_transcript::content::transcript::Transcript;
use smelt_transcript::transcript_model::Block;

fn user(text: &str) -> HistoryItem {
    HistoryItem::user(protocol::Content::text(text))
}

fn assistant(text: &str) -> HistoryItem {
    HistoryItem::Assistant(protocol::AssistantStep::terminal(
        Some(protocol::Content::text(text)),
        None,
        Vec::new(),
    ))
}

#[test]
fn conversation_cancels_context_updates_that_restore_committed_state() {
    let _runtime = crate::testing::enter_runtime();
    let mut fixture = headless("");
    let session = &mut fixture.session;
    session
        .conversation
        .append_history_item(HistoryItem::note(HistoryNote::named_context(
            "project",
            "committed",
        )));

    session.set_context_note("project".into(), Some("pending".into()));
    assert_eq!(session.conversation.pending.appends().len(), 1);
    session.set_context_note("project".into(), Some("committed".into()));
    assert_eq!(session.conversation.pending.appends().len(), 0);

    session.set_context_note("project".into(), None);
    assert_eq!(session.conversation.pending.appends().len(), 1);
    session.set_context_note("project".into(), Some("committed".into()));
    assert_eq!(session.conversation.pending.appends().len(), 0);
}

#[test]
fn checkpoint_commit_inserts_marker_without_rebuilding_transcript() {
    let _runtime = crate::testing::enter_runtime();
    let mut fixture = headless("");
    let session = &mut fixture.session;
    session.conversation.replace_history(vec![
        user("old"),
        assistant("old reply"),
        user("recent"),
        assistant("recent reply"),
    ]);
    session.rebuild_transcript_from_history();
    let before = session.conversation.records().history().blocks().to_vec();

    let installed =
        session.install_context_checkpoint("compaction".into(), "summary".into(), 2, Some(100));

    assert!(installed);
    assert_eq!(
        session.conversation.session().display_context_tokens(),
        Some(0)
    );
    let usage = session
        .core
        .signals
        .get::<protocol::TokenUsage>("tokens_used")
        .expect("tokens_used reset");
    assert_eq!(usage.context_tokens, Some(0));
    assert_eq!(usage.prompt_tokens, Some(0));
    let history = session.conversation.records().history();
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
    let _runtime = crate::testing::enter_runtime();
    let mut fixture = super::session_with("", smelt_session::SessionPersistence::Persistent);
    let session = &mut fixture.session;
    session.conversation.replace_history(vec![
        user("old"),
        assistant("old reply"),
        user("kept user"),
        assistant("kept reply"),
        user("newest"),
    ]);
    session.conversation.set_checkpoint(Some(ContextCheckpoint {
        kind: "compaction".to_string(),
        summary: "old summary".into(),
        first_live_index: 2,
        created_at_ms: 0,
        tokens_before: None,
        tokens_after_estimate: None,
        ..Default::default()
    }));
    session.rebuild_transcript_from_history();

    let installed =
        session.install_context_checkpoint("compaction".into(), "new summary".into(), 2, Some(100));

    assert!(installed);
    let history = session.conversation.records().history();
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
    assert!(session.conversation.open().has_unflushed_work());
}

#[test]
fn checkpoint_commit_places_marker_without_existing_provenance() {
    let _runtime = crate::testing::enter_runtime();
    let mut fixture = headless("");
    let session = &mut fixture.session;
    session.conversation.replace_history(vec![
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
        session.push_block(block);
    }

    let installed =
        session.install_context_checkpoint("compaction".into(), "summary".into(), 2, Some(100));

    assert!(installed);
    let history = session.conversation.records().history();
    assert!(matches!(
        history.block(history.blocks()[4]),
        Some(Block::Compacted { summary, .. }) if summary == "summary"
    ));
}

#[test]
fn checkpoint_projection_suppresses_duplicate_carried_tail_block() {
    let _runtime = crate::testing::enter_runtime();
    let mut fixture = headless("");
    let session = &mut fixture.session;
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
    session.conversation.records_mut().open(transcript.history);

    let index = session.suppress_duplicate_carried_tail_before(2);

    let history = session.conversation.records().history();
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
    let _runtime = crate::testing::enter_runtime();
    let mut fixture = headless("");
    let session = &mut fixture.session;
    session
        .conversation
        .replace_history(vec![user("restored"), assistant("restored reply")]);
    session.rebuild_transcript_from_history();
    for item in [
        user("live old"),
        assistant("live old reply"),
        user("live recent"),
        assistant("live recent reply"),
    ] {
        session.conversation.append_history_item(item);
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
        session.push_block(block);
    }

    let installed =
        session.install_context_checkpoint("compaction".into(), "summary".into(), 4, Some(100));

    assert!(installed);
    let history = session.conversation.records().history();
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
    let _runtime = crate::testing::enter_runtime();
    let mut fixture = headless("");
    let session = &mut fixture.session;
    session.conversation.replace_history(vec![
        HistoryItem::user(protocol::compaction_summary_content(
            "user-written summary-looking block",
        )),
        assistant("reply"),
        user("recent"),
    ]);
    session.conversation.set_checkpoint(Some(ContextCheckpoint {
        kind: "compaction".to_string(),
        summary: "old summary".into(),
        first_live_index: 2,
        created_at_ms: 0,
        tokens_before: None,
        tokens_after_estimate: None,
        ..Default::default()
    }));
    session.rebuild_transcript_from_history();

    let installed =
        session.install_context_checkpoint("compaction".into(), "new summary".into(), 2, Some(100));

    assert!(installed);
    let history = session.conversation.records().history();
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
fn live_rewind_page_visits_only_indexed_users() {
    let _runtime = crate::testing::enter_runtime();
    let mut fixture = headless("");
    let session = &mut fixture.session;
    let mut history = vec![user(&"α".repeat(4_096))];
    history.extend((0..16_384).map(|_| assistant("tool and assistant history")));
    history.push(user("last user"));
    session.conversation.replace_history(history);
    smelt_perf::perf::clear();
    smelt_perf::perf::set_enabled(true);
    let request = session.rewind_page_request(None);
    assert!(!request.needs_storage());
    let page = request.read().unwrap();
    smelt_perf::perf::set_enabled(false);
    assert_eq!(page.turns.len(), 2);
    assert_eq!(page.turns[1].history_idx, 16_385);
    assert!(page.turns[0].label.len() <= smelt_session::history::REWIND_LABEL_BYTES);
    assert_eq!(
        smelt_perf::perf::snapshot()
            .value("session:navigation:user_rows")
            .total,
        2
    );
}
