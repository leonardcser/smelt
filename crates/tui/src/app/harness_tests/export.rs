use super::*;

#[test]
fn export_copies_every_message_of_a_resumed_long_session() {
    const TURNS: usize = 150;
    let mut app = TestApp::builder().build();
    let mut session = app.new_session();
    for i in 0..TURNS {
        session
            .history
            .push(protocol::HistoryItem::user(protocol::Content::text(
                format!("question {i}"),
            )));
        session.history.push(protocol::HistoryItem::assistant(
            protocol::AssistantStep::terminal(
                Some(protocol::Content::text(format!("answer {i}"))),
                None,
                Vec::new(),
            ),
        ));
    }
    app.load_session(session);

    assert!(app
        .run_config_lua("smelt.clipboard.write = function(text) _G.exported = text end")
        .is_ok());
    assert!(app.run_config_lua(r#"smelt.cmd.run("export")"#).is_ok());
    app.wait_for_lua_dialog();
    app.press(KeyCode::Enter);
    let deadline = smelt_test_support::wait::deadline();
    let exported = loop {
        if let Some(text) = app
            .eval_lua::<Option<String>>("return _G.exported")
            .unwrap()
        {
            break text;
        }
        app.advance_lua(deadline, "export");
    };

    assert_eq!(exported.matches("## User\n").count(), TURNS);
    assert_eq!(exported.matches("## Assistant\n").count(), TURNS);
    assert!(exported.contains("question 0\n"));
    assert!(exported.contains(&format!("answer {}\n", TURNS - 1)));
}

#[test]
fn export_writes_markdown_beside_earlier_exports() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = TestApp::builder().with_cwd(dir.path()).build();
    for item in protocol::history_from_messages(vec![
        user_message("ship the parser"),
        assistant_message("parser shipped"),
    ]) {
        app.session_append_history(item);
    }

    for _ in 0..2 {
        app.type_text("/export");
        app.press(KeyCode::Enter);
        app.drive_lua_tasks();
        app.press(KeyCode::Down);
        app.press(KeyCode::Enter);
        app.drive_lua_tasks();
    }

    let mut names: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names.len(), 2, "{names:?}");
    assert!(
        names[0].ends_with("-2.md") && names[1].ends_with(".md"),
        "{names:?}"
    );
    for name in &names {
        let markdown = std::fs::read_to_string(dir.path().join(name)).unwrap();
        assert!(markdown.contains("ship the parser") && markdown.contains("parser shipped"));
    }
}
