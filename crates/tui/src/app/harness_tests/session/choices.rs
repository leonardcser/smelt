//! Mode, model and reasoning effort, changed between and during turns.

use super::*;
use smelt_harness::session::runtime_sync::SETTLE;
use smelt_harness::session::Session;

fn mode_blocks(app: &TestApp) -> Vec<&str> {
    let history = app.session.conversation.records().history();
    history
        .blocks()
        .iter()
        .filter_map(|id| match history.block(*id) {
            Some(Block::Mode { text, .. }) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn pending_mode_appends(app: &Session) -> Vec<&protocol::HistoryAppend> {
    app.conversation
        .pending
        .appends()
        .iter()
        .filter(|append| {
            append.coalescing_note_kind() == Some(protocol::HistoryNoteKind::ModeChange)
        })
        .collect()
}

fn normal_app() -> TestApp {
    let mut app = TestApp::builder().build();
    app.session.core.config.mode = AgentMode::parse("read").unwrap();
    app.session.conversation.document_mut().session_mut().mode = Some("read".into());
    app
}

fn set_active_model(
    app: &mut Session,
    model: &str,
    api_base: &str,
    api_key_env: &str,
    provider_type: &str,
) {
    let active = app.core.config.active_model_mut().unwrap();
    active.model_name = model.into();
    active.api_base = api_base.into();
    active.api_key_env = api_key_env.into();
    active.provider_type = provider_type.into();
}

fn user(text: &str) -> protocol::HistoryItem {
    protocol::HistoryItem::user(Content::text(text))
}

fn assistant(text: &str) -> protocol::HistoryItem {
    protocol::HistoryItem::Assistant(protocol::AssistantStep::terminal(
        Some(Content::text(text)),
        None,
        Vec::new(),
    ))
}

/// Lets the choices made during a turn settle and reach the engine.
fn settle(app: &mut TestApp) {
    app.feed_one(SourceEvent::Tick(SETTLE.as_millis() as u64));
}

fn set_history(app: &mut TestApp, history: Vec<protocol::HistoryItem>) {
    app.session.conversation.replace_history(history);
    app.show_history();
}

#[test]
fn mode_change_during_turn_commits_when_history_reaches_next_request() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);

    let note = app.mode_note("write");
    app.session
        .set_mode(AgentMode::parse("write").unwrap(), false);
    settle(&mut app);
    assert!(mode_blocks(&app).is_empty());

    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        protocol::TurnEvent::HistoryUpdated {
            turn_id: 1,
            update: protocol::HistoryDelta::new(
                0,
                vec![protocol::HistoryItem::note(
                    protocol::HistoryNote::mode_change(note),
                )],
            ),
        },
    )));

    assert_eq!(mode_blocks(&app), vec!["now in write mode"]);
}

#[test]
fn mode_change_during_turn_shows_once_the_agent_appends_its_note() {
    let mut app = normal_app();
    set_history(&mut app, vec![user("hello")]);
    app.start_turn(1);
    let _ = app.drain_engine_sends();

    app.session
        .set_mode(AgentMode::parse("write").unwrap(), false);
    settle(&mut app);
    let item = app
        .drain_engine_sends()
        .into_iter()
        .find_map(|command| match command {
            protocol::UiCommand::AppendHistoryItem { append } => Some(append.item),
            _ => None,
        })
        .expect("the settled mode reaches the engine");
    assert!(mode_blocks(&app).is_empty());

    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        protocol::TurnEvent::HistoryAppended {
            turn_id: 1,
            delta: protocol::HistoryDelta::new(1, vec![item]),
        },
    )));

    assert!(app.session.agent_is_running());
    assert_eq!(mode_blocks(&app), vec!["now in write mode"]);
    assert!(!app.mode_pending());
}

#[test]
fn multiple_mode_changes_during_turn_commit_only_the_last_request_note() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);

    app.session
        .set_mode(AgentMode::parse("write").unwrap(), false);
    let note = app.mode_note("yolo");
    app.session
        .set_mode(AgentMode::parse("yolo").unwrap(), false);
    settle(&mut app);

    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        protocol::TurnEvent::HistoryUpdated {
            turn_id: 1,
            update: protocol::HistoryDelta::new(
                0,
                vec![protocol::HistoryItem::note(
                    protocol::HistoryNote::mode_change(note),
                )],
            ),
        },
    )));

    assert_eq!(mode_blocks(&app), vec!["now in yolo mode"]);
}

#[test]
fn recorded_mode_change_during_turn_sets_pending_marker() {
    let mut app = normal_app();
    app.session
        .conversation
        .replace_history(vec![user("hello")]);
    app.start_turn(1);

    app.session
        .set_mode(AgentMode::parse("write").unwrap(), true);
    assert!(app.mode_pending());
    assert!(pending_mode_appends(&app.session).is_empty());

    settle(&mut app);
    assert!(app.mode_pending());
    assert_eq!(pending_mode_appends(&app.session).len(), 1);
}

#[test]
fn recorded_mode_pending_clears_when_cycling_back_to_applied_mode() {
    let mut app = normal_app();
    app.session
        .conversation
        .replace_history(vec![user("hello")]);
    app.start_turn(1);

    app.session
        .set_mode(AgentMode::parse("write").unwrap(), true);
    assert!(app.mode_pending());

    app.session
        .set_mode(AgentMode::parse("read").unwrap(), true);
    assert!(!app.mode_pending());
    assert!(pending_mode_appends(&app.session).is_empty());
}

fn mode_sends(commands: &[protocol::UiCommand]) -> (Vec<&str>, Vec<Option<&str>>) {
    let set = commands
        .iter()
        .filter_map(|command| match command {
            protocol::UiCommand::SetMode { mode } => Some(mode.as_str()),
            _ => None,
        })
        .collect();
    let notes = commands
        .iter()
        .filter_map(|command| match command {
            protocol::UiCommand::AppendHistoryItem { append } => {
                Some(append.item.as_note().and_then(protocol::HistoryNote::mode))
            }
            _ => None,
        })
        .collect();
    (set, notes)
}

#[test]
fn quick_mode_switches_during_turn_reach_the_engine_once_settled() {
    let mut app = normal_app();
    set_history(&mut app, vec![user("hello")]);
    app.start_turn(1);
    let _ = app.drain_engine_sends();
    let step = SETTLE.as_millis() as u64 / 2;

    app.session
        .set_mode(AgentMode::parse("write").unwrap(), false);
    app.feed_one(SourceEvent::Tick(step));
    app.session
        .set_mode(AgentMode::parse("yolo").unwrap(), false);
    app.feed_one(SourceEvent::Tick(step));
    assert_eq!(app.session.core.config.mode.as_str(), "yolo");
    assert_eq!(mode_sends(&app.drain_engine_sends()), (vec![], vec![]));

    settle(&mut app);
    assert_eq!(
        mode_sends(&app.drain_engine_sends()),
        (vec!["yolo"], vec![Some("yolo")])
    );
}

#[test]
fn mode_switched_away_and_back_during_turn_never_reaches_the_engine() {
    let mut app = normal_app();
    set_history(&mut app, vec![user("hello")]);
    app.start_turn(1);
    let _ = app.drain_engine_sends();

    app.session
        .set_mode(AgentMode::parse("write").unwrap(), false);
    app.session
        .set_mode(AgentMode::parse("read").unwrap(), false);
    settle(&mut app);

    assert_eq!(mode_sends(&app.drain_engine_sends()), (vec![], vec![]));
    assert!(pending_mode_appends(&app.session).is_empty());
}

#[test]
fn reasoning_switches_during_turn_reach_the_engine_once_settled() {
    let mut app = TestApp::builder().build();
    app.session.core.config.reasoning_effort = protocol::ReasoningEffort::Off;
    app.start_turn(1);
    let _ = app.drain_engine_sends();
    let efforts = |commands: Vec<protocol::UiCommand>| -> Vec<protocol::ReasoningEffort> {
        commands
            .into_iter()
            .filter_map(|command| match command {
                protocol::UiCommand::SetReasoningEffort { effort } => Some(effort),
                _ => None,
            })
            .collect()
    };

    for effort in [
        protocol::ReasoningEffort::Low,
        protocol::ReasoningEffort::High,
    ] {
        app.session.set_reasoning_effort(effort, false).unwrap();
    }
    assert!(app.session.reasoning_effort_pending());
    assert!(efforts(app.drain_engine_sends()).is_empty());

    settle(&mut app);
    assert_eq!(
        efforts(app.drain_engine_sends()),
        [protocol::ReasoningEffort::High]
    );
}

#[test]
fn recorded_mode_change_with_history_pushes_mode_block() {
    let mut app = normal_app();
    app.session
        .conversation
        .replace_history(vec![user("hello")]);

    app.session
        .set_mode(AgentMode::parse("write").unwrap(), true);

    assert_eq!(mode_blocks(&app), vec!["now in write mode"]);
}

#[test]
fn recorded_mode_change_without_another_turn_request_commits_at_turn_end() {
    let mut app = normal_app();
    app.start_turn(1);

    app.session
        .set_mode(AgentMode::parse("write").unwrap(), true);
    app.discard_turn(TurnEnd::Complete);

    assert_eq!(mode_blocks(&app), vec!["now in write mode"]);
}

#[test]
fn custom_reasoning_config_drives_picker_cycle_and_requests() {
    let dir = tempfile::tempdir().unwrap();
    let init = dir.path().join("init.lua");
    std::fs::write(
        &init,
        r#"
        smelt.provider.register("test", {
            type = "openai-compatible",
            api_base = "https://example.invalid/v1",
            models = {{
                name = "test-model",
                supports_reasoning = true,
                supported_reasoning_efforts = { "off", "low", "medium", "xhigh" },
                default_reasoning_effort = "xhigh",
            }},
        })
        smelt.settings.remember = { reasoning_effort = false }
    "#,
    )
    .unwrap();
    let mut app = TestApp::builder().with_config_dir(dir.path()).build();
    app.run_session_lua(
        r#"
        local options = smelt.reasoning.options()
        assert(table.concat(options.efforts, ",") == "off,low,medium,xhigh")
        assert(options.default == "xhigh")
        assert(table.concat(smelt.reasoning.cycle_list(), ",") == "off,low,medium,xhigh")
        local model = smelt.provider.list()[1].models[1]
        assert(table.concat(model.supported_reasoning_efforts, ",") == "off,low,medium,xhigh")
        assert(model.default_reasoning_effort == "xhigh")
    "#,
    )
    .unwrap();
    app.run_session_lua(r#"smelt.reasoning.set("off")"#)
        .unwrap();
    for effort in ["low", "medium", "xhigh", "off"] {
        let _ = app.drain_engine_sends();
        app.run_session_lua("smelt.reasoning.cycle()").unwrap();
        assert_eq!(app.session.core.config.reasoning_effort.label(), effort);
        assert!(app.drain_engine_sends().iter().any(|command| matches!(
            command,
            protocol::UiCommand::SetReasoningEffort { effort: selected } if selected.label() == effort
        )));
    }
    app.run_session_lua(r#"smelt.cmd.run("reasoning", {"medium"})"#)
        .unwrap();
    assert_eq!(
        app.session.core.config.reasoning_effort,
        protocol::ReasoningEffort::Medium
    );
    app.run_session_lua(r#"smelt.cmd.run("reasoning", {"off"})"#)
        .unwrap();
    assert_eq!(
        app.session.core.config.reasoning_effort,
        protocol::ReasoningEffort::Off
    );
    assert!(app
        .run_session_lua(r#"smelt.reasoning.set("high")"#)
        .is_err());
}

#[test]
fn reasoning_pending_clears_when_cycling_back_to_applied_effort() {
    let mut app = TestApp::builder().build();
    app.session.core.config.reasoning_effort = protocol::ReasoningEffort::Off;
    app.session.sync_reasoning_effort_applied();
    app.start_turn(1);

    app.session
        .set_reasoning_effort(protocol::ReasoningEffort::High, false)
        .unwrap();
    assert!(app.session.reasoning_effort_pending());

    app.session
        .set_reasoning_effort(protocol::ReasoningEffort::Off, false)
        .unwrap();
    assert!(!app.session.reasoning_effort_pending());
}

#[test]
fn restored_reasoning_is_reconciled_to_the_active_model() {
    let mut app = TestApp::builder().build();
    let mut active = app
        .session
        .core
        .config
        .active_model()
        .expect("test app has an active model")
        .clone();
    active.catalog.default_reasoning_effort = Some(protocol::ReasoningEffort::Low);
    active.catalog.supported_reasoning_efforts = vec![
        protocol::ReasoningEffort::Low,
        protocol::ReasoningEffort::High,
    ];
    app.replace_active_model(active);
    app.session.core.config.reasoning_effort = protocol::ReasoningEffort::High;
    let _ = app.drain_engine_sends();

    app.session
        .set_reasoning_effort(protocol::ReasoningEffort::Ultra, false)
        .unwrap();

    assert_eq!(
        app.session.core.config.reasoning_effort,
        protocol::ReasoningEffort::Low
    );
    let commands = app.drain_engine_sends();
    assert!(commands.iter().any(|command| matches!(
        command,
        protocol::UiCommand::SetReasoningEffort {
            effort: protocol::ReasoningEffort::Low,
        }
    )));
    assert!(commands.iter().all(|command| !matches!(
        command,
        protocol::UiCommand::SetReasoningEffort {
            effort: protocol::ReasoningEffort::Ultra,
        }
    )));
}

#[test]
fn switching_back_to_context_token_identity_clears_stale_marker() {
    let mut app = TestApp::builder().build();
    set_active_model(
        &mut app.session,
        "old-model",
        "https://old.example",
        "OLD_KEY",
        "openai",
    );
    app.session.core.config.available_models = vec![
        smelt_core::config::ResolvedModel {
            key: "new/new-model".into(),
            provider_name: "new".into(),
            model_name: "new-model".into(),
            display_name: None,
            api_base: "https://new.example".into(),
            api_key_env: "NEW_KEY".into(),
            provider_type: "openai".into(),
            config: smelt_core::config::ModelConfig::default(),
            catalog: protocol::ModelCatalogMetadata::default(),
            agent: None,
        },
        smelt_core::config::ResolvedModel {
            key: "old/old-model".into(),
            provider_name: "old".into(),
            model_name: "old-model".into(),
            display_name: None,
            api_base: "https://old.example".into(),
            api_key_env: "OLD_KEY".into(),
            provider_type: "openai".into(),
            config: smelt_core::config::ModelConfig::default(),
            catalog: protocol::ModelCatalogMetadata::default(),
            agent: None,
        },
    ];
    let old_identity = app.active_context_token_identity();
    app.session
        .conversation
        .replace_history(vec![user("hello")]);
    app.session
        .conversation
        .record_context_tokens(100, old_identity);

    app.apply_model("new/new-model", false);
    assert!(app
        .session
        .conversation
        .session()
        .display_context_tokens_stale(&app.active_context_token_identity()));

    app.apply_model("old/old-model", false);
    assert!(!app
        .session
        .conversation
        .session()
        .display_context_tokens_stale(&app.active_context_token_identity()));
}

#[test]
fn apply_model_clears_context_baseline_when_provider_identity_changes() {
    let mut app = TestApp::builder().build();
    set_active_model(
        &mut app.session,
        "same-model",
        "https://old.example",
        "OLD_KEY",
        "openai",
    );
    app.session.core.config.available_models = vec![smelt_core::config::ResolvedModel {
        key: "new/same-model".into(),
        provider_name: "new".into(),
        model_name: "same-model".into(),
        display_name: None,
        api_base: "https://new.example".into(),
        api_key_env: "NEW_KEY".into(),
        provider_type: "openai".into(),
        config: smelt_core::config::ModelConfig::default(),
        catalog: protocol::ModelCatalogMetadata::default(),
        agent: None,
    }];
    let old_identity = app.active_context_token_identity();
    app.session
        .conversation
        .replace_history(vec![user("hello")]);
    app.session
        .conversation
        .record_context_tokens(100, old_identity);

    app.apply_model("new/same-model", false);

    assert!(app.session.conversation.session().context_tokens.is_none());
    assert_eq!(
        app.session.conversation.session().display_context_tokens(),
        Some(100)
    );
    assert!(app
        .session
        .conversation
        .session()
        .display_context_tokens_stale(&app.active_context_token_identity()));
}

#[test]
fn returning_to_history_mode_removes_mode_change_note() {
    let mut app = normal_app();
    app.session
        .conversation
        .replace_history(vec![user("hello")]);

    app.session
        .set_mode(AgentMode::parse("write").unwrap(), false);
    assert_eq!(mode_blocks(&app), vec!["now in write mode"]);

    app.session
        .set_mode(AgentMode::parse("read").unwrap(), false);

    assert!(mode_blocks(&app).is_empty());
    assert!(app
        .session
        .conversation
        .document()
        .history()
        .items()
        .iter()
        .all(|item| item.note_kind() != Some(protocol::HistoryNoteKind::ModeChange)));
}

#[test]
fn returning_to_history_mode_clears_pending_mode_change_during_turn() {
    let mut app = normal_app();
    app.session
        .conversation
        .replace_history(vec![user("hello")]);
    app.start_turn(1);

    let before = app
        .session
        .conversation
        .pending
        .appends()
        .iter()
        .map(|append| append.item.clone())
        .collect::<Vec<_>>();

    app.session
        .set_mode(AgentMode::parse("write").unwrap(), false);
    settle(&mut app);
    let after_apply = app
        .session
        .conversation
        .pending
        .appends()
        .iter()
        .map(|append| append.item.clone())
        .collect::<Vec<_>>();
    let expected_apply = protocol::HistoryItem::note(
        protocol::HistoryNote::mode_change_for_transition("read", "write", app.mode_note("write")),
    );
    assert_eq!(&after_apply[..before.len()], before.as_slice());
    assert_eq!(&after_apply[before.len()..], [expected_apply]);
    assert_eq!(pending_mode_appends(&app.session).len(), 1);

    app.session
        .set_mode(AgentMode::parse("read").unwrap(), false);
    settle(&mut app);

    let after_normal = app
        .session
        .conversation
        .pending
        .appends()
        .iter()
        .map(|append| append.item.clone())
        .collect::<Vec<_>>();
    assert_eq!(after_normal, before);
    assert!(pending_mode_appends(&app.session).is_empty());
    assert!(mode_blocks(&app).is_empty());
}

#[test]
fn mode_change_without_another_turn_request_commits_at_turn_end() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);

    app.session
        .set_mode(AgentMode::parse("write").unwrap(), false);
    app.discard_turn(TurnEnd::Complete);

    assert_eq!(mode_blocks(&app), vec!["now in write mode"]);
}

#[test]
fn cancelled_turn_preserves_deferred_mode_change_for_replacement_turn() {
    let mut app = normal_app();
    set_history(&mut app, vec![user("hello")]);
    app.start_turn(1);

    app.session
        .set_mode(AgentMode::parse("write").unwrap(), false);
    settle(&mut app);
    assert_eq!(app.session.conversation.pending.appends().len(), 1);

    app.discard_turn(TurnEnd::Cancelled { by: None });
    assert_eq!(app.session.conversation.pending.appends().len(), 1);
    assert_eq!(
        app.session.conversation.pending.appends()[0].mode(),
        Some("write")
    );

    app.session.apply_pending_history_appends_for_request();
    assert_eq!(
        app.session
            .conversation
            .document()
            .history()
            .items()
            .last()
            .and_then(protocol::HistoryItem::as_note)
            .and_then(protocol::HistoryNote::mode),
        Some("write")
    );
    app.show_history();

    assert_eq!(mode_blocks(&app), vec!["now in write mode"]);
    assert_eq!(
        app.session
            .conversation
            .document()
            .history()
            .items()
            .last()
            .and_then(protocol::HistoryItem::as_note)
            .and_then(protocol::HistoryNote::mode),
        Some("write")
    );
}

#[test]
fn mode_change_before_first_user_message_does_not_push_mode_block() {
    let mut app = TestApp::builder().build();

    app.session
        .set_mode(AgentMode::parse("write").unwrap(), false);

    assert!(app
        .session
        .conversation
        .document()
        .history()
        .items()
        .is_empty());
    assert!(mode_blocks(&app).is_empty());
}

#[test]
fn mode_change_after_rewinding_to_first_turn_does_not_push_mode_block() {
    let mut app = TestApp::builder().build();
    set_history(
        &mut app,
        vec![
            protocol::HistoryItem::note(protocol::HistoryNote::context(
                "Current working directory: /tmp.",
            )),
            user("first"),
            assistant("reply"),
        ],
    );
    let first_turn = app.session.rewind_turns().unwrap()[0].history_idx;

    app.rewind_to_history(first_turn);
    app.session
        .set_mode(AgentMode::parse("write").unwrap(), false);

    assert!(mode_blocks(&app).is_empty());
    assert_eq!(
        app.session.conversation.document().history().items(),
        vec![protocol::HistoryItem::note(protocol::HistoryNote::context(
            "Current working directory: /tmp.",
        ))]
    );
}

#[test]
fn rewind_to_message_before_mode_change_restores_boundary_mode() {
    let mut app = normal_app();
    set_history(
        &mut app,
        vec![
            user("first"),
            assistant("first reply"),
            user("second"),
            assistant("second reply"),
        ],
    );
    app.session
        .set_mode(AgentMode::parse("write").unwrap(), false);
    app.session.conversation.append_history_item(user("third"));
    app.session
        .conversation
        .append_history_item(assistant("third reply"));
    app.session.sync_session_snapshot();
    app.show_history();
    let second_turn = app.session.rewind_turns().unwrap()[1].history_idx;

    let restored = app.rewind_to_history(second_turn).expect("second turn");

    assert_eq!(restored.0, "second");
    assert_eq!(app.session.core.config.mode.as_str(), "read");

    app.session
        .set_mode(AgentMode::parse("write").unwrap(), false);

    assert_eq!(mode_blocks(&app), vec!["now in write mode"]);
}

#[test]
fn rewind_to_first_message_restores_session_base_mode() {
    let mut app = normal_app();
    set_history(&mut app, vec![user("first"), assistant("first reply")]);
    app.session
        .set_mode(AgentMode::parse("write").unwrap(), false);
    app.session.conversation.document_mut().session_mut().mode = Some("write".into());
    app.session.conversation.append_history_item(user("second"));
    app.session
        .conversation
        .append_history_item(assistant("second reply"));
    app.session.sync_session_snapshot();
    app.show_history();
    let first_turn = app.session.rewind_turns().unwrap()[0].history_idx;

    let restored = app.rewind_to_history(first_turn).expect("first turn");

    assert_eq!(restored.0, "first");
    assert_eq!(app.session.core.config.mode.as_str(), "read");
}

#[test]
fn returning_to_mode_note_base_after_rewind_removes_mode_block() {
    let mut app = normal_app();
    set_history(&mut app, vec![user("first"), assistant("first reply")]);
    app.session
        .set_mode(AgentMode::parse("write").unwrap(), false);
    app.session.conversation.append_history_item(user("second"));
    app.session
        .conversation
        .append_history_item(assistant("second reply"));
    app.session.sync_session_snapshot();
    app.show_history();
    let second_turn = app.session.rewind_turns().unwrap()[1].history_idx;

    app.rewind_to_history(second_turn);
    app.session
        .set_mode(AgentMode::parse("read").unwrap(), false);

    assert!(mode_blocks(&app).is_empty());
    assert!(app
        .session
        .conversation
        .document()
        .history()
        .items()
        .iter()
        .all(|item| item.note_kind() != Some(protocol::HistoryNoteKind::ModeChange)));
}
