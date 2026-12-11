use super::*;
use protocol::TurnEvent;

#[test]
fn lua_context_note_updates_named_history_notes_independently() {
    let mut app = TestApp::builder().build();
    app.session_append_history(protocol::HistoryItem::User {
        content: protocol::Content::text("hello"),
        display: None,
        command: false,
        sent_at_ms: None,
        image_placement: None,
    });

    assert!(app.run_lua(
        r#"
            smelt.session.context_note("goal", "first goal")
            smelt.session.context_note("cwd", "custom cwd")
            smelt.session.context_note("goal", "second goal")
        "#,
    ));

    let history = &app.session_snapshot().history;
    assert!(history.iter().any(|item| matches!(
        item,
        protocol::HistoryItem::Note(note)
            if note.context_name() == Some("goal") && note.text() == "second goal"
    )));
    assert!(history.iter().any(|item| matches!(
        item,
        protocol::HistoryItem::Note(note)
            if note.context_name() == Some("cwd") && note.text() == "custom cwd"
    )));
    assert_eq!(
        history
            .iter()
            .filter_map(protocol::HistoryItem::as_note)
            .filter(|note| note.kind() == protocol::HistoryNoteKind::Context)
            .count(),
        3
    );
    assert_eq!(
        history
            .iter()
            .filter_map(protocol::HistoryItem::as_note)
            .filter(|note| note.context_name() == Some("goal"))
            .map(protocol::HistoryNote::text)
            .collect::<Vec<_>>(),
        vec!["first goal", "second goal"]
    );

    assert!(app.run_lua(r#"smelt.session.context_note("goal", nil)"#));
    let history = &app.session_snapshot().history;
    assert!(history
        .iter()
        .filter_map(protocol::HistoryItem::as_note)
        .rfind(|note| note.context_name() == Some("goal"))
        .is_some_and(|note| note.text().is_empty()));
    assert!(history.iter().any(|item| matches!(
        item,
        protocol::HistoryItem::Note(note)
            if note.context_name() == Some("cwd") && note.text() == "custom cwd"
    )));
}

#[test]
fn lua_session_status_context_tokens_stay_visible_while_turn_history_is_ahead_of_baseline() {
    let mut app = TestApp::builder().build();

    assert!(app.run_lua("assert(smelt.session.status().context.tokens == nil)"));

    let completed_history = vec![
        protocol::HistoryItem::user(protocol::Content::text("u1")),
        protocol::HistoryItem::assistant(protocol::AssistantStep::terminal(
            Some(protocol::Content::text("a1")),
            None,
            vec![],
        )),
    ];

    app.start_turn(1);
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::TokenUsage {
            model: "test-model".into(),
            usage: protocol::TokenUsage {
                context_tokens: Some(123),
                ..Default::default()
            },
            tokens_per_sec: None,
            cost_usd: None,
            background: false,
        },
    )));
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::TurnComplete {
            turn_id: 1,
            history: Some(protocol::CanonicalHistoryDelta::new(
                0,
                completed_history.clone(),
            )),
            meta: None,
        },
    )));
    assert_eq!(app.context_tokens(), Some(123));
    assert!(app.run_lua("assert(smelt.session.status().context.tokens == 123)"));

    let mut in_flight_history = completed_history;
    in_flight_history.push(protocol::HistoryItem::user(protocol::Content::text("u2")));
    app.start_turn(2);
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::HistoryUpdated {
            turn_id: 2,
            update: protocol::CanonicalHistoryDelta::new(0, in_flight_history),
        },
    )));

    assert_eq!(app.context_tokens(), None);
    assert_eq!(app.session_snapshot().display_context_tokens(), Some(123));
    assert!(app.run_lua("assert(smelt.session.status().context.tokens == 123)"));
}
