use super::*;

#[test]
fn stale_title_response_after_reset_is_ignored() {
    let mut app = TestApp::builder().build();
    let original_session_id = app.session_snapshot().id.clone();

    publish_input_submit(&mut app, "Fix flaky integration tests");
    let ask_ids = engine_ask_ids(app.drain_engine_sends());
    assert_eq!(ask_ids.len(), 1, "title should issue one background ask");
    let title_id = ask_ids[0];

    {
        app.reset_session();
    }
    assert_ne!(app.session_snapshot().id, original_session_id);

    respond_ask_with_text(
        &mut app,
        title_id,
        r#"{"title":"Wrong session title","slug":"wrong-session"}"#,
    );

    assert_eq!(app.session_snapshot().title, None);
    assert_eq!(app.session_snapshot().slug, None);
}

#[test]
fn title_response_after_rewind_is_ignored() {
    let mut app = TestApp::builder().build();

    publish_input_submit(&mut app, "Add caching to parser");
    let ask_ids = engine_ask_ids(app.drain_engine_sends());
    assert_eq!(ask_ids.len(), 1, "title should issue one background ask");
    let title_id = ask_ids[0];

    publish_history_delta(&mut app, HistoryDeltaKind::Rewound);
    respond_ask_with_text(
        &mut app,
        title_id,
        r#"{"title":"Stale parser cache","slug":"stale-parser-cache"}"#,
    );

    assert_eq!(app.session_snapshot().title, None);
    assert_eq!(app.session_snapshot().slug, None);
}

#[test]
fn cancelled_title_request_does_not_fallback_to_submitted_text() {
    let mut app = TestApp::builder().build();

    publish_input_submit(&mut app, "Temporary request to cancel");
    let ask_ids = engine_ask_ids(app.drain_engine_sends());
    assert_eq!(ask_ids.len(), 1, "title should issue one background ask");

    respond_ask_with_error(&mut app, ask_ids[0], protocol::ModelErrorKind::Cancelled);

    assert_eq!(app.session_snapshot().title, None);
    assert_eq!(app.session_snapshot().slug, None);
}

#[test]
fn rewind_restores_session_title_snapshot() {
    let mut app = TestApp::builder().build();
    app.replace_history_for_harness(vec![
        protocol::HistoryItem::user(protocol::Content::text("First task")),
        protocol::HistoryItem::Assistant(protocol::AssistantStep::terminal(
            Some(protocol::Content::text("done")),
            None,
            Vec::new(),
        )),
        protocol::HistoryItem::user(protocol::Content::text("Second task")),
        protocol::HistoryItem::Assistant(protocol::AssistantStep::terminal(
            Some(protocol::Content::text("done")),
            None,
            Vec::new(),
        )),
    ]);
    app.show_history();

    app.set_session_title("First task".into(), "first-task".into(), Some(1));
    app.set_session_title("Second task".into(), "second-task".into(), Some(3));

    let restored = app.rewind_to_history(2).expect("second user turn");

    assert_eq!(restored.0, "Second task");
    assert_eq!(app.session_snapshot().history.len(), 2);
    assert_eq!(app.session_snapshot().title.as_deref(), Some("First task"));
    assert_eq!(app.session_snapshot().slug.as_deref(), Some("first-task"));
    assert_eq!(app.task_label(), "first-task");
}

#[test]
fn loading_a_session_shows_its_label() {
    let mut app = TestApp::builder().build();
    app.set_session_title("First task".into(), "first-task".into(), Some(1));
    let mut session =
        smelt_session::Session::new(app.core_probe().env.pid(), app.core_probe().env.cwd());
    session.title = Some("Second task".into());
    session.slug = Some("second-task".into());

    app.load_session(session);
    assert_eq!(app.task_label(), "second-task");
}

#[test]
fn rewind_to_start_clears_session_title_snapshot() {
    let mut app = TestApp::builder().build();
    app.replace_history_for_harness(vec![protocol::HistoryItem::user(protocol::Content::text(
        "First task",
    ))]);
    app.set_session_title("First task".into(), "first-task".into(), Some(1));

    app.rewind_to_start();

    assert_eq!(app.session_snapshot().title, None);
    assert_eq!(app.session_snapshot().slug, None);
    assert_eq!(app.task_label(), "");
}

#[test]
fn first_title_request_uses_the_submitted_text_not_context_notes() {
    let mut app = TestApp::builder().build();
    app.session_append_history(protocol::HistoryItem::note(protocol::HistoryNote::context(
        "Current working directory: /work.",
    )));

    publish_input_submit(&mut app, "Fix parser panic");
    let asks: Vec<_> = app
        .drain_engine_sends()
        .into_iter()
        .filter_map(|cmd| match cmd {
            protocol::UiCommand::EngineAsk(ask) => Some(ask.messages),
            _ => None,
        })
        .collect();
    assert_eq!(asks.len(), 1, "title should issue one background ask");
    let texts: Vec<_> = asks[0]
        .iter()
        .filter_map(|message| {
            message
                .content
                .as_ref()
                .map(protocol::Content::text_content)
        })
        .collect();
    assert_eq!(texts, ["Fix parser panic"]);
}

#[test]
fn title_request_after_rewind_includes_the_submitted_text() {
    let mut app = TestApp::builder().build();
    app.replace_history_for_harness(vec![protocol::HistoryItem::user(protocol::Content::text(
        "First task",
    ))]);
    publish_history_delta(&mut app, HistoryDeltaKind::Rewound);
    app.drain_engine_sends();

    publish_input_submit(&mut app, "New direction");
    let asks: Vec<_> = app
        .drain_engine_sends()
        .into_iter()
        .filter_map(|cmd| match cmd {
            protocol::UiCommand::EngineAsk(ask) => Some(ask.messages),
            _ => None,
        })
        .collect();
    assert_eq!(asks.len(), 1, "title should issue one background ask");
    let texts: Vec<_> = asks[0]
        .iter()
        .filter_map(|message| {
            message
                .content
                .as_ref()
                .map(protocol::Content::text_content)
        })
        .collect();
    assert_eq!(texts, ["First task", "New direction"]);
}

#[test]
fn second_title_request_supersedes_inflight_response() {
    let mut app = TestApp::builder().build();

    app.session_append_history(protocol::HistoryItem::user(protocol::Content::text(
        "Investigate parser panic",
    )));
    publish_input_submit(&mut app, "Investigate parser panic");
    let first_ids = engine_ask_ids(app.drain_engine_sends());
    assert_eq!(first_ids.len(), 1);
    let first_id = first_ids[0];

    app.session_append_history(protocol::HistoryItem::user(protocol::Content::text(
        "Fix renderer panic instead",
    )));
    publish_input_submit(&mut app, "Fix renderer panic instead");
    let second_ids = engine_ask_ids(app.drain_engine_sends());
    assert_eq!(second_ids.len(), 1);
    let second_id = second_ids[0];
    assert_ne!(first_id, second_id);

    respond_ask_with_text(
        &mut app,
        first_id,
        r#"{"title":"Old parser panic","slug":"old-parser"}"#,
    );
    assert_eq!(app.session_snapshot().title, None);

    respond_ask_with_text(
        &mut app,
        second_id,
        r#"{"title":"Fix renderer panic","slug":"fix-renderer"}"#,
    );
    assert_eq!(
        app.session_snapshot().title.as_deref(),
        Some("Fix renderer panic")
    );
    assert_eq!(app.session_snapshot().slug.as_deref(), Some("fix-renderer"));
}
