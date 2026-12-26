use super::*;

fn history_app(count: usize) -> TestApp {
    let mut app = TestApp::builder().build();
    app.ensure_writer_ready();
    for i in 0..count {
        app.session_append_history(HistoryItem::user(protocol::Content::text(format!(
            "request {i}"
        ))));
    }
    app.save_session_and_flush();
    assert!(matches!(
        app.flush_persist(),
        smelt_session::writer::PersistenceFlushOutcome::Durable
    ));
    app
}

fn archive(app: &mut TestApp, goal: &str) -> Result<String, String> {
    let (done, archived) = std::sync::mpsc::channel();
    app.session.archive_history(goal.into(), move |result| {
        let _ = done.send(result);
    })?;
    app.save_session_and_flush();
    archived.recv().unwrap()
}

#[test]
fn slow_archive_save_does_not_block_session() {
    let mut app = history_app(3);
    let source = app.session_snapshot().id;
    assert!(app.run_lua(r#"smelt.cmd.run('compact')"#));
    app.dispatch_engine_event(protocol::EngineEvent::EngineAskResponse {
        id: app.pending_ask_id().expect("pending summary"),
        message: None,
        error: Some(protocol::ModelError {
            kind: protocol::ModelErrorKind::ContextWindow,
            message: "maximum context length exceeded".into(),
        }),
    });
    app.drive_lua_tasks();
    assert!(app
        .render_to_frame()
        .text()
        .contains("archive and continue"));
    let release = app.pause_persistence();
    app.session_append_history(HistoryItem::user(protocol::Content::text(
        "unsaved request",
    )));
    app.pass_dialog_key_guard();
    app.press(crossterm::event::KeyCode::Down);
    app.press(crossterm::event::KeyCode::Down);
    app.press(crossterm::event::KeyCode::Enter);
    app.drive_lua_tasks();
    assert_eq!(app.session_snapshot().id, source);
    release.send(()).unwrap();
    app.wait_until("the archive goes on", |app| {
        app.session_snapshot().id != source
    });
}

#[test]
fn archived_continuation_preserves_full_history_and_selected_model() {
    let mut app = history_app(300);
    app.set_context_window(Some(4_096));
    app.session_append_history(HistoryItem::user(protocol::Content::with_images(
        "LATEST_REQUEST".into(),
        vec![(
            "diagram.png".into(),
            "data:image/png;base64,dGVzdA==".into(),
        )],
    )));
    assert!(app.run_session_lua(r#"assert(smelt.session.checkpoint({ summary = 'CHECKPOINT_CONTEXT ' .. string.rep('☃', 3000), first_live_message_index = 301 }))"#).is_ok());
    let source = app.session_snapshot().id;
    let original = app.session_history_range(0..app.session_message_count());
    let selected = app.session.core.config.active_model().unwrap().key.clone();
    let archived = archive(&mut app, "ACTIVE_GOAL").unwrap();
    assert!(app.resume_session(&archived));
    app.wait_until("the session goes on", |app| !app.model_history().is_empty());
    let path = std::fs::read_dir(
        app.session
            .core
            .sessions
            .state_root()
            .join("history-archives"),
    )
    .unwrap()
    .next()
    .unwrap()
    .unwrap()
    .path();
    let seed = app
        .model_history()
        .iter()
        .find_map(|item| match item {
            HistoryItem::User { content, .. } => Some(content.text_content().into_owned()),
            _ => None,
        })
        .expect("continuation seed");
    let exported: Vec<HistoryItem> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(exported, original);
    assert!(seed.contains("LATEST_REQUEST"), "{seed}");
    assert!(seed.contains("ACTIVE_GOAL"));
    assert!(seed.contains("CHECKPOINT_CONTEXT"));
    assert!(seed.contains("excerpt truncated"));
    assert!(seed.contains("Do not load the whole archive"));
    assert!(seed.len() < 4_000);
    assert!(path.starts_with(app.session.core.sessions.state_root()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }
    assert_ne!(app.session_snapshot().id, source);
    assert_eq!(
        app.session.core.config.active_model().unwrap().key,
        selected
    );
    let fresh = serde_json::to_string(&app.model_history()).unwrap();
    assert!(fresh.contains("LATEST_REQUEST"));
    assert!(fresh.contains(&path.to_string_lossy().to_string()));
    assert!(!fresh.contains("request 0"));
    let reader = app.session.core.sessions.reader(&source).unwrap();
    assert_eq!(
        reader.history_range(0, original.len() as u64).unwrap(),
        original
    );
}

#[test]
fn a_history_that_cannot_be_archived_leaves_no_new_session() {
    let mut app = history_app(3);
    let sessions = app.session.core.sessions.clone();
    let saved = sessions.list_all_sessions().unwrap().len();
    let dir = sessions.state_root().join("history-archives");
    std::fs::write(&dir, "block archive directory creation").unwrap();
    let error = archive(&mut app, "").unwrap_err();
    assert!(error.contains("could not archive history"), "{error}");
    assert_eq!(sessions.list_all_sessions().unwrap().len(), saved);
}

#[test]
fn archiving_waits_for_queued_requests() {
    let mut app = history_app(3);
    let source = app.session_snapshot().id;
    app.push_queued_message("do not lose this".into());
    assert!(archive(&mut app, "").unwrap_err().contains("queued"));
    assert_eq!(app.session_snapshot().id, source);
    assert_eq!(app.queued_texts(), ["do not lose this"]);
}
