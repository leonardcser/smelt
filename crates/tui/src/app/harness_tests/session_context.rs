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
        TurnEvent::TokenUsage(protocol::RequestUsage {
            provider: "test".into(),
            model: "test-model".into(),
            usage: protocol::TokenUsage {
                context_tokens: Some(123),
                ..Default::default()
            },
            tokens_per_sec: None,
            cost_usd: None,
            background: false,
        }),
    )));
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::TurnComplete {
            turn_id: 1,
            history: Some(protocol::HistoryDelta::new(0, completed_history.clone())),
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
            update: protocol::HistoryDelta::new(0, in_flight_history),
        },
    )));

    assert_eq!(app.context_tokens(), None);
    assert_eq!(app.session_snapshot().display_context_tokens(), Some(123));
    assert!(app.run_lua("assert(smelt.session.status().context.tokens == 123)"));
}

#[test]
fn context_breakdown_measures_prompt_sources_and_active_tools() {
    let mut app = TestApp::builder().build();
    app.configure_prompt_inputs_for_harness(
        None,
        Some("Instructions from /project/AGENTS.md:\nUse UTF-8: 日本語".into()),
        Some("# Skills\nExample skill".into()),
    );
    assert!(app.run_lua(
        r#"
        smelt.agent.add_system_prompt("Plugin guidance")
        smelt.tools.register({ name = "plan_only_probe", modes = { "plan" },
          description = "not visible in read mode", execute = function() end })
    "#
    ));
    let data: serde_json::Value = serde_json::from_str(
        &app.eval_lua::<String>("return smelt.json.encode(smelt.session.context_breakdown())")
            .unwrap(),
    )
    .unwrap();
    let sections = data["sections"].as_array().unwrap();
    assert_eq!(
        sections
            .iter()
            .take(4)
            .map(|section| section["kind"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["system", "skills", "instructions", "plugins"]
    );
    let prompt = app.assemble_system_prompt();
    assert!(prompt.find("# Skills").unwrap() < prompt.find("Instructions from").unwrap());
    assert!(prompt.find("Instructions from").unwrap() < prompt.find("Plugin guidance").unwrap());
    assert_eq!(
        sections
            .iter()
            .map(|r| r["bytes"].as_u64().unwrap())
            .sum::<u64>(),
        data["system_bytes"].as_u64().unwrap()
    );
    assert_eq!(data["system_bytes"], prompt.len());
    let tools = data["tools"].as_array().unwrap();
    assert!(tools.iter().any(|r| r["name"] == "read_file"));
    assert!(!tools.iter().any(|r| r["name"] == "plan_only_probe"));
    let sum: u64 = tools.iter().map(|r| r["bytes"].as_u64().unwrap()).sum();
    assert_eq!(data["tool_bytes"], sum + tools.len() as u64 + 1);

    app.configure_prompt_inputs_for_harness(
        Some("override".into()),
        Some("ignored".into()),
        Some("ignored skills".into()),
    );
    let data: serde_json::Value = serde_json::from_str(
        &app.eval_lua::<String>("return smelt.json.encode(smelt.session.context_breakdown())")
            .unwrap(),
    )
    .unwrap();
    assert!(!data["sections"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["kind"] == "instructions" || r["kind"] == "skills"));
    assert_eq!(data["system_bytes"], app.assemble_system_prompt().len());

    let mut model = app.core_probe().config.active_model().unwrap().clone();
    model.config.tool_calling = Some(false);
    app.replace_active_model_for_harness(model);
    let data: serde_json::Value = serde_json::from_str(
        &app.eval_lua::<String>("return smelt.json.encode(smelt.session.context_breakdown())")
            .unwrap(),
    )
    .unwrap();
    assert!(data["tools"].as_array().unwrap().is_empty());
    assert_eq!(data["tool_bytes"], 2);
}

#[test]
fn native_context_breakdown_follows_native_prompt_sources() {
    let mut app = TestApp::builder().build();
    let mut model = app.core_probe().config.active_model().unwrap().clone();
    model.provider_type = "claude-code".into();
    app.replace_active_model_for_harness(model);
    app.configure_prompt_inputs_for_harness(
        Some("native override".into()),
        Some("Native project rules".into()),
        Some("ignored non-native skill catalog".into()),
    );
    let data: serde_json::Value = serde_json::from_str(
        &app.eval_lua::<String>("return smelt.json.encode(smelt.session.context_breakdown())")
            .unwrap(),
    )
    .unwrap();
    assert_eq!(data["native"], true);
    let sections = data["sections"].as_array().unwrap();
    assert_eq!(sections[0]["kind"], "system");
    assert_eq!(sections[1]["kind"], "instructions");
    let prompt = app.assemble_system_prompt();
    assert!(prompt.contains("Native project rules"));
    assert!(!prompt.contains("native override"));
    assert!(!prompt.contains("ignored non-native skill catalog"));
    assert_eq!(
        sections
            .iter()
            .map(|section| section["bytes"].as_u64().unwrap())
            .sum::<u64>(),
        prompt.len() as u64
    );
    assert_eq!(data["system_bytes"], prompt.len());
}

#[test]
fn context_command_opens_local_breakdown_without_changing_history() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(120, 40);
    let before = app.model_history_messages();
    assert!(app.run_lua("smelt.cmd.run('context')"));
    app.settle_lua();
    let frame = app.render_to_frame().text();
    assert!(frame.contains("█  system"), "{frame}");
    assert!(frame.contains("█  tools"), "{frame}");
    assert!(frame.contains("window unknown"), "{frame}");
    assert_eq!(app.model_history_messages(), before);
    app.press(KeyCode::Esc);
    app.settle_lua();
    assert!(app.state().active_modal.is_none());
    app.assert_invariants();
}

#[test]
fn assembled_system_prompt_uses_engine_template() {
    let app = TestApp::builder().build();

    let prompt = app.assemble_system_prompt();

    assert!(prompt.contains("# Managed worktrees"));
    assert!(!prompt.contains("Working directory:"));
}

#[test]
fn system_prompt_override_replaces_tui_prompt() {
    let mut app = TestApp::builder().build();
    app.configure_prompt_inputs_for_harness(
        Some("custom prompt".into()),
        Some("ignored instructions".into()),
        Some("# Skills\nignored".into()),
    );

    assert_eq!(app.assemble_system_prompt(), "custom prompt");
}

#[test]
fn system_prompt_omits_tool_guidance_when_tool_calling_disabled() {
    let mut app = TestApp::builder().build();
    let mut model = app
        .core_probe()
        .config
        .active_model()
        .expect("test app has an active model")
        .clone();
    model.config.tool_calling = Some(false);
    app.replace_active_model_for_harness(model);

    let prompt = app.assemble_system_prompt();

    assert!(!prompt.contains("# Tools"));
    assert!(!prompt.contains("read_file"));
    assert!(prompt.contains("# Code"));
}
